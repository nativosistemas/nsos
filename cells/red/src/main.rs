//! Cell `red`: TCP/IPv4 sobre el driver `virtnet` (pila de `nsos_tcpip`,
//! sobre smoltcp).
//!
//! Capacidades de arranque:
//! 1. Canal con `virtnet` (cliente del flujo `eth`: tramas Ethernet crudas).
//! 2. Canal con su cliente (servidor del contrato `tcp`): pedidos de
//!    conexión, de nombres y de la configuración, de a uno.
//! 3. `Memory` de solo lectura con la configuración (`nsos_abi::netcfg`):
//!    sin nada, la dirección y el servidor de nombres salen de DHCP; la
//!    línea de comandos del kernel puede fijarlos (`ip=`, `dns=`).
//!
//! Un pedido de conexión o de un nombre que llega antes de que DHCP dé una
//! dirección espera (hasta el plazo del pedido). La semilla de la pila
//! (identificadores de DNS y DHCP, números de secuencia de TCP) sale de la
//! syscall `random`.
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
    Conn, ConnState, Ipv4Config, Net, Query, ResolveError, Setup, Source, Status, Storage, CONNS,
    MTU,
};

type Eth = Chan<Sys, eth::client::Open>;
type Data = Chan<Sys, tcp_data::server::Open>;

/// Cuánto se espera a que una conexión se establezca (contando la espera
/// por una dirección).
const CONNECT_TIMEOUT_MS: u64 = 10_000;
/// Cuánto se espera la dirección de un nombre (`smoltcp` deja de
/// preguntar a los 10 s).
const RESOLVE_TIMEOUT_MS: u64 = 12_000;
/// Espera máxima entre vueltas (la pila tiene sus propios plazos).
const TICK_NS: u64 = 10_000_000;
/// Búfer de cada sentido de cada conexión.
const SOCK_BUF: usize = 2048;

/// El canal de pedidos, según en qué estado está.
// Hay uno solo y las cells no tienen heap: el nombre va adentro.
#[allow(clippy::large_enum_variant)]
enum Ctrl {
    Ready(Chan<Sys, tcp::server::Ready>),
    Connecting(Chan<Sys, tcp::server::Connecting>, Connect, u64),
    Resolving(Chan<Sys, tcp::server::Resolving>, Resolve, u64),
    Gone,
}

/// Un pedido de conexión.
enum Connect {
    /// Todavía sin dirección propia (esperando DHCP).
    Waiting([u8; 4], u16),
    Started(Conn),
}

/// Un pedido de un nombre.
// Hay uno solo y las cells no tienen heap: el nombre va adentro.
#[allow(clippy::large_enum_variant)]
enum Resolve {
    /// Todavía sin servidor de nombres (esperando DHCP).
    Waiting(Bytes<224>),
    Asked(Query),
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
    for (i, b) in raw.iter_mut().enumerate() {
        *b = cfg.read_u8(i);
    }
    let Some(cfg) = NetConfig::decode(&raw) else {
        println!("red: configuración inválida");
        return 1;
    };
    let seed = random_u64().unwrap_or_else(|| {
        println!("red: sin números al azar; los identificadores de DNS y TCP se pueden adivinar");
        clock_ns()
    });
    let setup = Setup {
        fixed: cfg.fixed.map(|f| Ipv4Config {
            addr: f.addr,
            prefix: f.prefix,
            gateway: f.gateway,
        }),
        dns: cfg.dns,
        seed,
    };
    // Lo primero que manda el driver es la MAC.
    let (eth, mac) = match eth.recv() {
        Ok(eth::client::recv::Open::Mac(c, m)) => (c, m.mac),
        _ => {
            println!("red: el driver no mandó la MAC");
            return 2;
        }
    };
    let mut storage = Storage::default();
    let mut bufs = [[0u8; SOCK_BUF]; 2 * CONNS];
    let (rx, tx) = bufs.split_at_mut(CONNS);
    let (mut rx, mut tx) = (rx.iter_mut(), tx.iter_mut());
    let buffers = core::array::from_fn(|_| match (rx.next(), tx.next()) {
        (Some(r), Some(t)) => (&mut r[..], &mut t[..]),
        _ => unreachable!(),
    });
    let mut net = Net::new(mac, setup, &mut storage, buffers, now_ms());
    match setup.fixed {
        Some(f) => {
            let [a, b2, c, d] = f.addr;
            println!(
                "red: lista en {}.{}.{}.{}/{} (fija; MTU {} bytes)",
                a, b2, c, d, f.prefix, MTU
            );
        }
        None => println!("red: pido la dirección por DHCP (MTU {} bytes)", MTU),
    }
    match run(&mut net, eth, ctrl) {
        Ok(()) => 0,
        Err(e) => {
            println!("red: {:?}", e);
            3
        }
    }
}

