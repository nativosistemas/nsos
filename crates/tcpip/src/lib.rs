//! Pila TCP/IPv4 de la cell `red`, sobre [`smoltcp`].
//!
//! No toca hardware ni hace syscalls: las tramas Ethernet entran con
//! [`Net::ingress`] y salen con [`Net::egress`], y quien la usa (la cell
//! `red`) las lleva y trae del driver `virtnet` por el flujo `eth`. Así se
//! prueba en el host (dos pilas conectadas entre sí) y se fuzzea con tramas
//! cualesquiera (`fuzz/fuzz_targets/tcpip.rs`).
//!
//! Sin heap: los búferes de las conexiones los pone quien la crea
//! ([`Storage`] y los de cada conexión). Las tramas son Ethernet normales
//! ([`MTU`]). La dirección IPv4 es fija o se pide por DHCP ([`Setup`]), y
//! los nombres se resuelven por DNS, de a uno ([`Net::resolve`]).

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]

use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet, SocketStorage};
use smoltcp::phy::{self, Device, DeviceCapabilities, Medium};
use smoltcp::socket::{dhcpv4, dns, tcp};
use smoltcp::time::Instant;
use smoltcp::wire::{
    DnsQueryType, EthernetAddress, HardwareAddress, IpAddress, IpCidr, Ipv4Address,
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
/// Sockets de `smoltcp`: las conexiones, el de DNS y el de DHCP.
const SOCKETS: usize = CONNS + 2;
/// Largo máximo de un nombre de DNS (sin el punto final).
pub const NAME_MAX: usize = 253;

/// Lugar para los sockets de la pila y la consulta de DNS. Lo pone quien
/// crea la [`Net`] (sin heap).
pub struct Storage<'a> {
    sockets: [SocketStorage<'a>; SOCKETS],
    queries: [Option<dns::DnsQuery>; 1],
}

impl Storage<'_> {
    /// Lugar vacío.
    pub fn new() -> Self {
        Storage {
            sockets: Default::default(),
            queries: [None],
        }
    }
}

impl Default for Storage<'_> {
    fn default() -> Self {
        Self::new()
    }
}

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

/// Configuración IPv4. `0.0.0.0` en `gateway` o `dns` es que no hay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ipv4Config {
    /// Dirección de esta máquina.
    pub addr: [u8; 4],
    /// Largo del prefijo de la red (de 0 a 32; uno mayor se toma como 32).
    pub prefix: u8,
    /// Puerta de enlace.
    pub gateway: [u8; 4],
    /// Servidor DNS.
    pub dns: [u8; 4],
}

/// Cómo obtiene la pila su dirección.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setup {
    /// Fija.
    Static(Ipv4Config),
    /// Pedida por DHCP. Hasta que llega no hay dirección: [`Net::connect`]
    /// y [`Net::resolve`] no andan.
    Dhcp,
}

/// Por qué no empezó una consulta de DNS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolveError {
    /// El nombre no es válido ([`valid_name`]).
    BadName,
    /// No hay servidor DNS: ni en la configuración ni en el pedido.
    NoServer,
    /// Todavía no hay dirección (DHCP no contestó).
    NoAddress,
    /// Ya hay una consulta en curso.
    Busy,
}

/// Cómo va la consulta de DNS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lookup {
    /// No hay ninguna.
    Idle,
    /// Esperando al servidor.
    Pending,
    /// Terminó: la dirección.
    Found([u8; 4]),
    /// Terminó: el servidor no conoce el nombre, no tiene una dirección
    /// IPv4 para él o no contestó.
    NotFound,
}

