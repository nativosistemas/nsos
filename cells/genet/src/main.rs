//! Cell `genet`: driver de la Ethernet GENET v5 de la Raspberry Pi 4, en
//! user-space. La lógica está en `nsos_genet` (probada en el host contra un
//! modelo de la placa); esta cell la conecta con sus capacidades y con la
//! cell `red`.
//!
//! Capacidades de arranque (las entrega el kernel si el device tree tiene
//! una GENET habilitada y no hay virtio-net):
//! 1. `IoPorts`: los registros de la GENET (MMIO, solo accesos alineados).
//!    El kernel revisa cada escritura con la guardia del DMA
//!    (`nsos_kcore::dmaguard`): los descriptores solo pueden apuntar a la
//!    memoria del punto 2.
//! 2. `Memory` con `CONTROL`: la memoria de DMA, contigua y sin caché (la
//!    Pi 4 no tiene coherencia de caché para el DMA).
//! 3. Canal `eth` con la cell `red` (tramas crudas en pedazos, como
//!    `virtnet`).
//! 4. `Memory` de solo lectura: la configuración (`nsos_genet::Config`).
//! 5. `Irq` de su línea, si el kernel la pudo entregar.
//!
//! La MAC es la del device tree; si no hay, la que dejó el firmware en la
//! placa; si tampoco, una al azar administrada localmente. El enlace se
//! consulta cada [`LINK_POLL_NS`]; las tramas que `red` manda sin enlace se
//! pierden (la cola de transmisión se llena), como en un cable desenchufado.
//! Si la placa informa índices imposibles, el driver la reinicia.

#![no_std]
#![no_main]
#![deny(unsafe_code)]

use nsos_genet::{Config, Dma, Error as GError, Genet, Regs};
use nsos_rt::abi::cap::signals;
use nsos_rt::abi::{CapHandle, Error, Rights};
use nsos_rt::contract::protocols::eth;
use nsos_rt::contract::{Bytes, Chan, RecvError, TrySendError};
use nsos_rt::{
    bootstrap, clock_ns, ioport_read, ioport_write, mem_info, mem_map, println, random_bytes, wait,
    wait_item, DevIrq, Mapped, Sys,
};

const DMA_VADDR: u64 = 0x1000_0000;
const CFG_VADDR: u64 = 0x2000_0000;
/// Cada cuánto se consulta el enlace.
const LINK_POLL_NS: u64 = 1_000_000_000;
/// Red de seguridad de cada espera con interrupción.
const IRQ_TIMEOUT_NS: u64 = 50_000_000;
/// Sin interrupción: cada cuánto se mira la placa.
const POLL_NS: u64 = 1_000_000;

type Raw = Chan<Sys, eth::server::Open>;

/// Los registros, por la capacidad 1.
struct MmioRegs(CapHandle);

impl Regs for MmioRegs {
    fn read(&mut self, off: usize) -> u32 {
        // Los desplazamientos del driver son constantes dentro de la región:
        // un error acá es un bug (o una región más chica de lo debido).
        ioport_read(self.0, off as u16, 4).unwrap_or(u32::MAX)
    }

    fn write(&mut self, off: usize, val: u32) {
        if let Err(e) = ioport_write(self.0, off as u16, 4, val) {
            println!("genet: escribir {:#x} en {:#x}: {:?}", val, off, e);
        }
    }

    fn delay_us(&mut self, us: u32) {
        // El reloj sin capacidad es de 1 ms: espera al menos `us`.
        let end = clock_ns() + us as u64 * 1000;
        while clock_ns() < end {}
    }
}

/// La memoria de DMA (mapeada sin caché: memoria de dispositivo en ARM64,
/// que solo admite accesos alineados).
struct DmaMem {
    m: Mapped,
    phys: u64,
}

impl Dma for DmaMem {
    fn phys(&self) -> u64 {
        self.phys
    }

    fn size(&self) -> usize {
        self.m.len()
    }

    fn read(&self, off: usize, buf: &mut [u8]) {
        let mut w = off & !3;
        while w < off + buf.len() {
            let bytes = self.m.read_u32(w).to_le_bytes();
            for (i, b) in bytes.iter().enumerate() {
                let at = w + i;
                if (off..off + buf.len()).contains(&at) {
                    buf[at - off] = *b;
                }
            }
            w += 4;
        }
    }

