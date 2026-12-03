//! La pila TCP/IP de la cell `red` (`crates/tcpip`, sobre smoltcp) con
//! tramas cualesquiera de la red: con una conexión saliente y un puerto
//! escuchando, ninguna secuencia de tramas la hace entrar en pánico, y lo
//! que manda nunca pasa del MTU (lo que entra en un mensaje de IPC).
#![no_main]

use libfuzzer_sys::fuzz_target;
use nsos_tcpip::{Ipv4Config, Net, CONNS, MTU};

fuzz_target!(|data: &[u8]| {
    let mut storage: [_; CONNS] = Default::default();
    let mut bufs = [[0u8; 512]; 2 * CONNS];
    let (rx, tx) = bufs.split_at_mut(CONNS);
    let mut rx = rx.iter_mut();
    let mut tx = tx.iter_mut();
    let buffers =
        core::array::from_fn(|_| (&mut rx.next().unwrap()[..], &mut tx.next().unwrap()[..]));
    let mut net = Net::new(
        [2, 0, 0, 0, 0, 1],
        Ipv4Config {
            addr: [10, 0, 2, 15],
            prefix: 24,
            gateway: [10, 0, 2, 2],
        },
        &mut storage,
        buffers,
        0,
    );
    let out = net.connect([10, 0, 2, 2], 7777);
    let srv = net.listen(22);
    let mut t = 0u64;
    let mut f = [0u8; MTU];
    // Tramas: un byte de largo y los bytes.
    let mut rest = data;
    while let Some((&n, tail)) = rest.split_first() {
        let n = (n as usize).min(tail.len());
        net.ingress(&tail[..n]);
        rest = &tail[n..];
        net.poll(t);
        t += 37;
        for c in [out, srv].into_iter().flatten() {
            let _ = net.state(c);
            net.send(c, b"hola");
            net.recv_with(c, |d| d.len());
        }
        while let Some(n) = net.egress(&mut f) {
            assert!(n <= MTU);
        }
    }
});