/// ¿Es `name` un nombre que se puede preguntar por DNS? Letras y dígitos
/// ASCII, `-` (no al principio ni al final de una etiqueta) y `.` entre
/// etiquetas de 1 a 63 bytes; hasta [`NAME_MAX`] bytes, con un punto final
/// opcional. No es una dirección en números (`10.0.2.2`): esas no se
/// preguntan.
pub fn valid_name(name: &[u8]) -> bool {
    let name = name.strip_suffix(b".").unwrap_or(name);
    if name.is_empty() || name.len() > NAME_MAX {
        return false;
    }
    let mut all_digits = true;
    for label in name.split(|&c| c == b'.') {
        if label.is_empty()
            || label.len() > 63
            || label[0] == b'-'
            || label[label.len() - 1] == b'-'
            || !label
                .iter()
                .all(|&c| c.is_ascii_alphanumeric() || c == b'-')
        {
            return false;
        }
        all_digits &= label.iter().all(u8::is_ascii_digit);
    }
    !all_digits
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
    /// El cliente DHCP, si la dirección no es fija.
    dhcp: Option<SocketHandle>,
    /// El cliente DNS.
    dns: SocketHandle,
    /// La consulta de DNS en curso.
    query: Option<dns::QueryHandle>,
    /// La configuración que se está usando.
    config: Option<Ipv4Config>,
}

impl<'a> Net<'a> {
    /// Crea la pila con la MAC del dispositivo, cómo obtiene la dirección,
    /// una semilla al azar (números de secuencia de TCP, identificadores de
    /// DHCP y de DNS y puertos de las consultas: con una semilla fija, otro
    /// en la red los adivina) y [`CONNS`] conexiones, cada una con sus
    /// búferes de recepción y envío.
    pub fn new(
        mac: [u8; 6],
        setup: Setup,
        seed: u64,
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
        config.random_seed = seed;
        let iface = Interface::new(config, &mut dev, Instant::from_millis(now_ms as i64));
        let Storage {
            sockets: st,
            queries,
        } = storage;
        let mut sockets = SocketSet::new(&mut st[..]);
        let handles = buffers.map(|(rx, tx)| {
            let s = tcp::Socket::new(tcp::SocketBuffer::new(rx), tcp::SocketBuffer::new(tx));
            sockets.add(s)
        });
        let dns = sockets.add(dns::Socket::new(&[], &mut queries[..]));
        let dhcp = match setup {
            Setup::Dhcp => Some(sockets.add(dhcpv4::Socket::new())),
            Setup::Static(_) => None,
        };
        let mut net = Net {
            dev,
            iface,
            sockets,
            handles,
            in_use: [false; CONNS],
            next_port: EPHEMERAL,
            dhcp,
            dns,
            query: None,
            config: None,
        };
        if let Setup::Static(cfg) = setup {
            net.apply(Some(cfg));
        }
        net
    }

    /// La configuración que se está usando; `None` mientras se espera a
    /// DHCP (o si se perdió).
    pub fn ipv4(&self) -> Option<Ipv4Config> {
        self.config
    }

    /// Pone (o saca) la dirección, la ruta por defecto y el servidor DNS.
    fn apply(&mut self, cfg: Option<Ipv4Config>) {
        let cfg = cfg.map(|c| Ipv4Config {
            prefix: c.prefix.min(32),
            ..c
        });
        self.iface.update_ip_addrs(|ips| {
            ips.clear();
            if let Some(c) = cfg {
                let [a, b, x, d] = c.addr;
                let _ = ips.push(IpCidr::new(IpAddress::v4(a, b, x, d), c.prefix));
            }
        });
        let routes = self.iface.routes_mut();
        routes.remove_default_ipv4_route();
        if let Some(c) = cfg.filter(|c| c.gateway != [0; 4]) {
            let [a, b, x, d] = c.gateway;
            let _ = routes.add_default_ipv4_route(Ipv4Address::new(a, b, x, d));
        }
        self.config = cfg;
    }

    /// Una trama que llegó de la red. `false` si no entra (se descarta).
    pub fn ingress(&mut self, frame: &[u8]) -> bool {
        self.dev.rx.push(frame)
    }

    /// Una trama para mandar a la red, si hay.
    pub fn egress(&mut self, out: &mut [u8; MTU]) -> Option<usize> {
        self.dev.tx.pop(out)
    }

