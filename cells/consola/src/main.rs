//! Cell `consola`: una consola interactiva sobre el puerto serie.
//!
//! Capacidad de arranque 1: el canal de la terminal del kernel (cliente del
//! flujo `terminal`). Lo que se teclea llega en mensajes `Keys`; lo que esta
//! cell escribe va en `Out` y el kernel lo pone tal cual en la consola, sin
//! el prefijo `[consola]` de `debug_log`. Solo la cell que tiene este canal
//! lee el teclado y escribe sin prefijo.
//!
//! Capacidad de arranque 2, si hay red: el canal de pedidos de la cell `red`
//! (cliente del contrato `tcp`): conexiones y nombres (DNS). Sin él, la
//! consola no tiene red.
//!
//! Capacidad de arranque 3, si hay red: la imagen de la cell `ssh`, que
//! arranca el comando `ssh` (ver `docs/ssh.md`).
//!
//! Capacidad de arranque 4, si hay almacén: la raíz del dueño 1 (cliente
//! de `store_root`), donde se guardan las claves conocidas de servidores
//! SSH ([`known`]). Sin ella, valen hasta que se apague.
//!
//! Edición mínima: letras ASCII, borrar (`DEL` o `BS`) y Enter (`CR` o `LF`).
//! Comandos: `ayuda`, `eco <texto>`, `tiempo`, `red`, `dns <nombre> [servidor]`,
//! `tcp <máquina> <puerto> <texto>`, `ssh usuario@máquina [puerto]`,
//! `claves`, `olvidar <máquina> [puerto]`, `limpiar`, `salir`. La máquina va
//! en números (`10.0.2.2`) o por nombre (`nsos.ar`, que se resuelve por
//! DNS).

#![no_std]
#![no_main]
#![deny(unsafe_code)]

mod known;

use nsos_rt::abi::cap::{signals, CapHandle};
use nsos_rt::abi::syscall::{cell_state, flags::NONBLOCK, WAIT_FOREVER};
use nsos_rt::abi::Rights;
use nsos_rt::contract::protocols::{hostkey, tcp, tcp_data, tcp_source, terminal};
use nsos_rt::contract::{Bytes, Chan, RecvError, TrySendError};
use nsos_rt::{
    bootstrap, cap_drop, cap_dup, cell_kill, cell_spawn_with_quota, cell_status,
    channel_create_for, clock_ns, mem_create, mem_map, mem_unmap, wait, wait_item, Sys,
};
use nsos_ssh::fingerprint;
use nsos_ssh::known_hosts::{self, Verdict};

type Term = Chan<Sys, terminal::client::Open>;
type Tcp = Chan<Sys, tcp::client::Ready>;
type Data = Chan<Sys, tcp_data::client::Open>;

/// Cuánto espera `tcp` la respuesta.
const TCP_WAIT_NS: u64 = 3_000_000_000;

/// Largo máximo de una línea.
const LINE_MAX: usize = 120;
const PROMPT: &[u8] = b"nsos> ";

nsos_rt::entry!(main);

/// La terminal y lo que se va escribiendo.
struct Shell {
    term: Option<Term>,
    line: [u8; LINE_MAX],
    len: usize,
    /// El último byte fue `CR` (un `LF` justo después no es otra línea).
    after_cr: bool,
    /// Pedidos de conexión a `red`, si hay red.
    net: Option<Tcp>,
    /// Las claves conocidas de servidores SSH.
    known: known::Known,
}

impl Shell {
    /// Escribe en la consola. `false` si la terminal se cerró.
    fn out(&mut self, s: &[u8]) -> bool {
        for chunk in s.chunks(224) {
            let (Some(t), Some(data)) = (self.term.take(), Bytes::new(chunk)) else {
                return false;
            };
            match t.send(terminal::Out { data }) {
                Ok(t) => self.term = Some(t),
                Err(_) => return false,
            }
        }
        true
    }

    /// Escribe un número en decimal.
    fn out_num(&mut self, n: u64) -> bool {
        let mut buf = [0u8; 20];
        let i = decimal(n, &mut buf);
        self.out(&buf[i..])
    }

