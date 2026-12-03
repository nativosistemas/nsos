//! Cell `virtnet`: driver de red virtio (interfaz PCI legacy) en user-space.
//!
//! Capacidades de arranque (las entrega el kernel tras encontrar el
//! dispositivo `1af4:1000` en PCI):
//! 1. `IoPorts`: BAR0 del dispositivo (registros virtio legacy).
//! 2. `Memory` con `CONTROL`: 8 páginas contiguas para las dos virtqueues
//!    (recepción en las primeras 4, transmisión en las últimas 4).
//! 3. `Memory` con `CONTROL`: búferes de datos (`RX_BUFS` de recepción y uno
//!    de transmisión).
//! 4. Canal con el cliente (la cell `enlace`).
//! 5. `Irq` de su línea de interrupción, si el kernel la pudo entregar.
//!
//! Protocolo con el cliente: el flujo `net` (el enlace) o el flujo `eth`
//! (la cell `red`, tramas Ethernet crudas en pedazos; ver `run_raw`), según
//! el contrato del canal que le dieron.
//!
//! Con `net`:
//! `Send` con un paquete → el driver lo manda en una trama Ethernet de
//! difusión con EtherType `nsos_link::ETHERTYPE` (precedido por su largo,
//! porque Ethernet rellena las tramas cortas). Cada trama recibida con ese
//! EtherType llega al cliente como `Recv`, **sin bloquear**: si la cola del
//! cliente está llena, la trama se descarta (como una placa con el anillo
//! lleno). Así el driver nunca queda esperando al enlace mientras el enlace
//! lo espera a él. El resto
//! del tráfico se descarta. El driver no autentica nada: eso es trabajo del
//! enlace, y el driver podría estar comprometido sin que el enlace acepte
//! una trama falsa.
//!
//! Cuando no hay nada que hacer duerme en `wait` sobre el canal del cliente
//! y `IRQ_PENDING` a la vez; al llegar la interrupción lee el ISR (eso apaga
//! la línea), atiende los anillos y hace `irq_ack`. Sin línea (compartida con
//! otro dispositivo) sondea cediendo la CPU. Termina con 0 cuando el cliente
//! cierra.

#![no_std]
#![no_main]
#![deny(unsafe_code)]

use nsos_rt::abi::cap::signals;
use nsos_rt::abi::msg::MAX_DATA;
use nsos_rt::abi::{CapHandle, Error, Rights};
use nsos_rt::contract::protocols::{eth, net};
use nsos_rt::contract::{Bytes, Chan, RecvError, TrySendError};
use nsos_rt::{
    bootstrap, fence, ioport_read, ioport_write, mem_info, mem_map, println, wait, wait_item,
    yield_now, DevIrq, Mapped, Sys,
};
const ETHERTYPE: u16 = 0x88B5;

// Registros virtio legacy (desplazamientos desde BAR0).
const REG_DEVICE_FEATURES: u16 = 0x00;
const REG_GUEST_FEATURES: u16 = 0x04;
const REG_QUEUE_PFN: u16 = 0x08;
const REG_QUEUE_SIZE: u16 = 0x0C;
const REG_QUEUE_SELECT: u16 = 0x0E;
const REG_QUEUE_NOTIFY: u16 = 0x10;
const REG_STATUS: u16 = 0x12;
/// Registro ISR: leerlo apaga la línea de interrupción.
const REG_ISR: u16 = 0x13;
/// `VRING_AVAIL_F_NO_INTERRUPT`.
const AVAIL_NO_INTERRUPT: u16 = 1;
/// Red de seguridad de cada espera (el driver vuelve a mirar los anillos).
const IRQ_TIMEOUT_NS: u64 = 50_000_000;
/// Configuración del dispositivo (sin MSI-X): la MAC.
const REG_MAC: u16 = 0x14;

const STATUS_ACK: u32 = 1;
const STATUS_DRIVER: u32 = 2;
const STATUS_DRIVER_OK: u32 = 4;
const STATUS_FAILED: u32 = 128;

const RX_QUEUE: u16 = 0;
const TX_QUEUE: u16 = 1;
const DESC_WRITE: u16 = 2;
const RING_VADDR: u64 = 0x1000_0000;
const BUF_VADDR: u64 = 0x2000_0000;
const PAGE: usize = 4096;
/// Cada cola ocupa como mucho 4 páginas del objeto de anillos.
const QUEUE_SPAN: usize = 4 * PAGE;
const RX_BUFS: usize = 8;
const BUF_SIZE: usize = 2048;
/// Cabecera virtio-net legacy (sin `MRG_RXBUF`).
const NET_HDR: usize = 10;
const ETH_HDR: usize = 14;
const MAX_POLLS: u32 = 1_000_000;