    /// Procesa lo que llegó y lo que hay que mandar (y lo que diga DHCP).
    /// Devuelve si cambió algo.
    pub fn poll(&mut self, now_ms: u64) -> bool {
        let t = Instant::from_millis(now_ms as i64);
        let changed = self.iface.poll(t, &mut self.dev, &mut self.sockets)
            != smoltcp::iface::PollResult::None;
        let Some(h) = self.dhcp else {
            return changed;
        };
        let event = match self.sockets.get_mut::<dhcpv4::Socket>(h).poll() {
            None => return changed,
            Some(dhcpv4::Event::Deconfigured) => None,
            Some(dhcpv4::Event::Configured(c)) => Some(Ipv4Config {
                addr: c.address.address().octets(),
                prefix: c.address.prefix_len(),
                gateway: c.router.map_or([0; 4], |r| r.octets()),
                dns: c.dns_servers.first().map_or([0; 4], |d| d.octets()),
            }),
        };
        self.apply(event);
        true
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

    /// Empieza a resolver `name` (ver [`valid_name`]) por DNS, preguntando a
    /// `server` o, si es `None`, al servidor de la configuración. Una
    /// consulta por vez: el resultado, con [`Net::lookup`].
    pub fn resolve(&mut self, name: &[u8], server: Option<[u8; 4]>) -> Result<(), ResolveError> {
        if self.query.is_some() {
            return Err(ResolveError::Busy);
        }
        let name = core::str::from_utf8(name)
            .ok()
            .filter(|n| valid_name(n.as_bytes()))
            .ok_or(ResolveError::BadName)?;
        let cfg = self.config.ok_or(ResolveError::NoAddress)?;
        let [a, b, x, d] = server
            .or(Some(cfg.dns))
            .filter(|s| *s != [0; 4])
            .ok_or(ResolveError::NoServer)?;
        let s = self.sockets.get_mut::<dns::Socket>(self.dns);
        s.update_servers(&[IpAddress::v4(a, b, x, d)]);
        let q = s
            .start_query(self.iface.context(), name, DnsQueryType::A)
            .map_err(|_| ResolveError::BadName)?;
        self.query = Some(q);
        Ok(())
    }

    /// Cómo va la consulta de DNS. Cuando terminó, la devuelve una vez y
    /// queda lugar para otra.
    pub fn lookup(&mut self) -> Lookup {
        let Some(q) = self.query else {
            return Lookup::Idle;
        };
        let s = self.sockets.get_mut::<dns::Socket>(self.dns);
        let result = match s.get_query_result(q) {
            Err(dns::GetQueryResultError::Pending) => return Lookup::Pending,
            Err(dns::GetQueryResultError::Failed) => Lookup::NotFound,
            Ok(addrs) => addrs
                .iter()
                .find_map(|ip| match ip {
                    IpAddress::Ipv4(a) => Some(Lookup::Found(a.octets())),
                    #[allow(unreachable_patterns)]
                    _ => None,
                })
                .unwrap_or(Lookup::NotFound),
        };
        self.query = None;
        result
    }

    /// Abandona la consulta de DNS en curso, si hay.
    pub fn cancel_resolve(&mut self) {
        if let Some(q) = self.query.take() {
            self.sockets
                .get_mut::<dns::Socket>(self.dns)
                .cancel_query(q);
        }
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
    use smoltcp::wire::{DhcpMessageType, DhcpPacket, DhcpRepr, Ipv4Packet};
    use std::boxed::Box;
    use std::vec::Vec;

    fn bufs() -> [(&'static mut [u8], &'static mut [u8]); CONNS] {
        core::array::from_fn(|_| {
            let rx: &'static mut [u8] = Vec::leak(std::vec![0u8; 2048]);
            let tx: &'static mut [u8] = Vec::leak(std::vec![0u8; 2048]);
            (rx, tx)
        })
    }

    fn new_net(mac: u8, setup: Setup) -> Net<'static> {
        let storage: &'static mut Storage<'static> = Box::leak(Box::new(Storage::new()));
        Net::new([2, 0, 0, 0, 0, mac], setup, mac as u64, storage, bufs(), 0)
    }

    fn net(mac: u8, ip: u8) -> Net<'static> {
        new_net(
            mac,
            Setup::Static(Ipv4Config {
                addr: [10, 0, 0, ip],
                prefix: 24,
                gateway: [10, 0, 0, 254],
                dns: [10, 0, 0, 254],
            }),
        )
    }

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