    /// Escribe las partes en un solo mensaje a la terminal si entran (si
    /// no, de a una). Así lo que escribe el kernel mientras tanto (que una
    /// cell terminó) no cae en el medio de la línea: la terminal escribe
    /// cada mensaje entero.
    fn out_joined(&mut self, parts: &[&[u8]]) -> bool {
        let mut buf = [0u8; 224];
        let mut n = 0;
        for p in parts {
            let Some(dst) = buf.get_mut(n..n + p.len()) else {
                return parts.iter().all(|p| self.out(p));
            };
            dst.copy_from_slice(p);
            n += p.len();
        }
        self.out(&buf[..n])
    }

    /// Procesa un byte del teclado. `Some(code)` si hay que terminar.
    fn key(&mut self, b: u8) -> Option<i32> {
        let after_cr = core::mem::replace(&mut self.after_cr, b == b'\r');
        match b {
            b'\n' if after_cr => {}
            b'\r' | b'\n' => {
                self.out(b"\n");
                let n = self.len;
                self.len = 0;
                let mut line = [0u8; LINE_MAX];
                line[..n].copy_from_slice(&self.line[..n]);
                if let Some(code) = self.run(&line[..n]) {
                    return Some(code);
                }
                self.out(PROMPT);
            }
            0x7f | 0x08 => {
                if self.len > 0 {
                    self.len -= 1;
                    self.out(b"\x08 \x08");
                }
            }
            0x20..=0x7e if self.len < LINE_MAX => {
                self.line[self.len] = b;
                self.len += 1;
                self.out(&[b]);
            }
            // Lo demás (escapes, flechas, control) se ignora.
            _ => {}
        }
        None
    }

    /// Ejecuta una línea. `Some(code)` para terminar.
    fn run(&mut self, line: &[u8]) -> Option<i32> {
        let line = trim(line);
        let (cmd, arg) = match line.iter().position(|&c| c == b' ') {
            Some(i) => (&line[..i], trim(&line[i + 1..])),
            None => (line, &[][..]),
        };
        match cmd {
            b"" => {}
            b"ayuda" => {
                self.out(
                    "comandos:\n  ayuda          esta lista\n  eco <texto>    repite el texto\n  \
                     tiempo         hace cuánto arrancó nsos\n  \
                     red            la configuración de red\n  \
                     dns <nombre> [servidor]  la dirección de un nombre\n  \
                     tcp <máquina> <puerto> <texto>  manda el texto por TCP y muestra la respuesta\n  \
                     ssh <usuario>@<máquina> [puerto]  se conecta por SSH (~. corta)\n  \
                     claves         las claves conocidas de servidores SSH\n  \
                     olvidar <máquina> [puerto]  olvida la clave de un servidor SSH\n  \
                     limpiar        borra la pantalla\n  \
                     salir          termina la consola\n"
                        .as_bytes(),
                );
            }
            b"eco" => {
                self.out(arg);
                self.out(b"\n");
            }
            b"tiempo" => {
                let ms = clock_ns() / 1_000_000;
                self.out("nsos arrancó hace ".as_bytes());
                self.out_num(ms / 1000);
                self.out(b",");
                let frac = ms % 1000;
                self.out(&[
                    b'0' + (frac / 100) as u8,
                    b'0' + (frac / 10 % 10) as u8,
                    b'0' + (frac % 10) as u8,
                ]);
                self.out(b" s\n");
            }
            b"red" => self.red(),
            b"dns" => self.dns(arg),
            b"tcp" => self.tcp(arg),
            b"ssh" => self.ssh(arg),
            b"claves" => self.claves(),
            b"olvidar" => self.olvidar(arg),
            b"limpiar" => {
                self.out(b"\x1b[2J\x1b[H");
            }
            b"salir" => {
                self.out(b"chau\n");
                return Some(0);
            }
            _ => {
                self.out(b"no conozco \"");
                self.out(cmd);
                self.out("\"; probá \"ayuda\"\n".as_bytes());
            }
        }
        None
    }
}

