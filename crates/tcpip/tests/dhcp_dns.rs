//! La pila contra un servidor DHCP y DNS de prueba, armado con los tipos de
//! `smoltcp::wire`: pide la dirección por DHCP, usa el servidor de nombres
//! que le dan (salvo uno fijo), resuelve nombres, y un nombre que no existe
//! o no es válido no da dirección. La semilla cambia los identificadores
//! de las preguntas.

use nsos_tcpip::{name, Ipv4Config, Net, ResolveError, Setup, Source, Storage, CONNS, MTU};
use smoltcp::phy::ChecksumCapabilities;
use smoltcp::wire::{
    ArpOperation, ArpPacket, ArpRepr, DhcpMessageType, DhcpPacket, DhcpRepr, EthernetAddress,
    EthernetFrame, EthernetProtocol, EthernetRepr, IpProtocol, Ipv4Address, Ipv4Packet, Ipv4Repr,
    UdpPacket, UdpRepr,
};

const SERVER_MAC: [u8; 6] = [2, 0, 0, 0, 0, 0xfe];
const ROUTER: [u8; 4] = [10, 0, 5, 2];
const DNS: [u8; 4] = [10, 0, 5, 3];
const OFFER: [u8; 4] = [10, 0, 5, 20];

fn v4(a: [u8; 4]) -> Ipv4Address {
    Ipv4Address::from(a)
}

fn stack(setup: Setup) -> Net<'static> {
    let storage: &'static mut Storage<'static> = Box::leak(Box::default());
    let bufs = core::array::from_fn::<_, CONNS, _>(|_| {
        let rx: &'static mut [u8] = Vec::leak(vec![0u8; 1024]);
        let tx: &'static mut [u8] = Vec::leak(vec![0u8; 1024]);
        (rx, tx)
    });
    Net::new([2, 0, 0, 0, 0, 1], setup, storage, bufs, 0)
}

fn dhcp_setup(seed: u64) -> Setup {
    Setup {
        fixed: None,
        dns: None,
        seed,
    }
}

/// El servidor: DHCP (ofrece `OFFER`), ARP para el router y el servidor de
/// nombres, y DNS (`servidor.prueba` → `ROUTER`; lo demás no existe).
#[derive(Default)]
struct Server {
    dhcp_seen: usize,
    /// Los nombres preguntados y sus identificadores.
    questions: Vec<(String, u16)>,
    /// A qué servidor de nombres llegaron las preguntas.
    dns_to: Vec<[u8; 4]>,
}

fn udp_frame(
    dst_mac: [u8; 6],
    src: ([u8; 4], u16),
    dst: ([u8; 4], u16),
    payload: &[u8],
) -> Vec<u8> {
    let udp = UdpRepr {
        src_port: src.1,
        dst_port: dst.1,
    };
    let ip = Ipv4Repr {
        src_addr: v4(src.0),
        dst_addr: v4(dst.0),
        next_header: IpProtocol::Udp,
        payload_len: udp.header_len() + payload.len(),
        hop_limit: 64,
    };
    let eth = EthernetRepr {
        src_addr: EthernetAddress(SERVER_MAC),
        dst_addr: EthernetAddress(dst_mac),
        ethertype: EthernetProtocol::Ipv4,
    };
    let mut buf = vec![0u8; eth.buffer_len() + ip.buffer_len() + ip.payload_len];
    let mut f = EthernetFrame::new_unchecked(&mut buf[..]);
    eth.emit(&mut f);
    let mut p = Ipv4Packet::new_unchecked(f.payload_mut());
    ip.emit(&mut p, &ChecksumCapabilities::default());
    let mut u = UdpPacket::new_unchecked(p.payload_mut());
    udp.emit(
        &mut u,
        &ip.src_addr.into(),
        &ip.dst_addr.into(),
        payload.len(),
        |b| b.copy_from_slice(payload),
        &ChecksumCapabilities::default(),
    );
    buf
}

