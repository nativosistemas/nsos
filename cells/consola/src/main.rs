//! Cell `consola`: una consola interactiva sobre el puerto serie.
//!
//! Capacidad de arranque 1: el canal de la terminal del kernel (cliente del
//! flujo `terminal`). Lo que se teclea llega en mensajes `Keys`; lo que esta
//! cell escribe va en `Out` y el kernel lo pone tal cual en la consola, sin
//! el prefijo `[consola]` de `debug_log`. Solo la cell que tiene este canal
//! lee el teclado y escribe sin prefijo.
//!
//! Capacidad de arranque 2, si hay red: el canal de pedidos de la cell `red`
//! (cliente del contrato `tcp`). Sin él, la consola no tiene red.
//!
//! Capacidad de arranque 3, si hay red: la imagen de la cell `ssh`, que
//! arranca el comando `ssh` (ver `docs/ssh.md`).
//!
//! Edición mínima: letras ASCII, borrar (`DEL` o `BS`) y Enter (`CR` o `LF`).
//! Comandos: `ayuda`, `eco <texto>`, `tiempo`, `red`, `dns <nombre>`,
//! `tcp <máquina> <puerto> <texto>`, `ssh usuario@máquina [puerto]`,
//! `limpiar`, `salir`. Una máquina es una dirección (`10.0.2.2`) o un
//! nombre, que resuelve `red` por DNS.

#![no_std]
#![no_main]
#![deny(unsafe_code)]