impl Shell {
    /// Pide a `red` la dirección de `name` (por DNS, al servidor `server` o
    /// al de la configuración si es `0.0.0.0`). Si no se puede, lo dice y
    /// `None`.
    fn resolve(&mut self, name: &[u8], server: [u8; 4]) -> Option<[u8; 4]> {
        let Some(net) = self.net.take() else {
            self.out("no hay red\n".as_bytes());
            return None;
        };
        let Some(bytes) = Bytes::new(name) else {
            self.net = Some(net);
            self.out("nombre demasiado largo\n".as_bytes());
            return None;
        };
        let reply = match net.send(tcp::Resolve {
            server,
            name: bytes,
        }) {
            Ok(c) => c.recv(),
            Err(_) => {
                self.out("la red se fue\n".as_bytes());
                return None;
            }
        };
        match reply {
            Ok(tcp::client::recv::Resolving::Resolved(c, m)) => {
                self.net = Some(c);
                Some(m.addr)
            }
            Ok(tcp::client::recv::Resolving::Unresolved(c, r)) => {
                self.net = Some(c);
                if r.code == 0 {
                    self.out("no encontré \"".as_bytes());
                    self.out(name);
                    self.out(b"\"\n");
                } else {
                    self.out("no pude resolver \"".as_bytes());
                    self.out(name);
                    self.out("\" (código ".as_bytes());
                    self.out_num(r.code as u64);
                    self.out(b")\n");
                }
                None
            }
            Err(_) => {
                self.out("la red se fue\n".as_bytes());
                None
            }
        }
    }

    /// Una máquina: en números o por nombre (DNS).
    fn host(&mut self, s: &[u8]) -> Option<[u8; 4]> {
        match parse_ip(s) {
            Some(ip) => Some(ip),
            None => self.resolve(s, [0; 4]),
        }
    }

    /// Escribe una dirección IPv4.
    fn out_ip(&mut self, ip: [u8; 4]) {
        for (i, b) in ip.into_iter().enumerate() {
            if i > 0 {
                self.out(b".");
            }
            self.out_num(b as u64);
        }
    }

    /// `red`: la configuración que usa `red` y de dónde salió.
    fn red(&mut self) {
        let Some(net) = self.net.take() else {
            self.out("no hay red\n".as_bytes());
            return;
        };
        let reply = match net.send(tcp::Info {}) {
            Ok(c) => c.recv(),
            Err(_) => {
                self.out("la red se fue\n".as_bytes());
                return;
            }
        };
        let (c, m) = match reply {
            Ok(tcp::client::recv::Asking::Config(c, m)) => (c, m),
            Err(_) => {
                self.out("la red se fue\n".as_bytes());
                return;
            }
        };
        self.net = Some(c);
        let from = |s: u8| match s {
            tcp_source::FIXED => " (fija)\n",
            _ => " (DHCP)\n",
        };
        if m.source == tcp_source::NONE {
            self.out("dirección: todavía ninguna (esperando DHCP)\n".as_bytes());
        } else {
            self.out("dirección: ".as_bytes());
            self.out_ip(m.addr);
            self.out(b"/");
            self.out_num(m.prefix as u64);
            self.out(from(m.source).as_bytes());
            self.out("puerta de enlace: ".as_bytes());
            if m.gateway == [0; 4] {
                self.out("ninguna\n".as_bytes());
            } else {
                self.out_ip(m.gateway);
                self.out(b"\n");
            }
        }
        if m.dns_source == tcp_source::NONE {
            self.out("servidor de nombres: ninguno\n".as_bytes());
        } else {
            self.out("servidor de nombres: ".as_bytes());
            self.out_ip(m.dns);
            self.out(from(m.dns_source).as_bytes());
        }
    }

