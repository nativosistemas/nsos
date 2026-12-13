//! Pila TCP/IPv4 de la cell `red`, sobre [`smoltcp`].
//!
//! No toca hardware ni hace syscalls: las tramas Ethernet entran con
//! [`Net::ingress`] y salen con [`Net::egress`], y quien la usa (la cell
//! `red`) las lleva y trae del driver `virtnet` por el flujo `eth`. Así se
//! prueba en el host (dos pilas conectadas entre sí) y se fuzzea con tramas
//! cualesquiera (`fuzz/fuzz_targets/tcpip.rs`).
//!
//! Sin heap: los búferes de las conexiones los pone quien la crea. Las
//! tramas son Ethernet normales ([`MTU`]). La dirección sale de DHCP, salvo
//! que se fije ([`Setup`]); los nombres se resuelven por DNS ([`Net::resolve`]).

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod name;

use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet, SocketStorage};
use smoltcp::phy::{self, Device, DeviceCapabilities, Medium};
use smoltcp::socket::{dhcpv4, dns, tcp};
use smoltcp::time::Instant;
use smoltcp::wire::{
    DnsQueryType, EthernetAddress, HardwareAddress, IpAddress, IpCidr, Ipv4Address, Ipv4Cidr,
};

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
    /// Puerta de enlace, si hay.
    pub gateway: Option<[u8; 4]>,
}

/// Cómo arranca la pila.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setup {
    /// Dirección fija; `None`: por DHCP.
    pub fixed: Option<Ipv4Config>,
    /// Servidor de nombres fijo; `None`: el que dé DHCP.
    pub dns: Option<[u8; 4]>,
    /// Semilla del generador de la pila: números de secuencia de TCP,
    /// puertos e identificadores de DNS y de DHCP. Tiene que ser al azar
    /// (la syscall `random`): con una fija, alguien en la red adivina los
    /// identificadores de DNS y falsifica respuestas.
    pub seed: u64,
}

/// De dónde salió un dato de la configuración.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// No hay (todavía).
    None,
    /// De DHCP.
    Dhcp,
    /// Fijo ([`Setup`]).
    Fixed,
}

/// La configuración que tiene la pila ahora.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    /// Dirección y largo del prefijo, si hay.
    pub addr: Option<([u8; 4], u8)>,
    /// Puerta de enlace, si hay.
    pub gateway: Option<[u8; 4]>,
    /// Servidor de nombres, si hay.
    pub dns: Option<[u8; 4]>,
    /// De dónde salió la dirección.
    pub source: Source,
    /// De dónde salió el servidor de nombres.
    pub dns_source: Source,
}

/// Lugares para sockets: las conexiones, DHCP y DNS.
pub const SOCKETS: usize = CONNS + 2;

/// Memoria de la pila que pone quien la crea.
#[derive(Default)]
pub struct Storage<'a> {
    sockets: [SocketStorage<'a>; SOCKETS],
    queries: [Option<dns::DnsQuery>; 1],
}

/// Una pregunta al servidor de nombres en curso ([`Net::resolve`]).
pub struct Query(dns::QueryHandle);

/// Por qué no se resolvió un nombre.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolveError {
    /// No es un nombre válido ([`name::valid`]).
    Invalid,
    /// No hay servidor de nombres.
    NoServer,
    /// Ya hay una pregunta en curso.
    Busy,
    /// El servidor dijo que no existe, no tiene una dirección IPv4, o no
    /// contestó.
    NotFound,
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
    dhcp: Option<SocketHandle>,
    dns: SocketHandle,
    status: Status,
}

fn v4([a, b, c, d]: [u8; 4]) -> Ipv4Address {
    Ipv4Address::new(a, b, c, d)
}

