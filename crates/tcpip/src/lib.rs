//! Pila TCP/IPv4 de la cell `red`, sobre [`smoltcp`].
//!
//! No toca hardware ni hace syscalls: las tramas Ethernet entran con
//! [`Net::ingress`] y salen con [`Net::egress`], y quien la usa (la cell
//! `red`) las lleva y trae del driver `virtnet` por el flujo `eth`. Así se
//! prueba en el host (dos pilas conectadas entre sí) y se fuzzea con tramas
//! cualesquiera (`fuzz/fuzz_targets/tcpip.rs`).
//!
//! Sin heap: los búferes de las conexiones los pone quien la crea. Las
//! tramas son Ethernet normales ([`MTU`]). La dirección IP es fija (todavía
//! sin DHCP).

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]

use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet, SocketStorage};
use smoltcp::phy::{self, Device, DeviceCapabilities, Medium};
use smoltcp::socket::tcp;
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, Ipv4Address};

/// Tamaño máximo de una trama Ethernet (sin el FCS): 1514 bytes, MTU de IP
/// de 1500. Viajan en pedazos por el flujo `eth` (`nsos_link::frag`).
pub const MTU: usize = 1514;
/// Tramas que esperan en cada sentido.
const FRAMES: usize = 4;
/// Conexiones simultáneas.
pub const CONNS: usize = 4;
/// Primer puerto local de las conexiones salientes.
const EPHEMERAL: u16 = 49152;

/// Una cola de tramas de largo fijo.
struct Frames {
    buf: [[u8; MTU]; FRAMES],
    len: [usize; FRAMES],
    head: usize,
    count: usize,
}

impl Frames {
    const fn new() -> Frames {
        Frames {
            buf: [[0; MTU]; FRAMES],
            len: [0; FRAMES],
            head: 0,
            count: 0,
        }
    }
    fn full(&self) -> bool {
        self.count == FRAMES
    }
    fn push(&mut self, f: &[u8]) -> bool {
        if self.full() || f.len() > MTU {
            return false;
        }
        let i = (self.head + self.count) % FRAMES;
        self.buf[i][..f.len()].copy_from_slice(f);
        self.len[i] = f.len();
        self.count += 1;
        true
    }
    fn pop(&mut self, out: &mut [u8; MTU]) -> Option<usize> {
        if self.count == 0 {
            return None;
        }
        let n = self.len[self.head];
        out[..n].copy_from_slice(&self.buf[self.head][..n]);
        self.head = (self.head + 1) % FRAMES;
        self.count -= 1;
        Some(n)
    }
}

/// El dispositivo de `smoltcp`: dos colas en memoria.
struct Dev {
    rx: Frames,
    tx: Frames,
}

/// Token de recepción: una trama sacada de la cola.
struct Rx {
    buf: [u8; MTU],
    len: usize,
}

/// Token de transmisión: escribe en la cola de salida.
struct Tx<'a>(&'a mut Frames);

impl phy::RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.buf[..self.len])
    }
}

impl phy::TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut buf = [0u8; MTU];
        let n = len.min(MTU);
        let r = f(&mut buf[..n]);
        // `smoltcp` no pide tramas más grandes que el MTU que anunciamos.
        self.0.push(&buf[..n]);
        r
    }
}

impl Device for Dev {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;

    fn receive(&mut self, _t: Instant) -> Option<(Rx, Tx<'_>)> {
        if self.tx.full() {
            return None;
        }
        let mut buf = [0u8; MTU];
        let len = self.rx.pop(&mut buf)?;
        Some((Rx { buf, len }, Tx(&mut self.tx)))
    }

    fn transmit(&mut self, _t: Instant) -> Option<Tx<'_>> {
        (!self.tx.full()).then_some(Tx(&mut self.tx))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ethernet;
        c.max_transmission_unit = MTU;
        c
    }
}

/// Configuración IPv4 fija.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ipv4Config {
    /// Dirección de esta máquina.
    pub addr: [u8; 4],
    /// Largo del prefijo de la red.
    pub prefix: u8,
    /// Puerta de enlace.
    pub gateway: [u8; 4],
}

/// Estado de una conexión, visto desde afuera.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnState {
    /// Esperando la respuesta del otro lado.
    Connecting,
    /// Establecida: se puede mandar y recibir.
    Open,
    /// El otro lado terminó de mandar (queda lo que ya llegó).
    PeerClosed,
    /// Cerrada o rechazada: se puede soltar.
    Closed,
}

/// Una conexión: su número en [`Net`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Conn(usize);

/// La pila.
pub struct Net<'a> {
    dev: Dev,
    iface: Interface,
    sockets: SocketSet<'a>,
    handles: [SocketHandle; CONNS],
    in_use: [bool; CONNS],
    next_port: u16,
}