    /// `dns <nombre> [servidor]`: la dirección del nombre.
    fn dns(&mut self, arg: &[u8]) {
        let mut words = arg.split(|&c| c == b' ').filter(|w| !w.is_empty());
        let name = words.next();
        let server = match words.next() {
            None => Some([0; 4]),
            Some(s) => parse_ip(s),
        };
        let (Some(name), Some(server), None) = (name, server, words.next()) else {
            self.out("uso: dns <nombre> [servidor]\n".as_bytes());
            return;
        };
        if let Some(ip) = self.resolve(name, server) {
            self.out(name);
            self.out(b": ");
            self.out_ip(ip);
            self.out(b"\n");
        }
    }

    /// Pide a `red` una conexión TCP. Si no se puede, lo dice y `None`.
    fn connect(&mut self, ip: [u8; 4], port: u16) -> Option<Data> {
        let Some(net) = self.net.take() else {
            self.out("no hay red\n".as_bytes());
            return None;
        };
        let reply = match net.send(tcp::Connect { addr: ip, port }) {
            Ok(c) => c.recv(),
            Err(_) => {
                self.out("la red se fue\n".as_bytes());
                return None;
            }
        };
        let data = match reply {
            Ok(tcp::client::recv::Connecting::Connected(c, m)) => {
                self.net = Some(c);
                Data::attach(Sys, m.data)
            }
            Ok(tcp::client::recv::Connecting::Refused(c, r)) => {
                self.net = Some(c);
                self.out("conexión rechazada (código ".as_bytes());
                self.out_num(r.code as u64);
                self.out(b")\n");
                return None;
            }
            Err(_) => {
                self.out("la red se fue\n".as_bytes());
                return None;
            }
        };
        Some(data)
    }

    /// `tcp <máquina> <puerto> <texto>`: se conecta, manda el texto (con un
    /// salto de línea), muestra lo que llegue en unos segundos y cierra.
    fn tcp(&mut self, arg: &[u8]) {
        let mut words = arg.splitn(3, |&c| c == b' ');
        let (Some(host), Some(port), text) = (
            words.next().filter(|w| !w.is_empty()),
            words.next().and_then(parse_port),
            words.next().unwrap_or(&[]),
        ) else {
            self.out("uso: tcp <máquina> <puerto> <texto>\n".as_bytes());
            return;
        };
        let Some(ip) = self.host(host) else {
            return;
        };
        let Some(data) = self.connect(ip, port) else {
            return;
        };
        self.out("conectado\n".as_bytes());
        let mut line = [0u8; LINE_MAX + 1];
        line[..text.len()].copy_from_slice(text);
        line[text.len()] = b'\n';
        let Some(msg) = Bytes::new(&line[..text.len() + 1]) else {
            return;
        };
        let Ok(mut data) = data.send(tcp_data::Send { data: msg }) else {
            self.out("la conexión se cerró\n".as_bytes());
            return;
        };
        // Lo que llegue, hasta que el otro lado cierre o pase el plazo.
        let t0 = clock_ns();
        loop {
            let left = TCP_WAIT_NS.saturating_sub(clock_ns() - t0);
            if left == 0 {
                break;
            }
            let mut items = [wait_item(
                data.handle(),
                signals::READABLE | signals::PEER_CLOSED,
            )];
            let _ = wait(&mut items, left);
            match data.try_recv() {
                Ok(tcp_data::client::recv::Open::Recv(c, m)) => {
                    self.out(m.data.as_slice());
                    data = c;
                }
                Err(RecvError::Violation { chan, .. }) | Err(RecvError::WouldBlock(chan)) => {
                    data = chan
                }
                // El otro lado cerró.
                Err(RecvError::Failed(_)) => {
                    self.out("(conexión cerrada)\n".as_bytes());
                    return;
                }
            }
        }
        self.out("(fin del plazo; cierro)\n".as_bytes());
    }
}

/// Cuota de memoria de la cell `ssh`, en marcos (4 MiB): la imagen, los
/// dos búferes de paquetes de 36 KiB y lo que pida `sunset`.
const SSH_QUOTA: u64 = 1024;
/// Dónde mapea la consola, un momento, la configuración de la cell `ssh`.
const SSH_CONFIG_VADDR: u64 = 0x3000_0000;
/// Largo máximo del usuario.
const USER_MAX: usize = 64;