impl Server {
    fn handle(&mut self, frame: &[u8]) -> Option<Vec<u8>> {
        let eth = EthernetFrame::new_checked(frame).ok()?;
        let client_mac = eth.src_addr().0;
        if eth.ethertype() == EthernetProtocol::Arp {
            let arp = ArpRepr::parse(&ArpPacket::new_checked(eth.payload()).ok()?).ok()?;
            let ArpRepr::EthernetIpv4 {
                operation: ArpOperation::Request,
                source_hardware_addr,
                source_protocol_addr,
                target_protocol_addr,
                ..
            } = arp
            else {
                return None;
            };
            let t = target_protocol_addr.octets();
            if t != ROUTER && t != DNS {
                return None;
            }
            let reply = ArpRepr::EthernetIpv4 {
                operation: ArpOperation::Reply,
                source_hardware_addr: EthernetAddress(SERVER_MAC),
                source_protocol_addr: target_protocol_addr,
                target_hardware_addr: source_hardware_addr,
                target_protocol_addr: source_protocol_addr,
            };
            let e = EthernetRepr {
                src_addr: EthernetAddress(SERVER_MAC),
                dst_addr: source_hardware_addr,
                ethertype: EthernetProtocol::Arp,
            };
            let mut buf = vec![0u8; e.buffer_len() + reply.buffer_len()];
            let mut f = EthernetFrame::new_unchecked(&mut buf[..]);
            e.emit(&mut f);
            reply.emit(&mut ArpPacket::new_unchecked(f.payload_mut()));
            return Some(buf);
        }
        if eth.ethertype() != EthernetProtocol::Ipv4 {
            return None;
        }
        let ip = Ipv4Packet::new_checked(eth.payload()).ok()?;
        if ip.next_header() != IpProtocol::Udp {
            return None;
        }
        let dst_ip = ip.dst_addr().octets();
        let udp = UdpPacket::new_checked(ip.payload()).ok()?;
        match udp.dst_port() {
            67 => self.dhcp(udp.payload(), client_mac),
            53 => {
                self.dns_to.push(dst_ip);
                self.dns(
                    udp.payload(),
                    client_mac,
                    ip.src_addr().octets(),
                    udp.src_port(),
                    dst_ip,
                )
            }
            _ => None,
        }
    }

    fn dhcp(&mut self, payload: &[u8], client_mac: [u8; 6]) -> Option<Vec<u8>> {
        let pkt = DhcpPacket::new_checked(payload).ok()?;
        let req = DhcpRepr::parse(&pkt).ok()?;
        self.dhcp_seen += 1;
        let message_type = match req.message_type {
            DhcpMessageType::Discover => DhcpMessageType::Offer,
            DhcpMessageType::Request => DhcpMessageType::Ack,
            _ => return None,
        };
        let mut dns = heapless::Vec::new();
        dns.push(v4(DNS)).ok()?;
        let reply = DhcpRepr {
            message_type,
            transaction_id: req.transaction_id,
            secs: 0,
            client_hardware_address: req.client_hardware_address,
            client_ip: Ipv4Address::UNSPECIFIED,
            your_ip: v4(OFFER),
            server_ip: v4(ROUTER),
            router: Some(v4(ROUTER)),
            subnet_mask: Some(Ipv4Address::new(255, 255, 255, 0)),
            relay_agent_ip: Ipv4Address::UNSPECIFIED,
            broadcast: false,
            requested_ip: None,
            client_identifier: None,
            server_identifier: Some(v4(ROUTER)),
            parameter_request_list: None,
            dns_servers: Some(dns),
            max_size: None,
            lease_duration: Some(3600),
            renew_duration: None,
            rebind_duration: None,
            additional_options: &[],
        };
        let mut buf = vec![0u8; reply.buffer_len()];
        reply
            .emit(&mut DhcpPacket::new_unchecked(&mut buf[..]))
            .ok()?;
        let _ = client_mac;
        Some(udp_frame(
            [0xff; 6],
            (ROUTER, 67),
            ([255, 255, 255, 255], 68),
            &buf,
        ))
    }

    fn dns(
        &mut self,
        q: &[u8],
        client_mac: [u8; 6],
        client_ip: [u8; 4],
        client_port: u16,
        server_ip: [u8; 4],
    ) -> Option<Vec<u8>> {
        // Cabecera de 12 bytes, una pregunta: etiquetas, tipo y clase.
        let id = u16::from_be_bytes([q[0], q[1]]);
        let mut i = 12;
        let mut labels = Vec::new();
        while q[i] != 0 {
            let n = q[i] as usize;
            labels.push(String::from_utf8(q[i + 1..i + 1 + n].to_vec()).ok()?);
            i += 1 + n;
        }
        let qend = i + 5;
        let name = labels.join(".");
        self.questions.push((name.clone(), id));
        let found = name == "servidor.prueba";
        let mut r = Vec::new();
        r.extend_from_slice(&id.to_be_bytes());
        r.extend_from_slice(if found { &[0x81, 0x80] } else { &[0x81, 0x83] });
        r.extend_from_slice(&[0, 1, 0, found as u8, 0, 0, 0, 0]);
        r.extend_from_slice(&q[12..qend]);
        if found {
            // Puntero al nombre de la pregunta, A, IN, TTL 60, 4 bytes.
            r.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
            r.extend_from_slice(&ROUTER);
        }
        Some(udp_frame(
            client_mac,
            (server_ip, 53),
            (client_ip, client_port),
            &r,
        ))
    }
}

/// Lleva tramas entre la pila y el servidor y avanza el reloj.
fn pump(net: &mut Net, srv: &mut Server, t: &mut u64) {
    let mut f = [0u8; MTU];
    net.poll(*t);
    while let Some(n) = net.egress(&mut f) {
        if let Some(reply) = srv.handle(&f[..n]) {
            assert!(net.ingress(&reply));
        }
    }
    net.poll(*t);
    *t += 100;
}

