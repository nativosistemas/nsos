//! Cell `red`: TCP/IPv4 sobre el driver `virtnet` (pila de `nsos_tcpip`,
//! sobre smoltcp).
//!
//! Capacidades de arranque:
//! 1. Canal con `virtnet` (cliente del flujo `eth`: tramas Ethernet crudas).
//! 2. Canal con su cliente (servidor del contrato `tcp`): pedidos de
//!    conexión y de nombres (DNS), de a uno.
//! 3. `Memory` de solo lectura con la configuración (`nsos_abi::netcfg`):
//!    la dirección, el prefijo y la puerta de enlace fijos (`ip=` en la
//!    línea del kernel) y el servidor DNS fijo (`dns=`). Sin dirección fija
//!    la pide por DHCP; sin servidor fijo usa el que dé DHCP.
//!
//! `Info` contesta enseguida con la configuración en uso y de dónde salió
//! cada dato (`tcp_source`).
//!
//! Mientras no hay dirección (DHCP no contestó todavía), los pedidos
//! esperan; si sigue sin haber cuando vence su plazo, se rechazan con
//! `TimedOut`.
//!
//! Cada conexión establecida es un canal `tcp_data` nuevo cuyo extremo del
//! cliente va en `Connected`. `red` nunca espera a sus clientes: lo que un
//! cliente no saca de su cola queda en el búfer de la conexión y TCP frena
//! al otro lado (no se pierde nada); lo que manda el cliente entra en la
//! conexión cuando hay lugar. Cuando el cliente cierra su canal, la conexión
//! se cierra; cuando el otro lado termina y ya se entregó todo, `red` cierra
//! el canal. Termina cuando su cliente se fue y no quedan conexiones.
//!
//! Que solo quien tiene el canal `tcp` (o uno `tcp_data`) use la red lo da
//! el modelo de capacidades: `red` es la única cell con el canal de
//! `virtnet`.

#![no_std]
#![no_main]
#![deny(unsafe_code)]

use nsos_link::frag;
use nsos_rt::abi::cap::signals;
use nsos_rt::abi::msg::MAX_DATA;
use nsos_rt::abi::netcfg::{self, NetConfig};
use nsos_rt::abi::{Error, Rights};
use nsos_rt::contract::protocols::{eth, tcp, tcp_data, tcp_source};
use nsos_rt::contract::{Bytes, Chan, RecvError, TrySendError};
use nsos_rt::{bootstrap, clock_ns, mem_map, println, random_u64, wait, wait_item, Sys};
use nsos_tcpip::{
    Conn, ConnState, Ipv4Config, Lookup, Net, ResolveError, Setup, Storage, CONNS, MTU,
};

type Eth = Chan<Sys, eth::client::Open>;
type Data = Chan<Sys, tcp_data::server::Open>;

/// Cuánto se espera a que una conexión se establezca (contando la espera
/// por la dirección).
const CONNECT_TIMEOUT_MS: u64 = 10_000;
/// Cuánto se espera una respuesta de DNS (smoltcp deja de reintentar a los
/// 10 s; esto es por si acaso, y cuenta la espera por la dirección).
const RESOLVE_TIMEOUT_MS: u64 = 15_000;
/// Largo máximo de un nombre en el pedido (`tcp::Resolve`).
const NAME_LEN: usize = 200;
/// Espera máxima entre vueltas (la pila tiene sus propios plazos).
const TICK_NS: u64 = 10_000_000;
/// Búfer de cada sentido de cada conexión.
const SOCK_BUF: usize = 2048;

/// El canal de pedidos, según en qué estado está.
enum Ctrl {
    Ready(Chan<Sys, tcp::server::Ready>),
    Connecting(Chan<Sys, tcp::server::Connecting>, ConnectReq),
    Resolving(Chan<Sys, tcp::server::Resolving>, ResolveReq),
    Gone,
}

/// Un pedido de conexión en curso.
struct ConnectReq {
    addr: [u8; 4],
    port: u16,
    /// `None` mientras se espera la dirección.
    conn: Option<Conn>,
    /// Cuándo llegó el pedido.
    t0: u64,
}