struct Queue {
    base: usize,
    size: usize,
    avail_off: usize,
    used_off: usize,
    next_avail: u16,
    last_used: u16,
}

struct Device {
    ports: CapHandle,
    ring: Mapped,
    buf: Mapped,
    buf_phys: u64,
    ring_phys: u64,
    mac: [u8; 6],
    rx: Queue,
    tx: Queue,
    irq: DevIrq,
}

fn align_up(v: usize, a: usize) -> usize {
    v.div_ceil(a) * a
}

impl Device {
    fn reg_w(&self, off: u16, width: u8, v: u32) -> Result<(), Error> {
        ioport_write(self.ports, off, width, v)
    }
    fn reg_r(&self, off: u16, width: u8) -> Result<u32, Error> {
        ioport_read(self.ports, off, width)
    }

    fn setup_queue(&self, index: u16, base: usize) -> Result<Queue, Error> {
        self.reg_w(REG_QUEUE_SELECT, 2, index as u32)?;
        let n = self.reg_r(REG_QUEUE_SIZE, 2)? as usize;
        let avail_off = 16 * n;
        let used_off = align_up(avail_off + 6 + 2 * n, PAGE);
        let total = used_off + align_up(6 + 8 * n, PAGE);
        if n == 0 || total > QUEUE_SPAN || base + total > self.ring.len() {
            println!("virtnet: la cola {} de {} entradas no entra", index, n);
            return Err(Error::NoMemory);
        }
        self.reg_w(
            REG_QUEUE_PFN,
            4,
            ((self.ring_phys + base as u64) / PAGE as u64) as u32,
        )?;
        if !self.irq.present() {
            self.ring.write_u16(base + avail_off, AVAIL_NO_INTERRUPT);
        }
        Ok(Queue {
            base,
            size: n,
            avail_off,
            used_off,
            next_avail: 0,
            last_used: 0,
        })
    }

    /// Llegó una interrupción: apagar la línea (leer el ISR) y rearmarla.
    fn irq_done(&self) -> Result<(), Error> {
        self.reg_r(REG_ISR, 1)?;
        self.irq.ack();
        Ok(())
    }

    fn init(
        ports: CapHandle,
        ring_cap: CapHandle,
        buf_cap: CapHandle,
        irq: DevIrq,
    ) -> Result<Device, Error> {
        let ring = mem_map(ring_cap, RING_VADDR, Rights::READ | Rights::WRITE)?;
        let buf = mem_map(buf_cap, BUF_VADDR, Rights::READ | Rights::WRITE)?;
        let ring_phys = mem_info(ring_cap)?.phys;
        let buf_phys = mem_info(buf_cap)?.phys;
        if ring_phys == 0 || buf_phys == 0 {
            return Err(Error::AccessDenied); // sin CONTROL no hay DMA
        }
        if buf.len() < (RX_BUFS + 1) * BUF_SIZE || ring.len() < 2 * QUEUE_SPAN {
            return Err(Error::NoMemory);
        }
        let mut d = Device {
            ports,
            ring,
            buf,
            buf_phys,
            ring_phys,
            mac: [0; 6],
            rx: empty_queue(),
            tx: empty_queue(),
            irq,
        };
        // Secuencia legacy: reset, ACK, DRIVER, colas, DRIVER_OK.
        d.reg_w(REG_STATUS, 1, 0)?;
        d.reg_w(REG_STATUS, 1, STATUS_ACK)?;
        d.reg_w(REG_STATUS, 1, STATUS_ACK | STATUS_DRIVER)?;
        let features = d.reg_r(REG_DEVICE_FEATURES, 4)?;
        d.reg_w(REG_GUEST_FEATURES, 4, 0)?; // sin features opcionales
        let mut mac = [0u8; 6];
        for (i, b) in mac.iter_mut().enumerate() {
            *b = d.reg_r(REG_MAC + i as u16, 1)? as u8;
        }
        d.mac = mac;
        d.rx = match d.setup_queue(RX_QUEUE, 0) {
            Ok(q) => q,
            Err(e) => {
                d.reg_w(REG_STATUS, 1, STATUS_FAILED)?;
                return Err(e);
            }
        };
        d.tx = match d.setup_queue(TX_QUEUE, QUEUE_SPAN) {
            Ok(q) => q,
            Err(e) => {
                d.reg_w(REG_STATUS, 1, STATUS_FAILED)?;
                return Err(e);
            }
        };
        // Todos los búferes de recepción, a disposición del dispositivo.
        for i in 0..RX_BUFS {
            d.post_rx(i as u16);
        }
        d.reg_w(REG_STATUS, 1, STATUS_ACK | STATUS_DRIVER | STATUS_DRIVER_OK)?;
        d.reg_w(REG_QUEUE_NOTIFY, 2, RX_QUEUE as u32)?;
        let m = d.mac;
        println!(
            "virtnet: listo (features {:#x}, MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}, colas de {} y {}, {})",
            features, m[0], m[1], m[2], m[3], m[4], m[5], d.rx.size, d.tx.size,
            if d.irq.present() { "con interrupciones" } else { "sondeando" }
        );
        Ok(d)
    }