use nsos_rt::abi::cap::{signals, CapHandle};
use nsos_rt::abi::netcfg;
use nsos_rt::abi::syscall::{cell_state, flags::NONBLOCK, WAIT_FOREVER};
use nsos_rt::abi::{Error, Rights};
use nsos_rt::contract::protocols::{tcp, tcp_data, tcp_source, terminal};
use nsos_rt::contract::{Bytes, Chan, RecvError, TrySendError};
use nsos_rt::{
    bootstrap, cap_drop, cap_dup, cell_kill, cell_spawn_with_quota, cell_status,
    channel_create_for, clock_ns, mem_create, mem_map, mem_unmap, wait, wait_item, Sys,
};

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
    fn out_num(&mut self, mut n: u64) -> bool {
        let mut buf = [0u8; 20];
        let mut i = buf.len();
        loop {
            i -= 1;
            buf[i] = b'0' + (n % 10) as u8;
            n /= 10;
            if n == 0 {
                break;
            }
        }
        self.out(&buf[i..])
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
                     red            la dirección de la red y de dónde salió\n  \
                     dns <nombre>   la dirección de un nombre\n  \
                     tcp <máquina> <puerto> <texto>  manda el texto por TCP y muestra la respuesta\n  \
                     ssh <usuario>@<máquina> [puerto]  se conecta por SSH (~. corta)\n  \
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
            b"tcp" => self.tcp(arg),
            b"ssh" => self.ssh(arg),
            b"dns" => self.dns(arg),
            b"red" => self.red(),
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
    /// La dirección de `host`: escrita en números, o por DNS. Si no se
    /// puede, lo dice y `None`.
    fn address(&mut self, host: &[u8]) -> Option<[u8; 4]> {
        if let Some(ip) = parse_ip(host) {
            return Some(ip);
        }
        let Some(net) = self.net.take() else {
            self.out("no hay red\n".as_bytes());
            return None;
        };
        let Some(name) = Bytes::new(host) else {
            self.out("nombre demasiado largo\n".as_bytes());
            self.net = Some(net);
            return None;
        };
        let reply = match net.send(tcp::Resolve { name }) {
            Ok(c) => c.recv(),
            Err(_) => {
                self.out("la red se fue\n".as_bytes());
                return None;
            }
        };
        let why = match reply {
            Ok(tcp::client::recv::Resolving::Resolved(c, m)) => {
                self.net = Some(c);
                return Some(m.addr);
            }
            Ok(tcp::client::recv::Resolving::NotFound(c, m)) => {
                self.net = Some(c);
                m.code
            }
            Err(_) => {
                self.out("la red se fue\n".as_bytes());
                return None;
            }
        };
        let msg = match u16::try_from(why).ok().and_then(Error::from_code) {
            Some(Error::InvalidArgs) => "no es un nombre ni una dirección",
            Some(Error::Unsupported) => "no hay servidor de nombres",
            Some(Error::TimedOut) => "el servidor de nombres no contestó",
            _ => "no encontré",
        };
        self.out(msg.as_bytes());
        self.out(b" \"");
        self.out(host);
        self.out(b"\"\n");
        None
    }

    /// `dns <nombre>`: la dirección de un nombre.
    fn dns(&mut self, arg: &[u8]) {
        if arg.is_empty() || arg.contains(&b' ') {
            self.out("uso: dns <nombre>\n".as_bytes());
            return;
        }
        if let Some(ip) = self.address(arg) {
            let mut buf = [0u8; 15];
            self.out(arg);
            self.out(b": ");
            self.out(ip_text(ip, &mut buf));
            self.out(b"\n");
        }
    }

    /// `red`: la configuración de la red y de dónde salió.
    fn red(&mut self) {
        let Some(net) = self.net.take() else {
            self.out("no hay red\n".as_bytes());
            return;
        };
        let cfg = match net.send(tcp::Info {}).map(|c| c.recv()) {
            Ok(Ok(tcp::client::recv::Asking::Config(c, m))) => {
                self.net = Some(c);
                m
            }
            _ => {
                self.out("la red se fue\n".as_bytes());
                return;
            }
        };
        let from = |s: u8| -> &'static [u8] {
            match s {
                tcp_source::DHCP => b" (DHCP)\n",
                tcp_source::FIXED => b" (fija)\n",
                _ => b"\n",
            }
        };
        let mut buf = [0u8; 15];
        if cfg.source == tcp_source::NONE {
            self.out("dirección: todavía ninguna (esperando DHCP)\n".as_bytes());
        } else {
            self.out("dirección: ".as_bytes());
            self.out(ip_text(cfg.addr, &mut buf));
            self.out(b"/");
            self.out_num(cfg.prefix as u64);
            self.out(from(cfg.source));
            if cfg.gateway != [0; 4] {
                self.out(b"puerta de enlace: ");
                self.out(ip_text(cfg.gateway, &mut buf));
                self.out(b"\n");
            }
        }
        if cfg.dns_source == tcp_source::NONE {
            self.out("servidor de nombres: ninguno\n".as_bytes());
        } else {
            self.out(b"servidor de nombres: ");
            self.out(ip_text(cfg.dns, &mut buf));
            self.out(from(cfg.dns_source));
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
            words.next().filter(|h| !h.is_empty()),
            words.next().and_then(parse_port),
            words.next().unwrap_or(&[]),
        ) else {
            self.out("uso: tcp <máquina> <puerto> <texto>\n".as_bytes());
            return;
        };
        let Some(ip) = self.address(host) else {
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

impl Shell {
    /// `ssh usuario@máquina [puerto]`: abre la conexión, arranca la cell `ssh`
    /// con ella y le pasa el teclado hasta que termine (ver `docs/ssh.md`).
    /// La cell no tiene más que esa conexión, su terminal y la
    /// configuración: lo que mande un servidor hostil lo parsea ella.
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
        if user.is_empty() || user.len() > USER_MAX || !user.iter().all(|c| c.is_ascii_graphic()) {
            self.out("usuario inválido\n".as_bytes());
            return;
        }
        let Some(ip) = self.address(host) else {
            return;
        };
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
        let cell =
            match cell_spawn_with_quota(bootstrap(3), &[theirs, data.into_raw(), cfg], SSH_QUOTA) {
                Ok(c) => c,
                Err(_) => {
                    // Las capacidades que no se movieron se sueltan al terminar
                    // la consola; acá no quedan referencias a ellas.
                    self.out("ssh: no pude arrancar la cell ssh\n".as_bytes());
                    return;
                }
            };
        self.relay(relay, cell);
        let _ = cap_drop(cell);
    }

    /// Hace de kernel para la cell `ssh`: le manda el teclado sin esperar
    /// (si su cola está llena, las teclas se pierden, como con el kernel) y
    /// escribe lo que ella escribe, hasta que termine.
    fn relay(&mut self, relay: Relay, cell: CapHandle) {
        let mut relay = Some(relay);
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
            let Some(t) = &self.term else { return };
            let mut items = [
                wait_item(t.handle(), signals::READABLE | signals::PEER_CLOSED),
                wait_item(cell, signals::CELL_EXITED),
                match &relay {
                    Some(r) => wait_item(r.handle(), signals::READABLE | signals::PEER_CLOSED),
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

/// `a.b.c.d` (`nsos_abi::netcfg::parse_ipv4`).
fn parse_ip(s: &[u8]) -> Option<[u8; 4]> {
    netcfg::parse_ipv4(s)
}

/// Escribe una dirección en `out`.
fn ip_text(addr: [u8; 4], out: &mut [u8; 15]) -> &[u8] {
    let n = netcfg::format_ipv4(addr, out);
    &out[..n]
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