impl<'a> Net<'a> {
    /// Crea la pila con la MAC del dispositivo, la configuración IPv4 y
    /// [`CONNS`] conexiones, cada una con sus búferes de recepción y envío.
    pub fn new(
        mac: [u8; 6],
        cfg: Ipv4Config,
        storage: &'a mut [SocketStorage<'a>; CONNS],
        buffers: [(&'a mut [u8], &'a mut [u8]); CONNS],
        now_ms: u64,
    ) -> Net<'a> {
        let mut dev = Dev {
            rx: Frames::new(),
            tx: Frames::new(),
        };
        let hw = HardwareAddress::Ethernet(EthernetAddress(mac));
        let mut iface = Interface::new(
            Config::new(hw),
            &mut dev,
            Instant::from_millis(now_ms as i64),
        );
        let [a, b, c, d] = cfg.addr;
        iface.update_ip_addrs(|ips| {
            let _ = ips.push(IpCidr::new(IpAddress::v4(a, b, c, d), cfg.prefix));
        });
        let [a, b, c, d] = cfg.gateway;
        let _ = iface
            .routes_mut()
            .add_default_ipv4_route(Ipv4Address::new(a, b, c, d));
        let mut sockets = SocketSet::new(&mut storage[..]);
        let handles = buffers.map(|(rx, tx)| {
            let s = tcp::Socket::new(tcp::SocketBuffer::new(rx), tcp::SocketBuffer::new(tx));
            sockets.add(s)
        });
        Net {
            dev,
            iface,
            sockets,
            handles,
            in_use: [false; CONNS],
            next_port: EPHEMERAL,
        }
    }

    /// Una trama que llegó de la red. `false` si no entra (se descarta).
    pub fn ingress(&mut self, frame: &[u8]) -> bool {
        self.dev.rx.push(frame)
    }

    /// Una trama para mandar a la red, si hay.
    pub fn egress(&mut self, out: &mut [u8; MTU]) -> Option<usize> {
        self.dev.tx.pop(out)
    }

    /// Procesa lo que llegó y lo que hay que mandar. Devuelve si cambió algo.
    pub fn poll(&mut self, now_ms: u64) -> bool {
        let t = Instant::from_millis(now_ms as i64);
        self.iface.poll(t, &mut self.dev, &mut self.sockets) != smoltcp::iface::PollResult::None
    }

    /// Cuánto se puede esperar antes de volver a llamar a [`Net::poll`] (en
    /// milisegundos), si hay algo pendiente.
    pub fn poll_delay(&mut self, now_ms: u64) -> Option<u64> {
        self.iface
            .poll_delay(Instant::from_millis(now_ms as i64), &self.sockets)
            .map(|d| d.total_millis())
    }

    fn socket(&mut self, c: Conn) -> &mut tcp::Socket<'a> {
        self.sockets.get_mut::<tcp::Socket>(self.handles[c.0])
    }

    fn free(&mut self) -> Option<Conn> {
        let i = self.in_use.iter().position(|u| !u)?;
        self.in_use[i] = true;
        Some(Conn(i))
    }

    /// Empieza una conexión a `addr:port`. `None` si no hay lugar.
    pub fn connect(&mut self, addr: [u8; 4], port: u16) -> Option<Conn> {
        let c = self.free()?;
        let local = self.next_port;
        self.next_port = if self.next_port == u16::MAX {
            EPHEMERAL
        } else {
            self.next_port + 1
        };
        let [a, b, x, d] = addr;
        let h = self.handles[c.0];
        let s = self.sockets.get_mut::<tcp::Socket>(h);
        if s.connect(
            self.iface.context(),
            (IpAddress::v4(a, b, x, d), port),
            local,
        )
        .is_err()
        {
            self.in_use[c.0] = false;
            return None;
        }
        Some(c)
    }

    /// Espera conexiones en `port` (una por llamada). `None` si no hay lugar.
    pub fn listen(&mut self, port: u16) -> Option<Conn> {
        let c = self.free()?;
        if self.socket(c).listen(port).is_err() {
            self.in_use[c.0] = false;
            return None;
        }
        Some(c)
    }

    /// Estado de la conexión.
    pub fn state(&mut self, c: Conn) -> ConnState {
        use tcp::State::*;
        let s = self.socket(c);
        match s.state() {
            Listen | SynSent | SynReceived => ConnState::Connecting,
            Established | FinWait1 | FinWait2 => ConnState::Open,
            Closed | TimeWait | Closing | CloseWait | LastAck => {
                if s.can_recv() {
                    ConnState::PeerClosed
                } else {
                    ConnState::Closed
                }
            }
        }
    }

    /// Manda lo que entre de `data`. Devuelve cuántos bytes tomó.
    pub fn send(&mut self, c: Conn, data: &[u8]) -> usize {
        self.socket(c).send_slice(data).unwrap_or(0)
    }

    /// Lugar libre para mandar.
    pub fn send_room(&mut self, c: Conn) -> usize {
        let s = self.socket(c);
        if s.may_send() {
            s.send_capacity() - s.send_queue()
        } else {
            0
        }
    }

    /// Lo que llegó, sin sacarlo: se lo da a `f`, que devuelve cuántos bytes
    /// usó (y solo esos se sacan). Así no se pierde nada si quien recibe no
    /// tiene lugar.
    pub fn recv_with(&mut self, c: Conn, f: impl FnOnce(&[u8]) -> usize) -> usize {
        self.socket(c)
            .recv(|buf| {
                let n = f(buf).min(buf.len());
                (n, n)
            })
            .unwrap_or(0)
    }

    /// Cierra la conexión (manda lo pendiente y después FIN).
    pub fn close(&mut self, c: Conn) {
        self.socket(c).close();
    }

    /// Suelta la conexión (la corta si sigue abierta) para volver a usarla.
    pub fn release(&mut self, c: Conn) {
        self.socket(c).abort();
        self.in_use[c.0] = false;
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    struct Side {
        storage: [SocketStorage<'static>; CONNS],
    }

    fn bufs() -> [(&'static mut [u8], &'static mut [u8]); CONNS] {
        core::array::from_fn(|_| {
            let rx: &'static mut [u8] = Vec::leak(std::vec![0u8; 2048]);
            let tx: &'static mut [u8] = Vec::leak(std::vec![0u8; 2048]);
            (rx, tx)
        })
    }

    fn net(mac: u8, ip: u8) -> Net<'static> {
        let side: &'static mut Side = Box::leak(Box::new(Side {
            storage: Default::default(),
        }));
        Net::new(
            [2, 0, 0, 0, 0, mac],
            Ipv4Config {
                addr: [10, 0, 0, ip],
                prefix: 24,
                gateway: [10, 0, 0, 254],
            },
            &mut side.storage,
            bufs(),
            0,
        )
    }

    use std::boxed::Box;

    /// Lleva tramas de una pila a la otra y avanza el reloj.
    fn pump(a: &mut Net, b: &mut Net, t: &mut u64) {
        let mut f = [0u8; MTU];
        a.poll(*t);
        b.poll(*t);
        while let Some(n) = a.egress(&mut f) {
            assert!(n <= MTU);
            b.ingress(&f[..n]);
        }
        while let Some(n) = b.egress(&mut f) {
            assert!(n <= MTU);
            a.ingress(&f[..n]);
        }
        *t += 10;
    }

    #[test]
    fn connect_echo_close() {
        let (mut a, mut b) = (net(1, 1), net(2, 2));
        let srv = b.listen(7).unwrap();
        let cli = a.connect([10, 0, 0, 2], 7).unwrap();
        let mut t = 0;
        for _ in 0..100 {
            pump(&mut a, &mut b, &mut t);
            if a.state(cli) == ConnState::Open {
                break;
            }
        }
        assert_eq!(a.state(cli), ConnState::Open);
        // Más que un segmento (el MSS es chico): llega entero y en orden.
        let msg: Vec<u8> = (0..1000u32).map(|i| i as u8).collect();
        let mut sent = 0;
        let mut got = Vec::new();
        for _ in 0..500 {
            sent += a.send(cli, &msg[sent..]);
            pump(&mut a, &mut b, &mut t);
            b.recv_with(srv, |d| {
                got.extend_from_slice(d);
                d.len()
            });
            if got.len() == msg.len() {
                break;
            }
        }
        assert_eq!(got, msg);
        // `recv_with` que no usa nada no saca nada.
        b.send(srv, b"chau");
        for _ in 0..20 {
            pump(&mut a, &mut b, &mut t);
        }
        assert_eq!(a.recv_with(cli, |_| 0), 0);
        let mut back = Vec::new();
        a.recv_with(cli, |d| {
            back.extend_from_slice(d);
            d.len()
        });
        assert_eq!(back, b"chau");
        b.close(srv);
        for _ in 0..50 {
            pump(&mut a, &mut b, &mut t);
        }
        assert_eq!(a.state(cli), ConnState::Closed);
        a.release(cli);
        assert!(a.connect([10, 0, 0, 2], 7).is_some());
    }

    #[test]
    fn refused() {
        let (mut a, mut b) = (net(1, 1), net(2, 2));
        let cli = a.connect([10, 0, 0, 2], 9).unwrap(); // nadie escucha
        let mut t = 0;
        for _ in 0..50 {
            pump(&mut a, &mut b, &mut t);
        }
        assert_eq!(a.state(cli), ConnState::Closed);
    }
}