type Relay = Chan<Sys, terminal::server::Open>;
type Hostkey = Chan<Sys, hostkey::server::Ready>;

/// A qué servidor se conecta la cell `ssh`: como lo escribió la persona.
struct Target<'a> {
    host: &'a [u8],
    port: u16,
}

impl Shell {
    /// `ssh usuario@máquina [puerto]`: abre la conexión, arranca la cell `ssh`
    /// con ella y le pasa el teclado hasta que termine (ver `docs/ssh.md`).
    /// La cell no tiene más que esa conexión, su terminal, la configuración
    /// y el canal para preguntar por la clave del servidor: lo que mande un
    /// servidor hostil lo parsea ella, pero la clave la decide la consola.
    fn ssh(&mut self, arg: &[u8]) {
        let mut words = arg.split(|&c| c == b' ').filter(|w| !w.is_empty());
        let target = words.next().unwrap_or(&[]);
        let port = match words.next() {
            None => Some(22),
            Some(p) => parse_port(p),
        };
        let at = target.iter().position(|&c| c == b'@');
        let (Some(at), Some(port), None) = (at, port, words.next()) else {
            self.out("uso: ssh usuario@máquina [puerto]\n".as_bytes());
            return;
        };
        let (user, host) = (&target[..at], &target[at + 1..]);
        if host.is_empty() {
            self.out("uso: ssh usuario@máquina [puerto]\n".as_bytes());
            return;
        }
        if !known_hosts::valid_host(host) {
            self.out("máquina inválida\n".as_bytes());
            return;
        }
        if user.is_empty() || user.len() > USER_MAX || !user.iter().all(|c| c.is_ascii_graphic()) {
            self.out("usuario inválido\n".as_bytes());
            return;
        }
        let Some(ip) = self.host(host) else {
            return;
        };
        if !self.known.load() {
            self.out(
                "no pude leer las claves conocidas del almacén; las de ahora no se guardan\n"
                    .as_bytes(),
            );
        }
        let Some(cfg) = config(user, host) else {
            self.out("ssh: sin memoria\n".as_bytes());
            return;
        };
        let Some(data) = self.connect(ip, port) else {
            let _ = cap_drop(cfg);
            return;
        };
        let Ok((theirs, mine)) = channel_create_for(terminal::ID) else {
            let _ = cap_drop(cfg);
            self.out("ssh: sin memoria\n".as_bytes());
            return;
        };
        let Ok(relay) = Relay::open(Sys, mine) else {
            let _ = cap_drop(cfg);
            let _ = cap_drop(theirs);
            return;
        };
        let Ok((hk_theirs, hk_mine)) = channel_create_for(hostkey::ID) else {
            let _ = cap_drop(cfg);
            let _ = cap_drop(theirs);
            self.out("ssh: sin memoria\n".as_bytes());
            return;
        };
        let Ok(hk) = Hostkey::open(Sys, hk_mine) else {
            let _ = cap_drop(cfg);
            let _ = cap_drop(theirs);
            let _ = cap_drop(hk_theirs);
            return;
        };
        let caps = [theirs, data.into_raw(), cfg, hk_theirs];
        let cell = match cell_spawn_with_quota(bootstrap(3), &caps, SSH_QUOTA) {
            Ok(c) => c,
            Err(_) => {
                // Las capacidades que no se movieron se sueltan al terminar
                // la consola; acá no quedan referencias a ellas.
                self.out("ssh: no pude arrancar la cell ssh\n".as_bytes());
                return;
            }
        };
        self.relay(relay, hk, cell, &Target { host, port });
        let _ = cap_drop(cell);
    }