/// Un pedido de nombre en curso.
struct ResolveReq {
    name: [u8; NAME_LEN],
    len: usize,
    /// Servidor pedido (`None`: el de la configuración).
    server: Option<[u8; 4]>,
    /// Si ya se preguntó (si no, se espera la dirección).
    started: bool,
    /// Cuándo llegó el pedido.
    t0: u64,
}

/// Una dirección IPv4, para mostrarla.
struct Ip([u8; 4]);

impl core::fmt::Display for Ip {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        let [a, b, c, d] = self.0;
        write!(f, "{}.{}.{}.{}", a, b, c, d)
    }
}

/// Una conexión establecida y su canal con el cliente.
struct Slot {
    conn: Conn,
    chan: Option<Data>,
    /// Lo que mandó el cliente y todavía no entró en la conexión.
    out: [u8; MAX_DATA],
    out_len: usize,
}

fn now_ms() -> u64 {
    clock_ns() / 1_000_000
}

nsos_rt::entry!(main);

fn main() -> i32 {
    let Ok(eth) = Eth::open(Sys, bootstrap(1)) else {
        println!("red: la capacidad 1 no es un canal eth");
        return 1;
    };
    let Ok(ctrl) = Chan::<Sys, tcp::server::Ready>::open(Sys, bootstrap(2)) else {
        println!("red: la capacidad 2 no es un canal tcp");
        return 1;
    };
    let Ok(cfg) = mem_map(bootstrap(3), 0x3000_0000, Rights::READ) else {
        println!("red: sin configuración");
        return 1;
    };
    let mut raw = [0u8; netcfg::SIZE];
    for (i, x) in raw.iter_mut().enumerate() {
        *x = cfg.read_u8(i);
    }
    let Some(config) = NetConfig::decode(&raw) else {
        println!("red: la configuración no es válida");
        return 1;
    };
    let setup = match config.fixed {
        Some(f) => Setup::Static(Ipv4Config {
            addr: f.addr,
            prefix: f.prefix,
            gateway: f.gateway.unwrap_or([0; 4]),
            dns: config.dns.unwrap_or([0; 4]),
        }),
        None => Setup::Dhcp,
    };
    // Lo primero que manda el driver es la MAC.
    let (eth, mac) = match eth.recv() {
        Ok(eth::client::recv::Open::Mac(c, m)) => (c, m.mac),
        _ => {
            println!("red: el driver no mandó la MAC");
            return 2;
        }
    };
    // La semilla de la pila (números de secuencia, identificadores de DHCP
    // y DNS): si otro en la red la adivina, puede meter respuestas falsas.
    let seed = match random_u64() {
        Some(s) => s,
        None => {
            println!("red: sin números al azar del kernel; uso el reloj (débil)");
            clock_ns()
        }
    };
    let mut storage = Storage::new();
    let mut bufs = [[0u8; SOCK_BUF]; 2 * CONNS];
    let (rx, tx) = bufs.split_at_mut(CONNS);
    let (mut rx, mut tx) = (rx.iter_mut(), tx.iter_mut());
    let buffers = core::array::from_fn(|_| match (rx.next(), tx.next()) {
        (Some(r), Some(t)) => (&mut r[..], &mut t[..]),
        _ => unreachable!(),
    });
    let mut net = Net::new(mac, setup, seed, &mut storage, buffers, now_ms());
    match net.ipv4() {
        Some(c) => println!(
            "red: lista en {}/{} (fija; MTU {} bytes)",
            Ip(c.addr),
            c.prefix,
            MTU
        ),
        None => println!("red: pido la dirección por DHCP (MTU {} bytes)", MTU),
    }
    if let Some(d) = config.dns {
        println!("red: servidor de nombres {} (fijo)", Ip(d));
    }
    match run(&mut net, &config, eth, ctrl) {
        Ok(()) => 0,
        Err(e) => {
            println!("red: {:?}", e);
            3
        }
    }
}

