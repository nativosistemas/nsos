//! El cliente SSH de la cell `ssh` (`crates/ssh`, sobre sunset) con bytes
//! cualesquiera de un servidor: ninguna secuencia lo hace entrar en
//! pánico. (Lo que se puede alcanzar sin conocer claves: la
//! identificación, el intercambio de claves y lo que viene antes de
//! cifrar; lo de después lo prueban los tests contra un servidor.)
#![no_main]

use libfuzzer_sys::fuzz_target;
use nsos_ssh::session::BUF;
use nsos_ssh::{Session, Term};

/// La persona: acepta la clave y teclea una contraseña.
struct Person {
    keys: &'static [u8],
}

impl Term for Person {
    fn write(&mut self, _b: &[u8]) {}
    fn read_key(&mut self) -> Option<u8> {
        let (&k, rest) = self.keys.split_first()?;
        self.keys = rest;
        Some(k)
    }
}

fuzz_target!(|data: &[u8]| {
    let (mut i, mut o) = (vec![0u8; BUF], vec![0u8; BUF]);
    let Some(mut s) = Session::new(&mut i, &mut o, "pablo", "10.0.2.2") else {
        return;
    };
    let mut term = Person { keys: b"sclave\r" };
    // De a pedazos: un byte de largo y los bytes.
    let mut rest = data;
    while let Some((&n, tail)) = rest.split_first() {
        let n = (n as usize).min(tail.len());
        let mut chunk = &tail[..n];
        rest = &tail[n..];
        while !chunk.is_empty() {
            match s.net_in(chunk) {
                Ok(0) | Err(_) => break,
                Ok(k) => chunk = &chunk[k..],
            }
            if s.poll(&mut term).is_some() {
                return;
            }
        }
        let k = s.net_out().len();
        s.net_sent(k);
        if s.poll(&mut term).is_some() {
            return;
        }
    }
    s.net_closed();
    let _ = s.poll(&mut term);
});