    /// La cell `ssh` pregunta por la clave del servidor (`KnownHosts.check`
    /// en `verification/lean`): conocida, sigue; cambiada, avisa y corta
    /// sin preguntar; desconocida, pregunta acá, en la terminal de la
    /// consola (la cell no puede contestarse sola), y solo si la persona
    /// dice que sí la guarda. `None` si se cerró la terminal.
    fn check_hostkey(&mut self, to: &Target<'_>, kind: &[u8], hash: &[u8; 32]) -> Option<bool> {
        match self.known.table.classify(to.host, to.port, hash) {
            Verdict::Known => Some(true),
            Verdict::Changed(old) => {
                self.out("\n¡CUIDADO! cambió la clave de ".as_bytes());
                self.out_target(to);
                self.out(".\n  guardada: ".as_bytes());
                self.out(&fingerprint::format(&old));
                self.out("\n  ahora:    ".as_bytes());
                self.out(&fingerprint::format(hash));
                self.out(
                    "\nPuede haber alguien en el medio: no me conecto.\n\
                     Si el cambio es legítimo (se reinstaló el servidor), \
                     \"olvidar\" la clave vieja y volver a conectarse:\n"
                        .as_bytes(),
                );
                // El comando, en un solo mensaje: la cell `ssh` termina en
                // cuanto se le contesta, y el kernel lo avisa en la consola.
                let mut num = [0u8; 20];
                let i = decimal(to.port as u64, &mut num);
                let port: &[u8] = if to.port != 22 { &num[i..] } else { b"" };
                let sep: &[u8] = if port.is_empty() { b"" } else { b" " };
                self.out_joined(&[b"  olvidar ", to.host, sep, port, b"\n"]);
                Some(false)
            }
            Verdict::Unknown => {
                self.out(b"\n");
                self.out_target(to);
                self.out(" no está en las claves conocidas.\nclave del servidor (".as_bytes());
                self.out_clean(kind);
                self.out(b"):\n  ");
                self.out(&fingerprint::format(hash));
                self.out("\n¿es la que esperás? (s/n) ".as_bytes());
                let yes = self.yes_no()?;
                if yes {
                    let (_, saved) = self
                        .known
                        .update(|t| t.insert(to.host, to.port, hash).is_ok());
                    if !saved {
                        self.out(
                            "(no se pudo guardar en el almacén: vale hasta que se apague)\n"
                                .as_bytes(),
                        );
                    }
                }
                Some(yes)
            }
        }
    }

    /// Lee `s` o `n` del teclado de la consola (lo demás se ignora).
    fn yes_no(&mut self) -> Option<bool> {
        loop {
            let t = self.term.take()?;
            match t.recv() {
                Ok(terminal::client::recv::Open::Keys(t, k)) => {
                    self.term = Some(t);
                    for &b in k.data.as_slice() {
                        let yes = match b {
                            b's' | b'S' => true,
                            b'n' | b'N' => false,
                            _ => continue,
                        };
                        self.out(&[b, b'\n']);
                        return Some(yes);
                    }
                }
                Err(RecvError::WouldBlock(t)) | Err(RecvError::Violation { chan: t, .. }) => {
                    self.term = Some(t)
                }
                Err(RecvError::Failed(_)) => return None,
            }
        }
    }

    /// `máquina (puerto n)`.
    fn out_target(&mut self, to: &Target<'_>) {
        self.out(to.host);
        self.out(" (puerto ".as_bytes());
        self.out_num(to.port as u64);
        self.out(b")");
    }

    /// Texto que mandó la cell `ssh`: solo ASCII visible.
    fn out_clean(&mut self, s: &[u8]) {
        for &b in s {
            self.out(&[if b.is_ascii_graphic() { b } else { b'?' }]);
        }
    }

    /// Dónde quedan las claves, si no es el almacén.
    fn out_place(&mut self) {
        match self.known.place() {
            known::Where::Store => {}
            known::Where::Memory => {
                self.out("(no hay almacén: valen hasta que se apague)\n".as_bytes());
            }
            known::Where::Broken => {
                self.out(
                    "(no pude usar el almacén: las de ahora valen hasta que se apague)\n"
                        .as_bytes(),
                );
            }
        }
    }

    /// `claves`: las claves conocidas.
    fn claves(&mut self) {
        self.known.load();
        if self.known.table.is_empty() {
            self.out("no hay claves conocidas\n".as_bytes());
        }
        for i in 0..self.known.table.len() {
            let e = self.known.table.entries()[i];
            self.out(e.host());
            self.out(b" ");
            self.out_num(e.port() as u64);
            self.out(b" ");
            self.out(&fingerprint::format(e.hash()));
            self.out(b"\n");
        }
        self.out_place();
    }