    /// Publica el descriptor `id` (búfer de recepción `id`) en "avail".
    fn post_rx(&mut self, id: u16) {
        let q = &mut self.rx;
        let desc = q.base + 16 * id as usize;
        self.ring
            .write_u64(desc, self.buf_phys + (id as usize * BUF_SIZE) as u64);
        self.ring.write_u32(desc + 8, BUF_SIZE as u32);
        self.ring.write_u16(desc + 12, DESC_WRITE);
        self.ring.write_u16(desc + 14, 0);
        let slot = q.base + q.avail_off + 4 + 2 * (q.next_avail as usize % q.size);
        self.ring.write_u16(slot, id);
        fence();
        q.next_avail = q.next_avail.wrapping_add(1);
        self.ring.write_u16(q.base + q.avail_off + 2, q.next_avail);
        fence();
    }

    /// Manda `payload` en una trama Ethernet de difusión del enlace.
    fn transmit(&mut self, payload: &[u8]) -> Result<(), Error> {
        let mut frame = [0u8; ETH_HDR + 2 + MAX_DATA];
        frame[..6].copy_from_slice(&[0xff; 6]);
        frame[6..12].copy_from_slice(&self.mac);
        frame[12..14].copy_from_slice(&ETHERTYPE.to_be_bytes());
        frame[14..16].copy_from_slice(&(payload.len() as u16).to_le_bytes());
        let n = payload.len().min(MAX_DATA);
        frame[16..16 + n].copy_from_slice(&payload[..n]);
        self.transmit_frame(&frame[..16 + n])
    }

    /// Manda una trama Ethernet entera (sin el FCS), rellenada a 60 bytes.
    fn transmit_frame(&mut self, eth: &[u8]) -> Result<(), Error> {
        let off = RX_BUFS * BUF_SIZE;
        // Ethernet: 60 bytes como mínimo (sin el FCS).
        let frame_len = (NET_HDR + eth.len()).max(NET_HDR + 60);
        if frame_len > BUF_SIZE || eth.len() < ETH_HDR {
            return Err(Error::InvalidArgs);
        }
        for i in 0..frame_len {
            self.buf.write_u8(off + i, 0);
        }
        self.buf.write_bytes(off + NET_HDR, eth);
        let q = &mut self.tx;
        let desc = q.base;
        self.ring.write_u64(desc, self.buf_phys + off as u64);
        self.ring.write_u32(desc + 8, frame_len as u32);
        self.ring.write_u16(desc + 12, 0);
        self.ring.write_u16(desc + 14, 0);
        let slot = q.base + q.avail_off + 4 + 2 * (q.next_avail as usize % q.size);
        self.ring.write_u16(slot, 0);
        fence();
        q.next_avail = q.next_avail.wrapping_add(1);
        self.ring.write_u16(q.base + q.avail_off + 2, q.next_avail);
        fence();
        let (used, want) = (q.base + q.used_off + 2, q.next_avail);
        self.reg_w(REG_QUEUE_NOTIFY, 2, TX_QUEUE as u32)?;
        for _ in 0..MAX_POLLS {
            fence();
            if self.ring.read_u16(used) == want {
                return Ok(());
            }
            if self.irq.wait(IRQ_TIMEOUT_NS) {
                self.irq_done()?;
            }
        }
        Err(Error::TimedOut)
    }

