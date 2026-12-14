//! Cell `ssh`: un cliente SSH (`crates/ssh`, sobre sunset). La arranca la
//! consola con el comando `ssh usuario@ip [puerto]` (ver `docs/ssh.md`).
//!
//! Capacidades de arranque, nada más:
//! 1. Una terminal (cliente del flujo `terminal`) cuya otra punta es la
//!    consola: le llegan las teclas y escribe ahí. La consola hace de
//!    kernel: reenvía el teclado sin esperar y escribe lo que llega.
//! 2. La conexión TCP con el servidor, ya abierta (cliente de
//!    `tcp_data`): la pidió la consola a `red`.
//! 3. Un `Memory` de solo lectura con `usuario\nhost`.
//! 4. El canal para preguntarle a la consola por la clave del servidor
//!    (cliente de `hostkey`): esta cell manda el SHA-256 de la clave y la
//!    consola, que tiene el `known_hosts`, decide si se sigue.
//!
//! No tiene el canal de pedidos de `red` (no abre otras conexiones), ni la
//! terminal de verdad, ni el almacén (no puede tocar `known_hosts`), ni
//! nada más: lo que manda un servidor hostil lo parsea esta cell, y si la
//! rompe, eso es todo lo que alcanza.
//!
//! Termina con 0 si la sesión terminó bien (el servidor cerró, `~.`, o la
//! persona no aceptó la clave), 1 si no pudo entrar y 2 si hubo un error.

#![no_std]
#![no_main]
#![deny(unsafe_code)]

use nsos_rt::abi::cap::signals;
use nsos_rt::abi::syscall::WAIT_FOREVER;
use nsos_rt::abi::Rights;
use nsos_rt::contract::protocols::{hostkey, tcp_data, terminal};
use nsos_rt::contract::{Bytes, Chan, RecvError};
use nsos_rt::{bootstrap, mem_map, memory, wait, wait_item, Sys};
use nsos_ssh::session::BUF;
use nsos_ssh::{End, Session};

type TermChan = Chan<Sys, terminal::client::Open>;
type Data = Chan<Sys, tcp_data::client::Open>;
type HostkeyChan = Chan<Sys, hostkey::client::Ready>;

const CONFIG_VADDR: u64 = 0x2000_0000;
/// Lo más que se lee de la configuración.
const CONFIG_MAX: usize = 130;

nsos_rt::entry!(main);

/// La terminal (la consola). Las teclas que llegan mientras se espera una
/// respuesta (`read_key`) y sobran, quedan para después.
struct Term {
    chan: Option<TermChan>,
    hostkey: Option<HostkeyChan>,
    early: [u8; 224],
    early_len: usize,
    early_pos: usize,
}

impl Term {
    /// Una tecla ya recibida, si hay.
    fn early_key(&mut self) -> Option<u8> {
        (self.early_pos < self.early_len).then(|| {
            self.early_pos += 1;
            self.early[self.early_pos - 1]
        })
    }

    /// Las teclas que llegaron, sin esperar. `None`: la terminal se cerró.
    fn try_keys(&mut self, out: &mut [u8; 224]) -> Option<usize> {
        let t = self.chan.take()?;
        match t.try_recv() {
            Ok(terminal::client::recv::Open::Keys(t, k)) => {
                self.chan = Some(t);
                let d = k.data.as_slice();
                out[..d.len()].copy_from_slice(d);
                Some(d.len())
            }
            Err(RecvError::WouldBlock(t)) | Err(RecvError::Violation { chan: t, .. }) => {
                self.chan = Some(t);
                Some(0)
            }
            Err(RecvError::Failed(_)) => None,
        }
    }
}

impl nsos_ssh::Term for Term {
    fn write(&mut self, b: &[u8]) {
        for chunk in b.chunks(224) {
            let (Some(t), Some(data)) = (self.chan.take(), Bytes::new(chunk)) else {
                return;
            };
            self.chan = t.send(terminal::Out { data }).ok();
        }
    }

    fn read_key(&mut self) -> Option<u8> {
        loop {
            if let Some(k) = self.early_key() {
                return Some(k);
            }
            let t = self.chan.take()?;
            match t.recv() {
                Ok(terminal::client::recv::Open::Keys(t, k)) => {
                    self.chan = Some(t);
                    let d = k.data.as_slice();
                    self.early[..d.len()].copy_from_slice(d);
                    self.early_len = d.len();
                    self.early_pos = 0;
                }
                Err(RecvError::WouldBlock(t)) | Err(RecvError::Violation { chan: t, .. }) => {
                    self.chan = Some(t)
                }
                Err(RecvError::Failed(_)) => return None,
            }
        }
    }

    /// Le pregunta a la consola. Si el canal falla, no se acepta.
    fn hostkey(&mut self, kind: &[u8], hash: &[u8; 32]) -> Option<bool> {
        let h = self.hostkey.take()?;
        let kind = Bytes::new(&kind[..kind.len().min(32)])?;
        match h.call(hostkey::Check { hash: *hash, kind }) {
            Ok(hostkey::client::recv::Checking::Accept(h, _)) => {
                self.hostkey = Some(h);
                Some(true)
            }
            Ok(hostkey::client::recv::Checking::Reject(h, _)) => {
                self.hostkey = Some(h);
                Some(false)
            }
            Err(_) => None,
        }
    }
}