fn run(
    net: &mut Net,
    config: &NetConfig,
    eth: Eth,
    ctrl: Chan<Sys, tcp::server::Ready>,
) -> Result<(), Error> {
    let mut eth = Some(eth);
    let mut ctrl = Ctrl::Ready(ctrl);
    let mut slots: [Option<Slot>; CONNS] = Default::default();
    let mut frame = [0u8; MTU];
    // Las tramas viajan en pedazos (`nsos_link::frag`).
    let mut inbound = frag::Reassembly::<{ frag::FRAME_MAX }>::new();
    let mut tag = 0u16;
    let mut shown = net.ipv4();
    loop {
        // 1. Tramas de la red.
        loop {
            let c = eth.take().ok_or(Error::PeerClosed)?;
            match c.try_recv() {
                Ok(eth::client::recv::Open::Rx(c, f)) => {
                    if let Some(frame) = inbound.push(f.part, f.tag, f.frame.as_slice()) {
                        net.ingress(frame);
                    }
                    eth = Some(c);
                }
                Ok(eth::client::recv::Open::Mac(c, _)) => eth = Some(c),
                Err(RecvError::Violation { chan, .. }) => eth = Some(chan),
                Err(RecvError::WouldBlock(c)) => {
                    eth = Some(c);
                    break;
                }
                Err(RecvError::Failed(e)) => return Err(e),
            }
        }
        net.poll(now_ms());
        if net.ipv4() != shown {
            shown = net.ipv4();
            show(shown);
        }

        // 2. Pedidos de conexión y de nombres.
        ctrl = step(net, config, ctrl, &mut slots)?;

        // 3. Las conexiones.
        for slot in slots.iter_mut() {
            let Some(s) = slot else { continue };
            pump(net, s);
            let state = net.state(s.conn);
            let drained = net.recv_with(s.conn, |_| 0) == 0;
            if s.chan.is_none() || state == ConnState::Closed {
                // El cliente cerró (o la conexión terminó): se suelta todo.
                if state != ConnState::Closed && s.chan.is_none() {
                    net.close(s.conn);
                }
                if state == ConnState::Closed {
                    net.release(s.conn);
                    *slot = None;
                }
            } else if state == ConnState::PeerClosed && drained && s.out_len == 0 {
                // El otro lado terminó y el cliente ya tiene todo: se cierra
                // su canal (verá `PEER_CLOSED`).
                s.chan = None;
                net.close(s.conn);
            }
        }

        // 4. Lo que hay que mandar a la red.
        net.poll(now_ms());
        while let Some(n) = net.egress(&mut frame) {
            tag = tag.wrapping_add(1);
            for (part, piece) in frag::pieces(&frame[..n]) {
                let c = eth.take().ok_or(Error::PeerClosed)?;
                let f = Bytes::new(piece).ok_or(Error::InvalidArgs)?;
                eth = Some(c.send(eth::Tx {
                    part,
                    tag,
                    frame: f,
                })?);
            }
        }

        if matches!(ctrl, Ctrl::Gone) && slots.iter().all(|s| s.is_none()) {
            println!("red: sin clientes, termino");
            return Ok(());
        }

        // 5. Esperar a la red, a los clientes o al próximo plazo.
        let mut items = [wait_item(nsos_rt::abi::CapHandle::INVALID, 0); 2 + CONNS];
        let mut n = 0;
        if let Some(c) = &eth {
            items[n] = wait_item(c.handle(), signals::READABLE | signals::PEER_CLOSED);
            n += 1;
        }
        if let Ctrl::Ready(c) = &ctrl {
            items[n] = wait_item(c.handle(), signals::READABLE | signals::PEER_CLOSED);
            n += 1;
        }
        for s in slots.iter().flatten() {
            if let Some(c) = &s.chan {
                if s.out_len == 0 {
                    items[n] = wait_item(c.handle(), signals::READABLE | signals::PEER_CLOSED);
                    n += 1;
                }
            }
        }
        let delay = net
            .poll_delay(now_ms())
            .map_or(TICK_NS, |ms| (ms * 1_000_000).min(TICK_NS));
        let _ = wait(&mut items[..n], delay.max(1_000_000));
    }
}

/// Cuenta un cambio de configuración (de DHCP).
fn show(cfg: Option<Ipv4Config>) {
    match cfg {
        Some(c) => println!(
            "red: DHCP: {}/{}, puerta de enlace {}, DNS {}",
            Ip(c.addr),
            c.prefix,
            Ip(c.gateway),
            Ip(c.dns)
        ),
        None => println!("red: DHCP: sin dirección"),
    }
}