    /// Si llegó una trama, la entrega entera (sin la cabecera virtio) a
    /// `deliver` y devuelve el búfer al dispositivo. `Ok(false)` si no había
    /// nada.
    fn poll_rx(
        &mut self,
        mut deliver: impl FnMut(&[u8]) -> Result<(), Error>,
    ) -> Result<bool, Error> {
        fence();
        let q = &self.rx;
        if self.ring.read_u16(q.base + q.used_off + 2) == q.last_used {
            return Ok(false);
        }
        let elem = q.base + q.used_off + 4 + 8 * (q.last_used as usize % q.size);
        let id = self.ring.read_u32(elem) as usize;
        let len = self.ring.read_u32(elem + 4) as usize;
        self.rx.last_used = self.rx.last_used.wrapping_add(1);
        if id >= RX_BUFS {
            return Err(Error::BadMessage);
        }
        let base = id * BUF_SIZE;
        let len = len.min(BUF_SIZE);
        let mut frame = [0u8; BUF_SIZE];
        for (i, b) in frame.iter_mut().take(len).enumerate() {
            *b = self.buf.read_u8(base + i);
        }
        self.post_rx(id as u16);
        self.reg_w(REG_QUEUE_NOTIFY, 2, RX_QUEUE as u32)?;
        if len >= NET_HDR + ETH_HDR {
            deliver(&frame[NET_HDR..len])?;
        }
        Ok(true)
    }
}

/// Lo que lleva una trama del enlace (EtherType propio, precedido por su
/// largo), si lo es.
fn link_payload(eth: &[u8]) -> Option<&[u8]> {
    if eth.len() < ETH_HDR + 2 || eth[12..14] != ETHERTYPE.to_be_bytes() {
        return None;
    }
    let n = u16::from_le_bytes([eth[ETH_HDR], eth[ETH_HDR + 1]]) as usize;
    eth.get(ETH_HDR + 2..ETH_HDR + 2 + n)
        .filter(|p| p.len() <= MAX_DATA)
}

fn empty_queue() -> Queue {
    Queue {
        base: 0,
        size: 0,
        avail_off: 0,
        used_off: 0,
        next_avail: 0,
        last_used: 0,
    }
}

type Client = Chan<Sys, net::server::Open>;

fn run(dev: &mut Device, client: Client) -> Result<(), Error> {
    // `None` solo un instante, mientras se manda o se recibe.
    let mut client = Some(client);
    let mut dropped = 0u64;
    loop {
        let mut idle = true;
        let c = client.take().ok_or(Error::PeerClosed)?;
        client = Some(match c.try_recv() {
            Ok(net::server::recv::Open::Send(c, p)) => {
                dev.transmit(p.packet.as_slice())?;
                idle = false;
                c
            }
            Err(RecvError::Violation { chan, label }) => {
                println!("virtnet: mensaje fuera de protocolo {}", label);
                chan
            }
            Err(RecvError::WouldBlock(c)) => c,
            Err(RecvError::Failed(Error::PeerClosed)) => return Ok(()),
            Err(RecvError::Failed(e)) => return Err(e),
        });
        // Lo que llega se entrega sin bloquear: `net` es un flujo, y si el
        // enlace no lee (o alguien inunda la red), la trama se descarta como
        // en una placa con el anillo lleno, en vez de quedar los dos
        // bloqueados esperándose (`Contract.stream_unbounded`).
        while dev.poll_rx(|eth| {
            let Some(p) = link_payload(eth) else {
                return Ok(()); // el resto del tráfico se descarta
            };
            let c = client.take().ok_or(Error::PeerClosed)?;
            let packet = Bytes::new(p).ok_or(Error::InvalidArgs)?;
            client = Some(match c.try_send(net::Recv { packet }) {
                Ok(c) => c,
                Err(TrySendError::Full(c)) => {
                    dropped += 1;
                    if dropped.is_power_of_two() {
                        println!("virtnet: el enlace no lee; descarté {} tramas", dropped);
                    }
                    c
                }
                Err(TrySendError::Failed(e)) => return Err(e),
            });
            Ok(())
        })? {
            idle = false;
        }
        if idle && dev.irq.present() {
            // Dormir hasta un pedido del cliente o una interrupción.
            let h = client.as_ref().ok_or(Error::PeerClosed)?.handle();
            let mut items = [
                wait_item(h, signals::READABLE | signals::PEER_CLOSED),
                dev.irq.item(),
            ];
            if wait(&mut items, IRQ_TIMEOUT_NS).is_ok()
                && items[1].observed & signals::IRQ_PENDING != 0
            {
                dev.irq.count += 1;
                dev.irq_done()?;
            }
        } else if idle {
            yield_now();
        }
    }
}

type Raw = Chan<Sys, eth::server::Open>;