/// Manda por TCP lo que la sesión tenga para mandar. `false` si la
/// conexión se cerró.
fn flush(s: &mut Session<'_>, data: &mut Option<Data>) -> bool {
    loop {
        let out = s.net_out();
        if out.is_empty() {
            return true;
        }
        let n = out.len().min(224);
        let (Some(d), Some(msg)) = (data.take(), Bytes::new(&out[..n])) else {
            return false;
        };
        match d.send(tcp_data::Send { data: msg }) {
            Ok(d) => *data = Some(d),
            Err(_) => return false,
        }
        s.net_sent(n);
    }
}

/// `usuario\nhost`.
fn config() -> Option<([u8; CONFIG_MAX], usize, usize)> {
    let m = mem_map(bootstrap(3), CONFIG_VADDR, Rights::READ).ok()?;
    let mut buf = [0u8; CONFIG_MAX];
    let mut len = 0;
    while len < CONFIG_MAX && len < m.len() {
        let b = m.read_u8(len);
        if b == 0 {
            break;
        }
        buf[len] = b;
        len += 1;
    }
    let nl = buf[..len].iter().position(|&c| c == b'\n')?;
    Some((buf, nl, len))
}

fn main() -> i32 {
    let (Ok(chan), Ok(data), Ok(hk)) = (
        TermChan::open(Sys, bootstrap(1)),
        Data::open(Sys, bootstrap(2)),
        HostkeyChan::open(Sys, bootstrap(4)),
    ) else {
        return 2;
    };
    let mut term = Term {
        chan: Some(chan),
        hostkey: Some(hk),
        early: [0; 224],
        early_len: 0,
        early_pos: 0,
    };
    let mut data = Some(data);
    let Some((cfg, nl, len)) = config() else {
        return 2;
    };
    let (Ok(user), Ok(host)) = (
        core::str::from_utf8(&cfg[..nl]),
        core::str::from_utf8(&cfg[nl + 1..len]),
    ) else {
        return 2;
    };
    let (Ok(inbuf), Ok(outbuf)) = (memory(BUF), memory(BUF)) else {
        nsos_ssh::Term::write(&mut term, "ssh: sin memoria\r\n".as_bytes());
        return 2;
    };
    let Some(mut s) = Session::new(inbuf, outbuf, user, host) else {
        return 2;
    };
    let end = run(&mut s, &mut term, &mut data);
    let (msg, code): (&str, i32) = match end {
        End::Closed(_) => ("conexión cerrada", 0),
        End::Escaped => ("cortado con ~.", 0),
        End::HostkeyRejected => ("clave del servidor no aceptada; no me conecto", 0),
        End::AuthFailed => ("no pude entrar", 1),
        End::TermClosed => ("se cerró la terminal", 2),
        End::Error(_) => ("error del protocolo SSH", 2),
    };
    let t = &mut term;
    nsos_ssh::Term::write(t, b"\r\nssh: ");
    nsos_ssh::Term::write(t, msg.as_bytes());
    nsos_ssh::Term::write(t, b"\r\n");
    code
}

fn run(s: &mut Session<'_>, term: &mut Term, data: &mut Option<Data>) -> End {
    let mut keys = [0u8; 224];
    loop {
        if let Some(end) = s.poll(term) {
            return end;
        }
        if !flush(s, data) {
            s.net_closed();
            continue;
        }
        // Teclas que quedaron de una pregunta.
        let mut n = 0;
        while let Some(k) = term.early_key() {
            keys[n] = k;
            n += 1;
        }
        if n > 0 {
            if let Some(end) = s.keys(&keys[..n]) {
                return end;
            }
            continue;
        }
        let (Some(t), Some(d)) = (&term.chan, data.as_ref()) else {
            if term.chan.is_none() {
                return End::TermClosed;
            }
            // Sin conexión: que la sesión termine de procesar lo que tiene.
            s.net_closed();
            continue;
        };
        let mut items = [
            wait_item(t.handle(), signals::READABLE | signals::PEER_CLOSED),
            wait_item(d.handle(), signals::READABLE | signals::PEER_CLOSED),
        ];
        let _ = wait(&mut items, WAIT_FOREVER);
        match term.try_keys(&mut keys) {
            None => return End::TermClosed,
            Some(0) => {}
            Some(n) => {
                if let Some(end) = s.keys(&keys[..n]) {
                    return end;
                }
            }
        }
        if let Some(d) = data.take() {
            match d.try_recv() {
                Ok(tcp_data::client::recv::Open::Recv(d, m)) => {
                    *data = Some(d);
                    let mut rest = m.data.as_slice();
                    while !rest.is_empty() {
                        match s.net_in(rest) {
                            Ok(0) => {
                                // Búfer lleno: que la sesión avance.
                                if let Some(end) = s.poll(term) {
                                    return end;
                                }
                                if !flush(s, data) {
                                    s.net_closed();
                                }
                            }
                            Ok(k) => rest = &rest[k..],
                            Err(end) => return end,
                        }
                    }
                }
                Err(RecvError::WouldBlock(d)) | Err(RecvError::Violation { chan: d, .. }) => {
                    *data = Some(d)
                }
                // El servidor cerró la conexión.
                Err(RecvError::Failed(_)) => s.net_closed(),
            }
        }
    }
}