impl<'a> Net<'a> {
    /// Crea la pila con la MAC del dispositivo, cómo arranca ([`Setup`]) y
    /// [`CONNS`] conexiones, cada una con sus búferes de recepción y envío.
    pub fn new(
        mac: [u8; 6],
        setup: Setup,
        storage: &'a mut Storage<'a>,
        buffers: [(&'a mut [u8], &'a mut [u8]); CONNS],
        now_ms: u64,
    ) -> Net<'a> {
        let mut dev = Dev {
            rx: Frames::new(),
            tx: Frames::new(),
        };
        let hw = HardwareAddress::Ethernet(EthernetAddress(mac));
        let mut config = Config::new(hw);
        config.random_seed = setup.seed;
        let iface = Interface::new(config, &mut dev, Instant::from_millis(now_ms as i64));
        let mut sockets = SocketSet::new(&mut storage.sockets[..]);
        let handles = buffers.map(|(rx, tx)| {
            let s = tcp::Socket::new(tcp::SocketBuffer::new(rx), tcp::SocketBuffer::new(tx));
            sockets.add(s)
        });
        let dns_servers: &[IpAddress] = match &setup.dns {
            Some(d) => &[IpAddress::Ipv4(v4(*d))],
            None => &[],
        };
        let dns = sockets.add(dns::Socket::new(dns_servers, &mut storage.queries[..]));
        let dhcp = setup
            .fixed
            .is_none()
            .then(|| sockets.add(dhcpv4::Socket::new()));
        let mut net = Net {
            dev,
            iface,
            sockets,
            handles,
            in_use: [false; CONNS],
            next_port: EPHEMERAL,
            dhcp,
            dns,
            status: Status {
                addr: None,
                gateway: None,
                dns: setup.dns,
                source: Source::None,
                dns_source: if setup.dns.is_some() {
                    Source::Fixed
                } else {
                    Source::None
                },
            },
        };
        if let Some(f) = setup.fixed {
            net.set_addr(Some((f.addr, f.prefix)), f.gateway, Source::Fixed);
        }
        net
    }

    /// Pone (o quita) la dirección y la puerta de enlace.
    fn set_addr(&mut self, addr: Option<([u8; 4], u8)>, gateway: Option<[u8; 4]>, src: Source) {
        self.iface.update_ip_addrs(|ips| {
            ips.clear();
            if let Some((a, p)) = addr {
                let _ = ips.push(IpCidr::Ipv4(Ipv4Cidr::new(v4(a), p)));
            }
        });
        let routes = self.iface.routes_mut();
        routes.remove_default_ipv4_route();
        if let Some(g) = gateway {
            let _ = routes.add_default_ipv4_route(v4(g));
        }
        self.status.addr = addr;
        self.status.gateway = gateway;
        self.status.source = if addr.is_some() { src } else { Source::None };
    }

    /// Pone (o quita) el servidor de nombres que dio DHCP, si no hay uno
    /// fijo.
    fn set_dhcp_dns(&mut self, dns: Option<[u8; 4]>) {
        if self.status.dns_source == Source::Fixed {
            return;
        }
        let servers: &[IpAddress] = match &dns {
            Some(d) => &[IpAddress::Ipv4(v4(*d))],
            None => &[],
        };
        self.sockets
            .get_mut::<dns::Socket>(self.dns)
            .update_servers(servers);
        self.status.dns = dns;
        self.status.dns_source = if dns.is_some() {
            Source::Dhcp
        } else {
            Source::None
        };
    }

    /// Lo que dijo el servidor DHCP, si dijo algo. `true` si cambió la
    /// configuración.
    fn dhcp_event(&mut self) -> bool {
        let Some(h) = self.dhcp else { return false };
        let got = match self.sockets.get_mut::<dhcpv4::Socket>(h).poll() {
            None => return false,
            Some(dhcpv4::Event::Deconfigured) => None,
            Some(dhcpv4::Event::Configured(c)) => Some((
                (c.address.address().octets(), c.address.prefix_len()),
                c.router.map(|r| r.octets()),
                c.dns_servers.first().map(|d| d.octets()),
            )),
        };
        match got {
            Some((addr, gateway, dns)) => {
                self.set_addr(Some(addr), gateway, Source::Dhcp);
                self.set_dhcp_dns(dns);
            }
            None => {
                self.set_addr(None, None, Source::None);
                self.set_dhcp_dns(None);
            }
        }
        true
    }

    /// La configuración de ahora.
    pub fn status(&self) -> Status {
        self.status
    }

    /// Empieza a resolver `name` (su dirección IPv4). La respuesta, con
    /// [`Net::query_result`].
    pub fn resolve(&mut self, name: &[u8]) -> Result<Query, ResolveError> {
        let name = name::valid(name).ok_or(ResolveError::Invalid)?;
        if self.status.dns.is_none() {
            return Err(ResolveError::NoServer);
        }
        let s = self.sockets.get_mut::<dns::Socket>(self.dns);
        match s.start_query(self.iface.context(), name, DnsQueryType::A) {
            Ok(h) => Ok(Query(h)),
            Err(dns::StartQueryError::NoFreeSlot) => Err(ResolveError::Busy),
            Err(_) => Err(ResolveError::Invalid),
        }
    }

    /// La respuesta a una pregunta. `Err(q)` si todavía no llegó (la
    /// pregunta sigue en curso).
    pub fn query_result(&mut self, q: Query) -> Result<Result<[u8; 4], ResolveError>, Query> {
        let s = self.sockets.get_mut::<dns::Socket>(self.dns);
        match s.get_query_result(q.0) {
            Err(dns::GetQueryResultError::Pending) => Err(q),
            Err(dns::GetQueryResultError::Failed) => Ok(Err(ResolveError::NotFound)),
            Ok(addrs) => Ok(addrs
                .iter()
                .find_map(|a| match a {
                    IpAddress::Ipv4(a) => Some(a.octets()),
                    #[allow(unreachable_patterns)]
                    _ => None,
                })
                .ok_or(ResolveError::NotFound)),
        }
    }

    /// Abandona una pregunta.
    pub fn cancel(&mut self, q: Query) {
        self.sockets
            .get_mut::<dns::Socket>(self.dns)
            .cancel_query(q.0);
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
        let changed = self.iface.poll(t, &mut self.dev, &mut self.sockets)
            != smoltcp::iface::PollResult::None;
        self.dhcp_event() || changed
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

    fn bufs() -> [(&'static mut [u8], &'static mut [u8]); CONNS] {
        core::array::from_fn(|_| {
            let rx: &'static mut [u8] = Vec::leak(std::vec![0u8; 2048]);
            let tx: &'static mut [u8] = Vec::leak(std::vec![0u8; 2048]);
            (rx, tx)
        })
    }

    fn stack(mac: u8, setup: Setup) -> Net<'static> {
        let storage: &'static mut Storage<'static> = Box::leak(Box::default());
        Net::new([2, 0, 0, 0, 0, mac], setup, storage, bufs(), 0)
    }

    fn net(mac: u8, ip: u8) -> Net<'static> {
        stack(
            mac,
            Setup {
                fixed: Some(Ipv4Config {
                    addr: [10, 0, 0, ip],
                    prefix: 24,
                    gateway: Some([10, 0, 0, 254]),
                }),
                dns: None,
                seed: mac as u64,
            },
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