    /// `olvidar <máquina> [puerto]`: saca una clave (para cuando cambió a
    /// propósito).
    fn olvidar(&mut self, arg: &[u8]) {
        let mut words = arg.split(|&c| c == b' ').filter(|w| !w.is_empty());
        let host = words.next().unwrap_or(&[]);
        let port = match words.next() {
            None => Some(22),
            Some(p) => parse_port(p),
        };
        let (Some(port), None) = (port, words.next()) else {
            self.out("uso: olvidar <máquina> [puerto]\n".as_bytes());
            return;
        };
        if !known_hosts::valid_host(host) {
            self.out("uso: olvidar <máquina> [puerto]\n".as_bytes());
            return;
        }
        let to = Target { host, port };
        let (removed, saved) = self.known.update(|t| t.remove(host, port));
        if removed {
            self.out("olvidé la clave de ".as_bytes());
        } else {
            self.out("no tenía la clave de ".as_bytes());
        }
        self.out_target(&to);
        self.out(b"\n");
        if !saved {
            self.out_place();
        }
    }

    /// Hace de kernel para la cell `ssh`: le manda el teclado sin esperar
    /// (si su cola está llena, las teclas se pierden, como con el kernel) y
    /// escribe lo que ella escribe, hasta que termine. Cuando pregunta por
    /// la clave del servidor, contesta (`check_hostkey`).
    fn relay(&mut self, relay: Relay, hk: Hostkey, cell: CapHandle, to: &Target<'_>) {
        let mut relay = Some(relay);
        let mut hk = Some(hk);
        loop {
            // Si terminó antes de leer su cola, lo que escribió ya está ahí.
            let exited = cell_status(cell, NONBLOCK).is_ok_and(|s| s.state != cell_state::RUNNING);
            // Lo que escribió la cell.
            while let Some(r) = relay.take() {
                match r.try_recv() {
                    Ok(terminal::server::recv::Open::Out(r, m)) => {
                        relay = Some(r);
                        if !self.out(m.data.as_slice()) {
                            return;
                        }
                    }
                    Err(RecvError::WouldBlock(r)) => {
                        relay = Some(r);
                        break;
                    }
                    Err(RecvError::Violation { chan, .. }) => relay = Some(chan),
                    // La cell terminó y no queda nada por leer.
                    Err(RecvError::Failed(_)) => {}
                }
            }
            if exited {
                return;
            }
            // La pregunta por la clave.
            if let Some(h) = hk.take() {
                match h.try_recv() {
                    Ok(hostkey::server::recv::Ready::Check(h, c)) => {
                        let mut hash = c.hash;
                        let answer = self.check_hostkey(to, c.kind.as_slice(), &hash);
                        hash.fill(0);
                        hk = match answer {
                            Some(true) => h.send(hostkey::Accept {}).ok(),
                            Some(false) => h.send(hostkey::Reject {}).ok(),
                            None => {
                                let _ = cell_kill(cell);
                                return;
                            }
                        };
                        continue;
                    }
                    Err(RecvError::WouldBlock(h)) | Err(RecvError::Violation { chan: h, .. }) => {
                        hk = Some(h)
                    }
                    // La cell cerró el canal: no pregunta más.
                    Err(RecvError::Failed(_)) => {}
                }
            }
            let Some(t) = &self.term else { return };
            let mut items = [
                wait_item(t.handle(), signals::READABLE | signals::PEER_CLOSED),
                wait_item(cell, signals::CELL_EXITED),
                match &relay {
                    Some(r) => wait_item(r.handle(), signals::READABLE | signals::PEER_CLOSED),
                    None => wait_item(cell, signals::CELL_EXITED),
                },
                match &hk {
                    Some(h) => wait_item(h.handle(), signals::READABLE | signals::PEER_CLOSED),
                    None => wait_item(cell, signals::CELL_EXITED),
                },
            ];
            let _ = wait(&mut items, WAIT_FOREVER);
            // El teclado, a la cell.
            let Some(t) = self.term.take() else { return };
            match t.try_recv() {
                Ok(terminal::client::recv::Open::Keys(t, k)) => {
                    self.term = Some(t);
                    if let Some(r) = relay.take() {
                        relay = match r.try_send(terminal::Keys { data: k.data }) {
                            Ok(r) => Some(r),
                            Err(TrySendError::Full(r)) => Some(r),
                            Err(TrySendError::Failed(_)) => None,
                        };
                    }
                }
                Err(RecvError::WouldBlock(t)) | Err(RecvError::Violation { chan: t, .. }) => {
                    self.term = Some(t)
                }
                Err(RecvError::Failed(_)) => {
                    let _ = cell_kill(cell);
                    return;
                }
            }
        }
    }
}