fn run(net: &mut Net, eth: Eth, ctrl: Chan<Sys, tcp::server::Ready>) -> Result<(), Error> {
    let mut eth = Some(eth);
    let mut ctrl = Ctrl::Ready(ctrl);
    let mut slots: [Option<Slot>; CONNS] = Default::default();
    let mut frame = [0u8; MTU];
    // Las tramas viajan en pedazos (`nsos_link::frag`).
    let mut inbound = frag::Reassembly::<{ frag::FRAME_MAX }>::new();
    let mut tag = 0u16;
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
        let before = net.status();
        net.poll(now_ms());
        report(before, net.status());

        // 2. Pedidos.
        ctrl = request(net, ctrl, &mut slots)?;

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
        // Esperando a DHCP o a una respuesta: volver pronto a mirar.
        let busy = matches!(ctrl, Ctrl::Connecting(..) | Ctrl::Resolving(..));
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
        let delay = if busy { delay.min(TICK_NS) } else { delay };
        let _ = wait(&mut items[..n], delay.max(1_000_000));
    }
}

/// Avisa por el registro cuando cambia la configuración (DHCP).
fn report(before: Status, now: Status) {
    if before == now {
        return;
    }
    match now.addr {
        Some(([a, b, c, d], p)) => {
            let [g0, g1, g2, g3] = now.gateway.unwrap_or_default();
            let [d0, d1, d2, d3] = now.dns.unwrap_or_default();
            println!(
                "red: {}.{}.{}.{}/{}, puerta de enlace {}.{}.{}.{}, nombres {}.{}.{}.{} ({})",
                a,
                b,
                c,
                d,
                p,
                g0,
                g1,
                g2,
                g3,
                d0,
                d1,
                d2,
                d3,
                if now.source == Source::Dhcp {
                    "dirección por DHCP"
                } else {
                    "dirección fija"
                }
            );
        }
        None => println!("red: sin dirección"),
    }
}

fn source(s: Source) -> u8 {
    match s {
        Source::None => tcp_source::NONE,
        Source::Dhcp => tcp_source::DHCP,
        Source::Fixed => tcp_source::FIXED,
    }
}

fn not_found(e: ResolveError) -> u32 {
    (match e {
        ResolveError::Invalid => Error::InvalidArgs,
        ResolveError::NoServer => Error::Unsupported,
        ResolveError::Busy => Error::NoMemory,
        ResolveError::NotFound => Error::PeerClosed,
    }) as u32
}