/// Atiende el canal de pedidos: toma uno nuevo o avanza el que está en
/// curso. Nunca espera.
fn step(
    net: &mut Net,
    config: &NetConfig,
    ctrl: Ctrl,
    slots: &mut [Option<Slot>; CONNS],
) -> Result<Ctrl, Error> {
    Ok(match ctrl {
        Ctrl::Ready(c) => match c.try_recv() {
            Ok(tcp::server::recv::Ready::Connect(c, m)) => {
                let req = ConnectReq {
                    addr: m.addr,
                    port: m.port,
                    conn: None,
                    t0: now_ms(),
                };
                connecting(net, c, req, slots)?
            }
            Ok(tcp::server::recv::Ready::Resolve(c, m)) => {
                let n = m.name.as_slice();
                let mut name = [0u8; NAME_LEN];
                name[..n.len()].copy_from_slice(n);
                let req = ResolveReq {
                    name,
                    len: n.len(),
                    // Sin servidor en el pedido: el fijo (`dns=`), si hay;
                    // si no, el de la configuración en uso.
                    server: Some(m.server).filter(|s| *s != [0; 4]).or(config.dns),
                    started: false,
                    t0: now_ms(),
                };
                resolving(net, c, req)?
            }
            Ok(tcp::server::recv::Ready::Info(c, _)) => Ctrl::Ready(c.send(info(net, config))?),
            Err(RecvError::Violation { chan, .. }) => Ctrl::Ready(chan),
            Err(RecvError::WouldBlock(c)) => Ctrl::Ready(c),
            Err(RecvError::Failed(_)) => Ctrl::Gone,
        },
        Ctrl::Connecting(c, req) => connecting(net, c, req, slots)?,
        Ctrl::Resolving(c, req) => resolving(net, c, req)?,
        Ctrl::Gone => Ctrl::Gone,
    })
}

/// La configuración en uso y de dónde salió cada dato (contesta `Info`).
fn info(net: &Net, config: &NetConfig) -> tcp::Config {
    let cur = net.ipv4();
    let from = if config.fixed.is_some() {
        tcp_source::FIXED
    } else {
        tcp_source::DHCP
    };
    let (dns, dns_source) = match (config.dns, cur.map(|c| c.dns)) {
        (Some(d), _) => (d, tcp_source::FIXED),
        (None, Some(d)) if d != [0; 4] => (d, from),
        _ => ([0; 4], tcp_source::NONE),
    };
    tcp::Config {
        addr: cur.map_or([0; 4], |c| c.addr),
        prefix: cur.map_or(0, |c| c.prefix),
        gateway: cur.map_or([0; 4], |c| c.gateway),
        dns,
        source: if cur.is_some() {
            from
        } else {
            tcp_source::NONE
        },
        dns_source,
    }
}

/// Un pedido de conexión: espera la dirección, conecta y contesta.
fn connecting(
    net: &mut Net,
    c: Chan<Sys, tcp::server::Connecting>,
    mut req: ConnectReq,
    slots: &mut [Option<Slot>; CONNS],
) -> Result<Ctrl, Error> {
    let refuse = |c: Chan<Sys, tcp::server::Connecting>, e: Error| {
        c.send(tcp::Refused { code: e as u32 }).map(Ctrl::Ready)
    };
    let late = now_ms().saturating_sub(req.t0) > CONNECT_TIMEOUT_MS;
    let Some(conn) = req.conn else {
        if net.ipv4().is_none() {
            return if late {
                refuse(c, Error::TimedOut)
            } else {
                Ok(Ctrl::Connecting(c, req))
            };
        }
        return match net.connect(req.addr, req.port) {
            Some(conn) => {
                req.conn = Some(conn);
                Ok(Ctrl::Connecting(c, req))
            }
            None => refuse(c, Error::NoMemory),
        };
    };
    match net.state(conn) {
        ConnState::Open | ConnState::PeerClosed => {
            let free = slots.iter().position(|s| s.is_none());
            match (free, tcp_data::pair(Sys)) {
                (Some(i), Ok((client, server))) => {
                    slots[i] = Some(Slot {
                        conn,
                        chan: Some(server),
                        out: [0; MAX_DATA],
                        out_len: 0,
                    });
                    Ok(Ctrl::Ready(c.send(tcp::Connected {
                        data: client.into_endpoint(),
                    })?))
                }
                _ => {
                    net.release(conn);
                    refuse(c, Error::NoMemory)
                }
            }
        }
        ConnState::Closed => {
            net.release(conn);
            refuse(c, Error::PeerClosed)
        }
        ConnState::Connecting if late => {
            net.release(conn);
            refuse(c, Error::TimedOut)
        }
        ConnState::Connecting => Ok(Ctrl::Connecting(c, req)),
    }
}