    #[test]
    fn names() {
        for ok in [
            &b"nsos.ar"[..],
            b"a",
            b"x-1.example.com.",
            b"1.example",
            b"localhost",
        ] {
            assert!(valid_name(ok), "{:?}", core::str::from_utf8(ok));
        }
        let long_label = [b'a'; 64];
        let long_name = [b'a'; NAME_MAX + 1];
        for bad in [
            &b""[..],
            b".",
            b"a..b",
            b".a",
            b"-a.com",
            b"a-.com",
            b"a b",
            b"a_b",
            b"10.0.2.2",
            b"\xc3\xb1.com",
            &long_label,
            &long_name,
        ] {
            assert!(!valid_name(bad), "{bad:?}");
        }
    }

    /// Un router de mentira: contesta ARP, ofrece una dirección por DHCP y
    /// resuelve `nsos.ar` por DNS. Lo que no conoce lo contesta con
    /// NXDOMAIN, y a `mudo.ar` no lo contesta.
    struct Router {
        /// Lo que contesta, sin entregar todavía.
        out: Vec<Vec<u8>>,
        /// Consultas de DNS que llegaron.
        queries: usize,
        /// Si contesta DHCP.
        dhcp: bool,
    }

    const R_MAC: [u8; 6] = [2, 0, 0, 0, 0, 0xfe];
    const R_IP: [u8; 4] = [192, 168, 7, 1];
    const OFFER: [u8; 4] = [192, 168, 7, 42];
    const NSOS_AR: [u8; 4] = [203, 0, 113, 7];

    /// Ethernet + IPv4 + UDP (sin checksum de UDP, que en IPv4 es opcional).
    fn udp(dst_mac: [u8; 6], dst: [u8; 4], sport: u16, dport: u16, data: &[u8]) -> Vec<u8> {
        let mut f = Vec::new();
        f.extend_from_slice(&dst_mac);
        f.extend_from_slice(&R_MAC);
        f.extend_from_slice(&[0x08, 0x00]);
        let total = (20 + 8 + data.len()) as u16;
        f.extend_from_slice(&[0x45, 0]);
        f.extend_from_slice(&total.to_be_bytes());
        f.extend_from_slice(&[0, 0, 0, 0, 64, 17, 0, 0]);
        f.extend_from_slice(&R_IP);
        f.extend_from_slice(&dst);
        Ipv4Packet::new_unchecked(&mut f[14..34]).fill_checksum();
        f.extend_from_slice(&sport.to_be_bytes());
        f.extend_from_slice(&dport.to_be_bytes());
        f.extend_from_slice(&((8 + data.len()) as u16).to_be_bytes());
        f.extend_from_slice(&[0, 0]);
        f.extend_from_slice(data);
        f
    }

    impl Router {
        fn new() -> Router {
            Router {
                out: Vec::new(),
                queries: 0,
                dhcp: true,
            }
        }