    fn write(&mut self, off: usize, data: &[u8]) {
        let mut w = off & !3;
        while w < off + data.len() {
            let mut bytes = if w >= off && w + 4 <= off + data.len() {
                [0; 4]
            } else {
                self.m.read_u32(w).to_le_bytes()
            };
            for (i, b) in bytes.iter_mut().enumerate() {
                let at = w + i;
                if (off..off + data.len()).contains(&at) {
                    *b = data[at - off];
                }
            }
            self.m.write_u32(w, u32::from_le_bytes(bytes));
            w += 4;
        }
    }
}

type Drv = Genet<MmioRegs, DmaMem>;

fn show_mac(m: &[u8; 6]) -> [u8; 17] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = [b':'; 17];
    for (i, b) in m.iter().enumerate() {
        s[3 * i] = HEX[(b >> 4) as usize];
        s[3 * i + 1] = HEX[(b & 15) as usize];
    }
    s
}

fn setup(irq: &DevIrq) -> Result<Drv, &'static str> {
    let mut regs = MmioRegs(bootstrap(1));
    let dma_h = bootstrap(2);
    let phys = mem_info(dma_h).map_err(|_| "sin la memoria de DMA")?.phys;
    let m = mem_map(dma_h, DMA_VADDR, Rights::READ | Rights::WRITE)
        .map_err(|_| "no pude mapear la memoria de DMA")?;
    let c = mem_map(bootstrap(4), CFG_VADDR, Rights::READ).map_err(|_| "sin configuración")?;
    let mut raw = [0u8; nsos_genet::CONFIG_LEN];
    for (i, b) in raw.iter_mut().enumerate() {
        *b = c.read_u8(i);
    }
    let cfg = Config::decode(&raw).ok_or("configuración inválida")?;
    let (mac, origin) = match (cfg.mac, Genet::<MmioRegs, DmaMem>::firmware_mac(&mut regs)) {
        (Some(m), _) => (m, "del device tree"),
        (None, Some(m)) => (m, "del firmware"),
        (None, None) => {
            let mut m = [0u8; 6];
            random_bytes(&mut m).map_err(|_| "sin MAC y sin números al azar")?;
            m[0] = (m[0] & 0xfe) | 0x02; // individual, administrada localmente
            (m, "al azar")
        }
    };
    let mut g = Genet::new(regs, DmaMem { m, phys }, mac, &cfg).map_err(|e| match e {
        GError::Version(_) => "no es una GENET v5",
        GError::DmaTooSmall => "la memoria de DMA es chica",
        GError::DmaUnreachable => "la memoria de DMA está fuera del alcance de la placa",
        _ => "no arrancó",
    })?;
    match g.init() {
        Ok(id) => println!(
            "genet: GENET v5, PHY {:#010x} en la dirección {}, MAC {} ({}), {}",
            id,
            cfg.phy_addr,
            core::str::from_utf8(&show_mac(&mac)).unwrap_or("?"),
            origin,
            if irq.present() {
                "con interrupción"
            } else {
                "sin interrupción"
            }
        ),
        Err(e) => {
            println!("genet: inicialización falló: {:?}", e);
            return Err("no arrancó");
        }
    }
    Ok(g)
}

/// Le pasa a `red` las tramas recibidas.
fn deliver(
    g: &mut Drv,
    client: &mut Option<Raw>,
    tag: &mut u16,
    dropped: &mut u64,
) -> Result<usize, GError> {
    use nsos_link::frag;
    let mut failed = None;
    let n = g.poll_rx(|f| {
        *tag = tag.wrapping_add(1);
        for (part, piece) in frag::pieces(f) {
            let Some(frame) = Bytes::new(piece) else {
                return;
            };
            let Some(c) = client.take() else { return };
            match c.try_send(eth::Rx {
                part,
                tag: *tag,
                frame,
            }) {
                Ok(c) => *client = Some(c),
                Err(TrySendError::Full(c)) => {
                    // El resto de la trama no sirve: `red` la descarta.
                    *client = Some(c);
                    *dropped += 1;
                    if dropped.is_power_of_two() {
                        println!("genet: la red no lee; descarté {} tramas", dropped);
                    }
                    return;
                }
                Err(TrySendError::Failed(e)) => {
                    failed = Some(e);
                    return;
                }
            }
        }
    })?;
    if let Some(e) = failed {
        println!("genet: el canal con la red falló: {:?}", e);
    }
    Ok(n)
}