/// Un pedido de nombre: espera la dirección, pregunta y contesta.
fn resolving(
    net: &mut Net,
    c: Chan<Sys, tcp::server::Resolving>,
    mut req: ResolveReq,
) -> Result<Ctrl, Error> {
    let fail = |c: Chan<Sys, tcp::server::Resolving>, code: u32| {
        c.send(tcp::Unresolved { code }).map(Ctrl::Ready)
    };
    let late = now_ms().saturating_sub(req.t0) > RESOLVE_TIMEOUT_MS;
    if !req.started {
        if net.ipv4().is_none() && !late {
            return Ok(Ctrl::Resolving(c, req));
        }
        return match net.resolve(&req.name[..req.len], req.server) {
            Ok(()) => {
                req.started = true;
                Ok(Ctrl::Resolving(c, req))
            }
            Err(e) => fail(
                c,
                match e {
                    ResolveError::BadName => Error::InvalidArgs,
                    ResolveError::NoServer => Error::Unsupported,
                    ResolveError::NoAddress => Error::TimedOut,
                    ResolveError::Busy => Error::NoMemory,
                } as u32,
            ),
        };
    }
    match net.lookup() {
        Lookup::Found(addr) => Ok(Ctrl::Ready(c.send(tcp::Resolved { addr })?)),
        Lookup::NotFound | Lookup::Idle => fail(c, 0),
        Lookup::Pending if late => {
            net.cancel_resolve();
            fail(c, Error::TimedOut as u32)
        }
        Lookup::Pending => Ok(Ctrl::Resolving(c, req)),
    }
}

/// Lleva bytes entre la conexión y el canal del cliente, sin esperar.
fn pump(net: &mut Net, s: &mut Slot) {
    // Del cliente a la conexión: primero lo pendiente.
    loop {
        if s.out_len > 0 {
            let n = net.send(s.conn, &s.out[..s.out_len]);
            s.out.copy_within(n..s.out_len, 0);
            s.out_len -= n;
            if s.out_len > 0 {
                break;
            }
        }
        let Some(c) = s.chan.take() else { break };
        match c.try_recv() {
            Ok(tcp_data::server::recv::Open::Send(c, m)) => {
                let d = m.data.as_slice();
                s.out[..d.len()].copy_from_slice(d);
                s.out_len = d.len();
                s.chan = Some(c);
            }
            Err(RecvError::Violation { chan, .. }) => s.chan = Some(chan),
            Err(RecvError::WouldBlock(c)) => {
                s.chan = Some(c);
                break;
            }
            // El cliente cerró: `s.chan` queda en `None`.
            Err(RecvError::Failed(_)) => break,
        }
    }
    // De la conexión al cliente: solo lo que entra en su cola.
    loop {
        let chan = &mut s.chan;
        let n = net.recv_with(s.conn, |d| {
            let Some(c) = chan.take() else { return 0 };
            let n = d.len().min(MAX_DATA);
            let Some(data) = Bytes::new(&d[..n]) else {
                *chan = Some(c);
                return 0;
            };
            match c.try_send(tcp_data::Recv { data }) {
                Ok(c) => {
                    *chan = Some(c);
                    n
                }
                Err(TrySendError::Full(c)) => {
                    *chan = Some(c);
                    0
                }
                Err(TrySendError::Failed(_)) => 0,
            }
        });
        if n == 0 {
            break;
        }
    }
}