/// Atiende el canal de pedidos: un pedido por vez.
fn request(net: &mut Net, ctrl: Ctrl, slots: &mut [Option<Slot>; CONNS]) -> Result<Ctrl, Error> {
    let now = now_ms();
    Ok(match ctrl {
        Ctrl::Ready(c) => match c.try_recv() {
            Ok(tcp::server::recv::Ready::Connect(c, m)) => {
                Ctrl::Connecting(c, Connect::Waiting(m.addr, m.port), now)
            }
            Ok(tcp::server::recv::Ready::Resolve(c, m)) => {
                Ctrl::Resolving(c, Resolve::Waiting(m.name), now)
            }
            Ok(tcp::server::recv::Ready::Info(c, _)) => {
                let st = net.status();
                let (addr, prefix) = st.addr.unwrap_or_default();
                Ctrl::Ready(c.send(tcp::Config {
                    addr,
                    prefix,
                    gateway: st.gateway.unwrap_or_default(),
                    dns: st.dns.unwrap_or_default(),
                    source: source(st.source),
                    dns_source: source(st.dns_source),
                })?)
            }
            Err(RecvError::Violation { chan, .. }) => Ctrl::Ready(chan),
            Err(RecvError::WouldBlock(c)) => Ctrl::Ready(c),
            Err(RecvError::Failed(_)) => Ctrl::Gone,
        },
        Ctrl::Connecting(c, Connect::Waiting(addr, port), t0) => {
            let refuse = |c: Chan<Sys, tcp::server::Connecting>, e: Error| {
                c.send(tcp::Refused { code: e as u32 }).map(Ctrl::Ready)
            };
            if net.status().addr.is_none() {
                if now - t0 > CONNECT_TIMEOUT_MS {
                    refuse(c, Error::TimedOut)?
                } else {
                    Ctrl::Connecting(c, Connect::Waiting(addr, port), t0)
                }
            } else {
                match net.connect(addr, port) {
                    Some(conn) => Ctrl::Connecting(c, Connect::Started(conn), t0),
                    None => refuse(c, Error::NoMemory)?,
                }
            }
        }
        Ctrl::Connecting(c, Connect::Started(conn), t0) => match net.state(conn) {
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
                        Ctrl::Ready(c.send(tcp::Connected {
                            data: client.into_endpoint(),
                        })?)
                    }
                    _ => {
                        net.release(conn);
                        Ctrl::Ready(c.send(tcp::Refused {
                            code: Error::NoMemory as u32,
                        })?)
                    }
                }
            }
            ConnState::Closed => {
                net.release(conn);
                Ctrl::Ready(c.send(tcp::Refused {
                    code: Error::PeerClosed as u32,
                })?)
            }
            ConnState::Connecting if now - t0 > CONNECT_TIMEOUT_MS => {
                net.release(conn);
                Ctrl::Ready(c.send(tcp::Refused {
                    code: Error::TimedOut as u32,
                })?)
            }
            ConnState::Connecting => Ctrl::Connecting(c, Connect::Started(conn), t0),
        },
        Ctrl::Resolving(c, Resolve::Waiting(name), t0) => match net.resolve(name.as_slice()) {
            Ok(q) => Ctrl::Resolving(c, Resolve::Asked(q), t0),
            // Sin servidor todavía: si DHCP puede darlo, se espera.
            Err(ResolveError::NoServer)
                if net.status().dns_source == Source::None && now - t0 <= RESOLVE_TIMEOUT_MS =>
            {
                Ctrl::Resolving(c, Resolve::Waiting(name), t0)
            }
            Err(e) => Ctrl::Ready(c.send(tcp::NotFound { code: not_found(e) })?),
        },
        Ctrl::Resolving(c, Resolve::Asked(q), t0) => match net.query_result(q) {
            Ok(Ok(addr)) => Ctrl::Ready(c.send(tcp::Resolved { addr })?),
            Ok(Err(e)) => Ctrl::Ready(c.send(tcp::NotFound { code: not_found(e) })?),
            Err(q) if now - t0 > RESOLVE_TIMEOUT_MS => {
                net.cancel(q);
                Ctrl::Ready(c.send(tcp::NotFound {
                    code: Error::TimedOut as u32,
                })?)
            }
            Err(q) => Ctrl::Resolving(c, Resolve::Asked(q), t0),
        },
        Ctrl::Gone => Ctrl::Gone,
    })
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