fn run(g: &mut Drv, client: Raw, irq: &mut DevIrq) -> Result<(), Error> {
    use nsos_link::frag;
    let mut out = frag::Reassembly::<{ frag::FRAME_MAX }>::new();
    let (mut tag, mut dropped, mut busy) = (0u16, 0u64, 0u64);
    let mut client = Some(match client.try_send(eth::Mac { mac: g.mac() }) {
        Ok(c) => c,
        Err(TrySendError::Full(c)) => c,
        Err(TrySendError::Failed(e)) => return Err(e),
    });
    let mut next_link = 0;
    loop {
        let mut idle = true;
        let now = clock_ns();
        if now >= next_link {
            next_link = now + LINK_POLL_NS;
            match g.poll_link() {
                Ok(Some(Some(l))) => println!(
                    "genet: enlace arriba a {} Mbit/s, {}",
                    l.mbps,
                    if l.full_duplex {
                        "full duplex"
                    } else {
                        "half duplex"
                    }
                ),
                Ok(Some(None)) => println!("genet: enlace abajo"),
                Ok(None) => {}
                Err(e) => println!("genet: el PHY no responde: {:?}", e),
            }
        }
        let c = client.take().ok_or(Error::PeerClosed)?;
        client = Some(match c.try_recv() {
            Ok(eth::server::recv::Open::Tx(c, f)) => {
                if let Some(frame) = out.push(f.part, f.tag, f.frame.as_slice()) {
                    match g.transmit(frame) {
                        Ok(()) | Err(GError::BadFrame) => {}
                        Err(GError::Busy) => {
                            busy += 1;
                            if busy.is_power_of_two() && g.link().is_some() {
                                println!(
                                    "genet: cola de transmisión llena; descarté {} tramas",
                                    busy
                                );
                            }
                        }
                        Err(e) => restart(g, e),
                    }
                }
                idle = false;
                c
            }
            Err(RecvError::Violation { chan, label }) => {
                println!("genet: mensaje fuera de protocolo {}", label);
                chan
            }
            Err(RecvError::WouldBlock(c)) => c,
            Err(RecvError::Failed(Error::PeerClosed)) => return Ok(()),
            Err(RecvError::Failed(e)) => return Err(e),
        });
        match deliver(g, &mut client, &mut tag, &mut dropped) {
            Ok(0) => {}
            Ok(_) => idle = false,
            Err(e) => restart(g, e),
        }
        if client.is_none() {
            return Err(Error::PeerClosed);
        }
        if !idle {
            continue;
        }
        let h = client.as_ref().ok_or(Error::PeerClosed)?.handle();
        let timeout = next_link.saturating_sub(clock_ns()).max(1);
        if irq.present() {
            let mut items = [
                wait_item(h, signals::READABLE | signals::PEER_CLOSED),
                irq.item(),
            ];
            if wait(&mut items, timeout.min(IRQ_TIMEOUT_NS)).is_ok()
                && items[1].observed & signals::IRQ_PENDING != 0
            {
                irq.count += 1;
                g.ack_irq();
                irq.ack();
            }
        } else {
            let mut items = [wait_item(h, signals::READABLE | signals::PEER_CLOSED)];
            let _ = wait(&mut items, timeout.min(POLL_NS));
        }
    }
}

/// La placa informó algo imposible: se reinicia entera.
fn restart(g: &mut Drv, e: GError) {
    println!("genet: {:?}; reinicio la placa", e);
    if let Err(e) = g.init() {
        println!("genet: el reinicio falló: {:?}", e);
    }
}

nsos_rt::entry!(main);

fn main() -> i32 {
    let client = match Raw::open(Sys, bootstrap(3)) {
        Ok(c) => c,
        Err(_) => {
            println!("genet: la capacidad 3 no es un canal eth");
            return 1;
        }
    };
    let mut irq = DevIrq::from_bootstrap(5);
    let mut g = match setup(&irq) {
        Ok(g) => g,
        Err(e) => {
            println!("genet: {}", e);
            return 2;
        }
    };
    match run(&mut g, client, &mut irq) {
        Ok(()) => {
            println!("genet: termino ({} interrupciones)", irq.count);
            0
        }
        Err(e) => {
            println!("genet: {:?}", e);
            3
        }
    }
}
