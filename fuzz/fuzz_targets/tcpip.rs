//! La pila TCP/IP de la cell `red` (`crates/tcpip`, sobre smoltcp) con
//! tramas cualesquiera de la red, en dos pilas: una con dirección fija, una
//! conexión saliente, un puerto escuchando y una pregunta al servidor de
//! nombres en curso; otra pidiendo la dirección por DHCP. Ninguna secuencia
//! de tramas las hace entrar en pánico, lo que mandan nunca pasa del MTU (lo
//! que entra en un mensaje de IPC), y si DHCP configura algo, el prefijo es
//! de 32 bits o menos.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nsos_tcpip::{Ipv4Config, Net, Setup, Storage, CONNS, MTU};

fn stack<'a>(
    storage: &'a mut Storage<'a>,
    bufs: &'a mut [[u8; 512]; 2 * CONNS],
    setup: Setup,
) -> Net<'a> {
    let (rx, tx) = bufs.split_at_mut(CONNS);
    let mut rx = rx.iter_mut();
    let mut tx = tx.iter_mut();
    let buffers =
        core::array::from_fn(|_| (&mut rx.next().unwrap()[..], &mut tx.next().unwrap()[..]));
    Net::new([2, 0, 0, 0, 0, 1], setup, storage, buffers, 0)
}

fuzz_target!(|data: &[u8]| {
    let (mut s1, mut s2) = (Storage::default(), Storage::default());
    let (mut b1, mut b2) = ([[0u8; 512]; 2 * CONNS], [[0u8; 512]; 2 * CONNS]);
    let mut fixed = stack(
        &mut s1,
        &mut b1,
        Setup {
            fixed: Some(Ipv4Config {
                addr: [10, 0, 2, 15],
                prefix: 24,
                gateway: Some([10, 0, 2, 2]),
            }),
            dns: Some([10, 0, 2, 3]),
            seed: 1,
        },
    );
    let mut dhcp = stack(
        &mut s2,
        &mut b2,
        Setup {
            fixed: None,
            dns: None,
            seed: 2,
        },
    );
    let out = fixed.connect([10, 0, 2, 2], 7777);
    let srv = fixed.listen(22);
    let mut query = fixed.resolve(b"servidor.prueba").ok();
    let mut t = 0u64;
    let mut f = [0u8; MTU];
    // Tramas: un byte de largo y los bytes.
    let mut rest = data;
    while let Some((&n, tail)) = rest.split_first() {
        let n = (n as usize).min(tail.len());
        fixed.ingress(&tail[..n]);
        dhcp.ingress(&tail[..n]);
        rest = &tail[n..];
        fixed.poll(t);
        dhcp.poll(t);
        t += 37;
        for c in [out, srv].into_iter().flatten() {
            let _ = fixed.state(c);
            fixed.send(c, b"hola");
            fixed.recv_with(c, |d| d.len());
        }
        if let Some(q) = query.take() {
            query = fixed.query_result(q).err();
        }
        if let Some((_, p)) = dhcp.status().addr {
            assert!(p <= 32);
        }
        for net in [&mut fixed, &mut dhcp] {
            while let Some(n) = net.egress(&mut f) {
                assert!(n <= MTU);
            }
        }
    }
});
