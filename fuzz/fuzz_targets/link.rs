//! Enlace autenticado entre máquinas (`crates/link`). Dos partes:
//!
//! * Tramas cualesquiera: `parse_hello` y `parse_data` no entran en pánico,
//!   y una sesión sin la clave no acepta ninguna.
//! * Un canal con un atacante en el medio: el fuzzer decide, trama por
//!   trama, si llega intacta, cambiada, repetida, o se pierde. La punta que
//!   recibe acepta exactamente las tramas intactas que llegan en orden, sin
//!   huecos (como `Link.accepts` en `verification/lean`), y entrega sus
//!   datos tal cual.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nsos_link::{parse_data, parse_hello, Role, Session, DATA_OVERHEAD, NONCE_LEN};

const PSK: [u8; 32] = [7; 32];
const N1: [u8; NONCE_LEN] = [1; NONCE_LEN];
const N2: [u8; NONCE_LEN] = [2; NONCE_LEN];

fuzz_target!(|data: &[u8]| {
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    // Un receptor real, con la clave: tramas arbitrarias nunca pasan.
    let mut rx = Session::new(&PSK, Role::Dest, &N1, &N2);
    if mode % 2 == 0 {
        let _ = parse_hello(rest);
        if let Ok(p) = parse_data(rest) {
            assert!(p.covered.len() + p.tag.len() == rest.len());
        }
        assert!(rx.open(rest).is_err(), "aceptó una trama sin la clave");
        assert_eq!(rx.received(), 0);
        return;
    }
    let mut tx = Session::new(&PSK, Role::Origin, &N1, &N2);
    let mut next = 0u64; // la próxima que el receptor tiene que aceptar
    let mut last: Option<(Vec<u8>, u64)> = None;
    let mut out = [0u8; 64 + DATA_OVERHEAD];
    for op in rest.chunks(3) {
        let (kind, a, b) = (op[0], *op.get(1).unwrap_or(&0), *op.get(2).unwrap_or(&0));
        let (frame, seq, intact) = match kind % 4 {
            // Trama nueva: intacta o con un byte cambiado.
            0 | 1 => {
                let len = (a % 64) as usize;
                let payload: Vec<u8> = (0..len).map(|i| b.wrapping_add(i as u8)).collect();
                let seq = tx.sent();
                let n = tx.seal(&payload, &mut out).unwrap();
                let mut f = out[..n].to_vec();
                last = Some((f.clone(), seq));
                let intact = kind % 4 == 0;
                if !intact {
                    let i = a as usize % n;
                    f[i] ^= b | 1;
                }
                (f, seq, intact)
            }
            // Repetir la última trama sellada.
            2 => match &last {
                Some((f, seq)) => (f.clone(), *seq, true),
                None => continue,
            },
            // Se pierde una trama nueva.
            _ => {
                let _ = tx.seal(&[a], &mut out).unwrap();
                continue;
            }
        };
        let r = rx.open(&frame);
        let should = intact && seq == next;
        assert_eq!(
            r.is_ok(),
            should,
            "seq {seq}, esperaba {next}, intacta {intact}"
        );
        if should {
            let p = parse_data(&frame).unwrap();
            assert_eq!(r.unwrap(), p.data);
            next += 1;
        }
        assert_eq!(rx.received(), next);
    }
});
