//! Cell `consola`: una consola interactiva sobre el puerto serie.
//!
//! Capacidad de arranque 1: el canal de la terminal del kernel (cliente del
//! flujo `terminal`). Lo que se teclea llega en mensajes `Keys`; lo que esta
//! cell escribe va en `Out` y el kernel lo pone tal cual en la consola, sin
//! el prefijo `[consola]` de `debug_log`. Solo la cell que tiene este canal
//! lee el teclado y escribe sin prefijo.
//!
//! Edición mínima: letras ASCII, borrar (`DEL` o `BS`) y Enter (`CR` o `LF`).
//! Comandos: `ayuda`, `eco <texto>`, `tiempo`, `limpiar`, `salir`.

#![no_std]
#![no_main]
#![deny(unsafe_code)]

use nsos_rt::contract::protocols::terminal;
use nsos_rt::contract::{Bytes, Chan, RecvError};
use nsos_rt::{bootstrap, clock_ns, Sys};

type Term = Chan<Sys, terminal::client::Open>;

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
                     tiempo         hace cuánto arrancó nsos\n  limpiar        borra la pantalla\n  \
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
