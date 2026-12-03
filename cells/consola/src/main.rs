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
//! Edición mínima: letras ASCII, borrar (`DEL` o `BS`) y Enter (`CR` o `LF`).
//! Comandos: `ayuda`, `eco <texto>`, `tiempo`, `tcp <ip> <puerto> <texto>`,
//! `limpiar`, `salir`.

#![no_std]
#![no_main]
#![deny(unsafe_code)]

use nsos_rt::abi::cap::signals;
use nsos_rt::contract::protocols::{tcp, tcp_data, terminal};
use nsos_rt::contract::{Bytes, Chan, RecvError};
use nsos_rt::{bootstrap, clock_ns, wait, wait_item, Sys};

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
                     tcp <ip> <puerto> <texto>  manda el texto por TCP y muestra la respuesta\n  \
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
    /// `tcp <ip> <puerto> <texto>`: se conecta, manda el texto (con un salto
    /// de línea), muestra lo que llegue en unos segundos y cierra.
    fn tcp(&mut self, arg: &[u8]) {
        let mut words = arg.splitn(3, |&c| c == b' ');
        let (Some(ip), Some(port), text) = (
            words.next().and_then(parse_ip),
            words.next().and_then(parse_port),
            words.next().unwrap_or(&[]),
        ) else {
            self.out("uso: tcp <ip> <puerto> <texto>\n".as_bytes());
            return;
        };
        let Some(net) = self.net.take() else {
            self.out("no hay red\n".as_bytes());
            return;
        };
        let reply = match net.send(tcp::Connect { addr: ip, port }) {
            Ok(c) => c.recv(),
            Err(_) => {
                self.out("la red se fue\n".as_bytes());
                return;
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
                return;
            }
            Err(_) => {
                self.out("la red se fue\n".as_bytes());
                return;
            }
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