        fn frame(&mut self, f: &[u8]) {
            let src_mac: [u8; 6] = f[6..12].try_into().unwrap();
            match (f[12], f[13]) {
                // ARP: ¿quién tiene 192.168.7.x? Contesta por todas (menos
                // la ofrecida), así le llegan también las consultas a otro
                // servidor.
                (0x08, 0x06) if f[21] == 1 && f[38..41] == R_IP[..3] && f[38..42] != OFFER => {
                    let mut r = Vec::new();
                    r.extend_from_slice(&src_mac);
                    r.extend_from_slice(&R_MAC);
                    r.extend_from_slice(&[0x08, 0x06, 0, 1, 0x08, 0, 6, 4, 0, 2]);
                    r.extend_from_slice(&R_MAC);
                    r.extend_from_slice(&f[38..42]);
                    r.extend_from_slice(&f[22..32]);
                    self.out.push(r);
                }
                (0x08, 0x00) if f[23] == 17 => {
                    let ihl = (f[14] & 0xf) as usize * 4;
                    let u = &f[14 + ihl..];
                    let sport = u16::from_be_bytes([u[0], u[1]]);
                    let dport = u16::from_be_bytes([u[2], u[3]]);
                    let data = &u[8..];
                    match dport {
                        67 if self.dhcp => self.dhcp_reply(data),
                        53 => {
                            self.queries += 1;
                            if let Some(r) = dns_reply(data) {
                                self.out.push(udp(src_mac, OFFER, 53, sport, &r));
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }

        fn dhcp_reply(&mut self, data: &[u8]) {
            let p = DhcpPacket::new_checked(data).unwrap();
            let req = DhcpRepr::parse(&p).unwrap();
            let message_type = match req.message_type {
                DhcpMessageType::Discover => DhcpMessageType::Offer,
                DhcpMessageType::Request => DhcpMessageType::Ack,
                _ => return,
            };
            let rep = DhcpRepr {
                message_type,
                transaction_id: req.transaction_id,
                secs: 0,
                client_hardware_address: req.client_hardware_address,
                client_ip: Ipv4Address::UNSPECIFIED,
                your_ip: Ipv4Address::from(OFFER),
                server_ip: Ipv4Address::from(R_IP),
                router: Some(Ipv4Address::from(R_IP)),
                subnet_mask: Some(Ipv4Address::new(255, 255, 255, 0)),
                relay_agent_ip: Ipv4Address::UNSPECIFIED,
                broadcast: false,
                requested_ip: None,
                client_identifier: None,
                server_identifier: Some(Ipv4Address::from(R_IP)),
                parameter_request_list: None,
                dns_servers: Some([Ipv4Address::from(R_IP)].into_iter().collect()),
                max_size: None,
                lease_duration: Some(3600),
                renew_duration: None,
                rebind_duration: None,
                additional_options: &[],
            };
            let mut buf = std::vec![0u8; rep.buffer_len()];
            rep.emit(&mut DhcpPacket::new_unchecked(&mut buf[..]))
                .unwrap();
            self.out.push(udp([0xff; 6], [255; 4], 67, 68, &buf));
        }
    }

    /// La respuesta a una consulta de DNS (la pregunta, copiada, y una
    /// respuesta A), NXDOMAIN, o nada.
    fn dns_reply(q: &[u8]) -> Option<Vec<u8>> {
        // El nombre de la pregunta, en etiquetas.
        let mut name = Vec::new();
        let mut i = 12;
        while q[i] != 0 {
            let n = q[i] as usize;
            if !name.is_empty() {
                name.push(b'.');
            }
            name.extend_from_slice(&q[i + 1..i + 1 + n]);
            i += 1 + n;
        }
        let question_end = i + 5;
        let mut r = q[..question_end].to_vec();
        match &name[..] {
            b"mudo.ar" => return None,
            b"nsos.ar" | b"NSOS.ar" => {
                r[2] = 0x81;
                r[3] = 0x80;
                r[6..8].copy_from_slice(&1u16.to_be_bytes());
                r.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
                r.extend_from_slice(&NSOS_AR);
            }
            _ => {
                r[2] = 0x81;
                r[3] = 0x83; // NXDOMAIN
            }
        }
        Some(r)
    }

    /// Lleva tramas entre la pila y el router.
    fn pump_router(a: &mut Net, r: &mut Router, t: &mut u64) {
        let mut f = [0u8; MTU];
        a.poll(*t);
        while let Some(n) = a.egress(&mut f) {
            r.frame(&f[..n]);
        }
        for frame in r.out.drain(..) {
            a.ingress(&frame);
        }
        *t += 100;
    }

    fn dhcp_net(r: &mut Router, t: &mut u64) -> Net<'static> {
        let mut a = new_net(1, Setup::Dhcp);
        assert_eq!(a.ipv4(), None);
        for _ in 0..100 {
            pump_router(&mut a, r, t);
            if a.ipv4().is_some() {
                break;
            }
        }
        a
    }

    #[test]
    fn dhcp_configures() {
        let (mut r, mut t) = (Router::new(), 0);
        let mut a = dhcp_net(&mut r, &mut t);
        assert_eq!(
            a.ipv4(),
            Some(Ipv4Config {
                addr: OFFER,
                prefix: 24,
                gateway: R_IP,
                dns: R_IP,
            })
        );
        // Con la dirección, se puede conectar (la puerta de enlace es la
        // ruta por defecto).
        assert!(a.connect([198, 51, 100, 1], 80).is_some());
    }

    #[test]
    fn without_dhcp_there_is_no_address() {
        let (mut r, mut t) = (Router::new(), 0);
        r.dhcp = false;
        let mut a = dhcp_net(&mut r, &mut t);
        assert_eq!(a.ipv4(), None);
        assert_eq!(a.connect([192, 168, 7, 1], 80), None);
        assert_eq!(a.resolve(b"nsos.ar", None), Err(ResolveError::NoAddress));
    }

    fn resolve(a: &mut Net, r: &mut Router, t: &mut u64, name: &[u8]) -> Lookup {
        a.resolve(name, None).unwrap();
        assert_eq!(a.resolve(name, None), Err(ResolveError::Busy));
        // Hasta 15 s: smoltcp deja de reintentar a los 10.
        for _ in 0..150 {
            pump_router(a, r, t);
            match a.lookup() {
                Lookup::Pending => {}
                l => return l,
            }
        }
        panic!("la consulta no terminó");
    }

    #[test]
    fn dns_resolves() {
        let (mut r, mut t) = (Router::new(), 0);
        let mut a = dhcp_net(&mut r, &mut t);
        assert_eq!(a.lookup(), Lookup::Idle);
        assert_eq!(
            resolve(&mut a, &mut r, &mut t, b"nsos.ar"),
            Lookup::Found(NSOS_AR)
        );
        assert_eq!(a.lookup(), Lookup::Idle);
        // Con punto final, igual.
        assert_eq!(
            resolve(&mut a, &mut r, &mut t, b"nsos.ar."),
            Lookup::Found(NSOS_AR)
        );
        assert_eq!(
            resolve(&mut a, &mut r, &mut t, b"no-existe.ar"),
            Lookup::NotFound
        );
        // El servidor no contesta: se termina igual.
        assert_eq!(
            resolve(&mut a, &mut r, &mut t, b"mudo.ar"),
            Lookup::NotFound
        );
        assert!(r.queries >= 4);
    }

    #[test]
    fn dns_errors() {
        let (mut r, mut t) = (Router::new(), 0);
        let mut a = dhcp_net(&mut r, &mut t);
        assert_eq!(a.resolve(b"a b", None), Err(ResolveError::BadName));
        assert_eq!(a.resolve(b"10.0.2.2", None), Err(ResolveError::BadName));
        // Abandonar una consulta deja lugar para otra.
        a.resolve(b"nsos.ar", None).unwrap();
        a.cancel_resolve();
        assert_eq!(a.lookup(), Lookup::Idle);
        a.cancel_resolve();
        // Sin servidor en la configuración, hace falta uno en el pedido.
        let mut b = new_net(
            2,
            Setup::Static(Ipv4Config {
                addr: OFFER,
                prefix: 24,
                gateway: [0; 4],
                dns: [0; 4],
            }),
        );
        assert_eq!(b.resolve(b"nsos.ar", None), Err(ResolveError::NoServer));
        assert_eq!(
            b.resolve(b"nsos.ar", Some([0; 4])),
            Err(ResolveError::NoServer)
        );
        b.resolve(b"nsos.ar", Some(R_IP)).unwrap();
        let mut found = Lookup::Pending;
        for _ in 0..50 {
            pump_router(&mut b, &mut r, &mut t);
            found = b.lookup();
            if found != Lookup::Pending {
                break;
            }
        }
        assert_eq!(found, Lookup::Found(NSOS_AR));
    }

    /// Una respuesta de otro lado (no del servidor al que se preguntó) no
    /// se toma: el router contesta desde R_IP una consulta hecha a otro.
    #[test]
    fn dns_ignores_other_sources() {
        let (mut r, mut t) = (Router::new(), 0);
        let mut a = dhcp_net(&mut r, &mut t);
        a.resolve(b"nsos.ar", Some([192, 168, 7, 99])).unwrap();
        for _ in 0..150 {
            pump_router(&mut a, &mut r, &mut t);
            match a.lookup() {
                Lookup::Pending => {}
                l => {
                    assert_eq!(l, Lookup::NotFound);
                    assert!(r.queries > 0);
                    return;
                }
            }
        }
        panic!("la consulta no terminó");
    }

    #[test]
    fn static_prefix_is_clamped() {
        let a = new_net(
            3,
            Setup::Static(Ipv4Config {
                addr: [10, 0, 0, 3],
                prefix: 200,
                gateway: [10, 0, 0, 254],
                dns: [0; 4],
            }),
        );
        assert_eq!(a.ipv4().unwrap().prefix, 32);
    }
}