/// La configuración de la cell `ssh` (`usuario\nhost`), en un objeto de
/// memoria que ella solo puede leer.
fn config(user: &[u8], host: &[u8]) -> Option<CapHandle> {
    let m = mem_create(4096).ok()?;
    let Ok(map) = mem_map(m, SSH_CONFIG_VADDR, Rights::READ | Rights::WRITE) else {
        let _ = cap_drop(m);
        return None;
    };
    map.write_bytes(0, user);
    map.write_u8(user.len(), b'\n');
    map.write_bytes(user.len() + 1, host);
    let _ = mem_unmap(map);
    let ro = cap_dup(m, Rights::READ | Rights::GRANT);
    let _ = cap_drop(m);
    ro.ok()
}

/// `a.b.c.d`.
fn parse_ip(s: &[u8]) -> Option<[u8; 4]> {
    let mut ip = [0u8; 4];
    let mut parts = s.split(|&c| c == b'.');
    for b in ip.iter_mut() {
        *b = u8::try_from(parse_num(parts.next()?)?).ok()?;
    }
    parts.next().is_none().then_some(ip)
}

fn parse_port(s: &[u8]) -> Option<u16> {
    u16::try_from(parse_num(s)?).ok().filter(|&p| p != 0)
}

fn parse_num(s: &[u8]) -> Option<u32> {
    if s.is_empty() || s.len() > 5 {
        return None;
    }
    s.iter().try_fold(0u32, |n, &c| {
        c.is_ascii_digit().then(|| n * 10 + (c - b'0') as u32)
    })
}

fn trim(s: &[u8]) -> &[u8] {
    let a = s.iter().position(|&c| c != b' ').unwrap_or(s.len());
    let b = s.iter().rposition(|&c| c != b' ').map_or(a, |i| i + 1);
    &s[a..b]
}

fn main() -> i32 {
    let Ok(term) = Term::open(Sys, bootstrap(1)) else {
        return 1;
    };
    let mut sh = Shell {
        term: Some(term),
        line: [0; LINE_MAX],
        len: 0,
        after_cr: false,
        net: Tcp::open(Sys, bootstrap(2)).ok(),
        known: known::Known::new(),
    };
    if !sh.out(b"\nconsola de nsos; \"ayuda\" lista los comandos\n") || !sh.out(PROMPT) {
        return 2;
    }
    loop {
        let Some(t) = sh.term.take() else { return 2 };
        match t.recv() {
            Ok(terminal::client::recv::Open::Keys(t, k)) => {
                sh.term = Some(t);
                for &b in k.data.as_slice() {
                    if let Some(code) = sh.key(b) {
                        return code;
                    }
                }
            }
            // Algo fuera de protocolo: se descarta y se sigue.
            Err(RecvError::Violation { chan, .. }) => sh.term = Some(chan),
            Err(RecvError::WouldBlock(t)) => sh.term = Some(t),
            Err(RecvError::Failed(_)) => return 3,
        }
    }
}

/// Escribe `n` en decimal al final de `buf`; devuelve dónde empieza.
fn decimal(mut n: u64, buf: &mut [u8; 20]) -> usize {
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            return i;
        }
    }
}