fn configure(net: &mut Net, srv: &mut Server) -> u64 {
    let mut t = 0;
    for _ in 0..200 {
        pump(net, srv, &mut t);
        if net.status().addr.is_some() {
            return t;
        }
    }
    panic!("DHCP no configuró la pila");
}

fn resolve(
    net: &mut Net,
    srv: &mut Server,
    t: &mut u64,
    name: &str,
) -> Result<[u8; 4], ResolveError> {
    let mut q = net.resolve(name.as_bytes())?;
    for _ in 0..300 {
        pump(net, srv, t);
        match net.query_result(q) {
            Ok(r) => return r,
            Err(back) => q = back,
        }
    }
    panic!("la pregunta por {name} no terminó");
}

#[test]
fn dhcp_and_dns() {
    let mut net = stack(dhcp_setup(1));
    let mut srv = Server::default();
    assert_eq!(net.status().source, Source::None);
    assert_eq!(
        net.resolve(b"servidor.prueba").err(),
        Some(ResolveError::NoServer)
    );
    let mut t = configure(&mut net, &mut srv);
    let st = net.status();
    assert_eq!(st.addr, Some((OFFER, 24)));
    assert_eq!(st.gateway, Some(ROUTER));
    assert_eq!(st.dns, Some(DNS));
    assert_eq!((st.source, st.dns_source), (Source::Dhcp, Source::Dhcp));
    assert!(srv.dhcp_seen >= 2, "DISCOVER y REQUEST");

    assert_eq!(
        resolve(&mut net, &mut srv, &mut t, "servidor.prueba"),
        Ok(ROUTER)
    );
    assert_eq!(
        resolve(&mut net, &mut srv, &mut t, "no.existe"),
        Err(ResolveError::NotFound)
    );
    assert!(srv.dns_to.iter().all(|&d| d == DNS));
    // Lo que no es un nombre no sale a la red.
    let before = srv.questions.len();
    for bad in ["1.2.3.4", "a..b", "-x", ""] {
        assert_eq!(
            net.resolve(bad.as_bytes()).err(),
            Some(ResolveError::Invalid),
            "{bad}"
        );
    }
    for _ in 0..20 {
        pump(&mut net, &mut srv, &mut t);
    }
    assert_eq!(srv.questions.len(), before);
    // De a una pregunta.
    let q = net.resolve(b"servidor.prueba").ok().unwrap();
    assert_eq!(net.resolve(b"otro.prueba").err(), Some(ResolveError::Busy));
    net.cancel(q);
    assert!(net.resolve(b"otro.prueba").is_ok());
}

#[test]
fn fixed_dns_wins() {
    let mut net = stack(Setup {
        dns: Some(ROUTER),
        ..dhcp_setup(2)
    });
    let mut srv = Server::default();
    let mut t = configure(&mut net, &mut srv);
    let st = net.status();
    assert_eq!((st.dns, st.dns_source), (Some(ROUTER), Source::Fixed));
    assert_eq!(st.source, Source::Dhcp);
    assert_eq!(
        resolve(&mut net, &mut srv, &mut t, "servidor.prueba"),
        Ok(ROUTER)
    );
    assert_eq!(srv.dns_to, vec![ROUTER]);
}

#[test]
fn fixed_address_no_dhcp() {
    let mut net = stack(Setup {
        fixed: Some(Ipv4Config {
            addr: [10, 0, 5, 30],
            prefix: 24,
            gateway: Some(ROUTER),
        }),
        dns: Some(DNS),
        seed: 3,
    });
    let mut srv = Server::default();
    let st = net.status();
    assert_eq!(st.addr, Some(([10, 0, 5, 30], 24)));
    assert_eq!((st.source, st.dns_source), (Source::Fixed, Source::Fixed));
    let mut t = 0;
    assert_eq!(
        resolve(&mut net, &mut srv, &mut t, "servidor.prueba"),
        Ok(ROUTER)
    );
    for _ in 0..50 {
        pump(&mut net, &mut srv, &mut t);
    }
    assert_eq!(srv.dhcp_seen, 0, "con dirección fija no se pide DHCP");
}

/// Con otra semilla, otros identificadores: no son adivinables por quien
/// no conoce la semilla (que sale de la syscall `random`).
#[test]
fn seed_changes_ids() {
    let ids: Vec<u16> = [10u64, 11]
        .iter()
        .map(|&seed| {
            let mut net = stack(dhcp_setup(seed));
            let mut srv = Server::default();
            let mut t = configure(&mut net, &mut srv);
            resolve(&mut net, &mut srv, &mut t, "servidor.prueba").unwrap();
            srv.questions[0].1
        })
        .collect();
    assert_ne!(ids[0], ids[1]);
}

#[test]
fn names_module() {
    assert!(name::valid(b"servidor.prueba").is_some());
}