/// Modo crudo (flujo `eth`, la cell `red`): tramas Ethernet enteras (hasta
/// `frag::FRAME_MAX` bytes) en pedazos (`nsos_link::frag`). Lo que llega se
/// entrega sin esperar, como en el modo del enlace: si la cola de `red` se
/// llena a mitad de una trama, se pierde el resto y `red` la descarta.
fn run_raw(dev: &mut Device, client: Raw) -> Result<(), Error> {
    use nsos_link::frag;
    let mut out = frag::Reassembly::<{ frag::FRAME_MAX }>::new();
    let mut tag = 0u16;
    let mut client = Some(match client.try_send(eth::Mac { mac: dev.mac }) {
        Ok(c) => c,
        Err(TrySendError::Full(c)) => c,
        Err(TrySendError::Failed(e)) => return Err(e),
    });
    let (mut dropped, mut big) = (0u64, 0u64);
    loop {
        let mut idle = true;
        let c = client.take().ok_or(Error::PeerClosed)?;
        client = Some(match c.try_recv() {
            Ok(eth::server::recv::Open::Tx(c, f)) => {
                if let Some(frame) = out.push(f.part, f.tag, f.frame.as_slice()) {
                    // Una trama inválida (más corta que la cabecera) se descarta.
                    let _ = dev.transmit_frame(frame);
                }
                idle = false;
                c
            }
            Err(RecvError::Violation { chan, label }) => {
                println!("virtnet: mensaje fuera de protocolo {}", label);
                chan
            }
            Err(RecvError::WouldBlock(c)) => c,
            Err(RecvError::Failed(Error::PeerClosed)) => return Ok(()),
            Err(RecvError::Failed(e)) => return Err(e),
        });
        while dev.poll_rx(|f| {
            if f.len() > frag::FRAME_MAX {
                big += 1;
                if big.is_power_of_two() {
                    println!(
                        "virtnet: descarté {} tramas de más de {} bytes",
                        big,
                        frag::FRAME_MAX
                    );
                }
                return Ok(());
            }
            tag = tag.wrapping_add(1);
            for (part, piece) in frag::pieces(f) {
                let frame = Bytes::new(piece).ok_or(Error::InvalidArgs)?;
                let c = client.take().ok_or(Error::PeerClosed)?;
                match c.try_send(eth::Rx { part, tag, frame }) {
                    Ok(c) => client = Some(c),
                    Err(TrySendError::Full(c)) => {
                        // El resto de la trama no sirve: `red` la descarta.
                        client = Some(c);
                        dropped += 1;
                        if dropped.is_power_of_two() {
                            println!("virtnet: la red no lee; descarté {} tramas", dropped);
                        }
                        break;
                    }
                    Err(TrySendError::Failed(e)) => return Err(e),
                }
            }
            Ok(())
        })? {
            idle = false;
        }
        if idle && dev.irq.present() {
            let h = client.as_ref().ok_or(Error::PeerClosed)?.handle();
            let mut items = [
                wait_item(h, signals::READABLE | signals::PEER_CLOSED),
                dev.irq.item(),
            ];
            if wait(&mut items, IRQ_TIMEOUT_NS).is_ok()
                && items[1].observed & signals::IRQ_PENDING != 0
            {
                dev.irq.count += 1;
                dev.irq_done()?;
            }
        } else if idle {
            yield_now();
        }
    }
}

nsos_rt::entry!(main);

fn main() -> i32 {
    // El cliente decide el modo: el enlace (`net`) o tramas crudas (`eth`).
    let (link, raw) = match Client::open(Sys, bootstrap(4)) {
        Ok(c) => (Some(c), None),
        Err(_) => match Raw::open(Sys, bootstrap(4)) {
            Ok(c) => (None, Some(c)),
            Err(_) => {
                println!("virtnet: la capacidad del cliente no es un canal net ni eth");
                return 1;
            }
        },
    };
    let irq = DevIrq::from_bootstrap(5);
    let mut dev = match Device::init(bootstrap(1), bootstrap(2), bootstrap(3), irq) {
        Ok(d) => d,
        Err(e) => {
            println!("virtnet: inicialización falló: {:?}", e);
            return 2;
        }
    };
    let r = match (link, raw) {
        (Some(c), _) => run(&mut dev, c),
        (_, Some(c)) => run_raw(&mut dev, c),
        _ => Ok(()),
    };
    match r {
        Ok(()) => {
            println!("virtnet: termino ({} interrupciones)", dev.irq.count);
            0
        }
        Err(e) => {
            println!("virtnet: {:?}", e);
            3
        }
    }
}
