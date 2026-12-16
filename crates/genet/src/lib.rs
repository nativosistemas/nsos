//! Driver de la Ethernet GENET v5 de la Raspberry Pi 4 (con su PHY
//! BCM54213PE por RGMII).
//!
//! Este crate tiene la lógica del driver, sin `unsafe` y sin saber de
//! syscalls: habla con el hardware por dos traits, [`Regs`] (los 64 KiB de
//! registros) y [`Dma`] (la memoria de los buffers). La cell `genet` los
//! implementa con sus capacidades; las pruebas, con un modelo de la GENET
//! en memoria (`sim`), porque QEMU no la emula.
//!
//! Cómo funciona:
//!
//! * Una cola de recepción y una de transmisión (la 16, la de por
//!   defecto), con [`RX_DESCS`] y [`TX_DESCS`] descriptores. Los
//!   descriptores están en el espacio de registros; cada uno apunta a un
//!   buffer fijo de [`BUF_LEN`] bytes en la memoria de DMA.
//! * Los índices de productor y consumidor son contadores de 16 bits que
//!   dan la vuelta; el descriptor es el contador módulo el tamaño de la
//!   cola (una potencia de dos que divide a 65 536, así las dos cuentas
//!   coinciden). Si el hardware informa un productor que no puede ser (más
//!   tramas pendientes que descriptores), el driver no lo sigue: devuelve
//!   [`Error::Ring`]. Kani demuestra que ningún par de índices da un
//!   descriptor fuera de la cola ([`pending`], [`slot`]).
//! * Al recibir, el largo sale del descriptor: el driver solo copia los
//!   bytes que caen dentro del buffer y descarta lo que no es una trama
//!   Ethernet sana ([`rx_frame`]; Kani lo demuestra para cualquier valor).
//! * El PHY se configura por MDIO para autonegociar 10, 100 o 1000 Mbit/s
//!   en full duplex (y 10/100 en semi). El driver consulta el enlace
//!   ([`Genet::poll_link`]) y, cuando sube, programa la velocidad en la
//!   MAC y la habilita.
//! * La MAC solo acepta tramas a su dirección y de difusión (el filtro
//!   MDF), no está en modo promiscuo.

#![no_std]
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate std;

pub mod regs;
#[cfg(test)]
mod sim;
#[cfg(test)]
mod tests;

use regs::*;

/// Descriptores de recepción en uso.
pub const RX_DESCS: usize = 32;
/// Descriptores de transmisión en uso.
pub const TX_DESCS: usize = 16;
/// Bytes de cada buffer.
pub const BUF_LEN: usize = 2048;
/// Memoria de DMA que necesita el driver: los buffers de recepción y
/// después los de transmisión.
pub const DMA_LEN: usize = (RX_DESCS + TX_DESCS) * BUF_LEN;
/// Las direcciones que ve el DMA de la GENET en la Pi 4: el bus `scb` mapea
/// solo el primer tramo de la RAM (`dma-ranges`).
pub const DMA_LIMIT: u64 = 0xFC00_0000;
/// Trama Ethernet más larga (sin el FCS, sin VLAN).
pub const FRAME_MAX: usize = 1514;
/// Trama más corta que se acepta al recibir: la cabecera.
pub const FRAME_MIN: usize = 14;
/// Trama más corta en el cable (sin el FCS): se rellena con ceros.
pub const FRAME_PAD: usize = 60;
/// Versión mayor que informa `SYS_REV_CTRL` en una GENET v5.
pub const VERSION_V5: u32 = 6;
/// Cuántas veces mira `START_BUSY` una operación de MDIO (cada 10 µs).
const MDIO_TRIES: u32 = 1000;

/// Los registros de la GENET.
pub trait Regs {
    /// Lee el registro de 32 bits en `off`.
    fn read(&mut self, off: usize) -> u32;
    /// Escribe el registro de 32 bits en `off`.
    fn write(&mut self, off: usize, val: u32);
    /// Espera unos `us` microsegundos.
    fn delay_us(&mut self, us: u32);
}

/// La memoria de los buffers (contigua, sin caché).
pub trait Dma {
    /// Dirección física del primer byte (la que ve el DMA).
    fn phys(&self) -> u64;
    /// Tamaño en bytes.
    fn size(&self) -> usize;
    /// Copia `buf.len()` bytes desde `off`.
    fn read(&self, off: usize, buf: &mut [u8]);
    /// Copia `data` a partir de `off`.
    fn write(&mut self, off: usize, data: &[u8]);
}

/// Qué falló.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// No es una GENET v5 (la versión que informa).
    Version(u32),
    /// La memoria de DMA es más chica que [`DMA_LEN`].
    DmaTooSmall,
    /// La memoria de DMA no está entera debajo de [`DMA_LIMIT`].
    DmaUnreachable,
    /// El DMA no se detuvo.
    Stuck,
    /// Una operación de MDIO no terminó o el PHY no respondió.
    Mdio,
    /// El hardware informó índices imposibles.
    Ring,
    /// La cola de transmisión está llena.
    Busy,
    /// La trama a mandar es muy corta o muy larga.
    BadFrame,
}

/// Cómo está conectado el PHY: qué lado agrega los retardos del reloj de
/// RGMII (`phy-mode` del device tree).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhyMode {
    Rgmii,
    RgmiiId,
    RgmiiRxid,
    RgmiiTxid,
}

impl PhyMode {
    fn code(self) -> u8 {
        match self {
            PhyMode::Rgmii => 1,
            PhyMode::RgmiiId => 2,
            PhyMode::RgmiiRxid => 3,
            PhyMode::RgmiiTxid => 4,
        }
    }

    fn from_code(c: u8) -> Option<Option<PhyMode>> {
        Some(match c {
            0 => None,
            1 => Some(PhyMode::Rgmii),
            2 => Some(PhyMode::RgmiiId),
            3 => Some(PhyMode::RgmiiRxid),
            4 => Some(PhyMode::RgmiiTxid),
            _ => return None,
        })
    }

    /// Si la MAC no agrega el retardo de transmisión (`ID_MODE_DIS`): como
    /// Linux, en `rgmii` y `rgmii-rxid`.
    fn id_mode_dis(mode: Option<PhyMode>) -> bool {
        matches!(mode, None | Some(PhyMode::Rgmii) | Some(PhyMode::RgmiiRxid))
    }
}

/// Lo que el kernel le pasa a la cell `genet` (lo leyó del device tree), en
/// un objeto de memoria de solo lectura.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// La MAC que puso el firmware, si hay.
    pub mac: Option<[u8; 6]>,
    /// Dirección del PHY en el bus MDIO.
    pub phy_addr: u8,
    /// Cómo está conectado el PHY.
    pub phy_mode: Option<PhyMode>,
}

/// Marca y versión del formato de [`Config`].
const CONFIG_MAGIC: [u8; 2] = *b"G1";
/// Bytes de [`Config`] codificada.
pub const CONFIG_LEN: usize = 11;

impl Config {
    /// `"G1" | hay MAC (0/1) | MAC (6) | PHY | modo`.
    pub fn encode(&self) -> [u8; CONFIG_LEN] {
        let mut b = [0; CONFIG_LEN];
        b[..2].copy_from_slice(&CONFIG_MAGIC);
        if let Some(mac) = self.mac {
            b[2] = 1;
            b[3..9].copy_from_slice(&mac);
        }
        b[9] = self.phy_addr;
        b[10] = self.phy_mode.map_or(0, PhyMode::code);
        b
    }

    /// Lo contrario de [`encode`](Self::encode); `None` si `b` no es una
    /// configuración válida.
    pub fn decode(b: &[u8]) -> Option<Config> {
        let b: &[u8; CONFIG_LEN] = b.get(..CONFIG_LEN)?.try_into().ok()?;
        if b[..2] != CONFIG_MAGIC || b[9] >= 32 {
            return None;
        }
        let mac = match b[2] {
            0 => None,
            1 => Some([b[3], b[4], b[5], b[6], b[7], b[8]]),
            _ => return None,
        };
        Some(Config {
            mac,
            phy_addr: b[9],
            phy_mode: PhyMode::from_code(b[10])?,
        })
    }
}

/// Si `mac` sirve como dirección propia: no es cero ni de grupo.
pub fn valid_mac(mac: &[u8; 6]) -> bool {
    mac != &[0; 6] && mac[0] & 1 == 0
}

/// Velocidad y duplex del enlace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Link {
    /// Mbit/s: 10, 100 o 1000.
    pub mbps: u16,
    pub full_duplex: bool,
}

/// Cuántas tramas hay pendientes entre el consumidor `cons` y el productor
/// `prod` de una cola de `n` descriptores; `None` si son más que `n` (el
/// hardware informó algo imposible).
pub fn pending(prod: u16, cons: u16, n: usize) -> Option<usize> {
    let k = prod.wrapping_sub(cons) as usize;
    (k <= n).then_some(k)
}

/// El descriptor del contador `i` en una cola de `n` (una potencia de dos).
pub fn slot(i: u16, n: usize) -> usize {
    i as usize & (n - 1)
}

/// Dónde está la trama de un descriptor de recepción con este
/// `LENGTH_STATUS`: (desplazamiento en el buffer, largo). `None` si el
/// hardware marcó un error, si no es una trama entera en un buffer o si el
/// largo no es el de una trama Ethernet.
pub fn rx_frame(length_status: u32) -> Option<(usize, usize)> {
    let len = ((length_status >> DESC_LEN_SHIFT) & DESC_LEN_MASK) as usize;
    let whole = length_status & (DESC_SOP | DESC_EOP) == DESC_SOP | DESC_EOP;
    if !whole || length_status & DESC_RX_ERRORS != 0 || len > BUF_LEN {
        return None;
    }
    // Los dos primeros bytes son el relleno de `RBUF_ALIGN_2B`.
    let frame = len.checked_sub(2)?;
    (FRAME_MIN..=FRAME_MAX)
        .contains(&frame)
        .then_some((2, frame))
}

/// El `LENGTH_STATUS` de un descriptor de transmisión de `len` bytes.
pub fn tx_length_status(len: usize) -> u32 {
    ((len as u32 & DESC_LEN_MASK) << DESC_LEN_SHIFT)
        | DESC_TX_QTAG
        | DESC_TX_APPEND_CRC
        | DESC_SOP
        | DESC_EOP
}

/// El driver.
pub struct Genet<R: Regs, D: Dma> {
    regs: R,
    dma: D,
    mac: [u8; 6],
    phy: u8,
    mode: Option<PhyMode>,
    rx_cons: u16,
    tx_prod: u16,
    link: Option<Link>,
}

impl<R: Regs, D: Dma> Genet<R, D> {
    /// Comprueba que sea una GENET v5 y que la memoria de DMA sirva. No toca
    /// el hardware: falta [`init`](Self::init).
    pub fn new(mut regs: R, dma: D, mac: [u8; 6], cfg: &Config) -> Result<Self, Error> {
        let major = (regs.read(SYS_REV_CTRL) >> 24) & 0xF;
        if major != VERSION_V5 {
            return Err(Error::Version(major));
        }
        if dma.size() < DMA_LEN {
            return Err(Error::DmaTooSmall);
        }
        match dma.phys().checked_add(DMA_LEN as u64) {
            Some(end) if end <= DMA_LIMIT => {}
            _ => return Err(Error::DmaUnreachable),
        }
        Ok(Genet {
            regs,
            dma,
            mac,
            phy: cfg.phy_addr,
            mode: cfg.phy_mode,
            rx_cons: 0,
            tx_prod: 0,
            link: None,
        })
    }

    /// La MAC que dejó el firmware en la UniMAC (si dejó una válida). Hay
    /// que leerla antes de [`init`](Self::init), que la reemplaza.
    pub fn firmware_mac(regs: &mut R) -> Option<[u8; 6]> {
        let [a, b, c, d] = regs.read(UMAC_MAC0).to_be_bytes();
        let [_, _, e, f] = regs.read(UMAC_MAC1).to_be_bytes();
        let mac = [a, b, c, d, e, f];
        valid_mac(&mac).then_some(mac)
    }

    /// La MAC en uso.
    pub fn mac(&self) -> [u8; 6] {
        self.mac
    }

    /// El enlace, si está arriba.
    pub fn link(&self) -> Option<Link> {
        self.link
    }

    /// Detiene lo que haya dejado andando el firmware, reinicia la MAC,
    /// arma las colas y arranca la autonegociación del PHY. Devuelve el
    /// identificador del PHY (registros 2 y 3). La MAC no recibe ni manda
    /// hasta que sube el enlace ([`poll_link`](Self::poll_link)).
    pub fn init(&mut self) -> Result<u32, Error> {
        self.stop()?;
        self.reset_umac();
        let r = &mut self.regs;
        r.write(SYS_PORT_CTRL, PORT_MODE_EXT_GPHY);
        // Dirección propia y filtro: difusión y la propia.
        let m = self.mac;
        r.write(UMAC_MAC0, u32::from_be_bytes([m[0], m[1], m[2], m[3]]));
        r.write(UMAC_MAC1, u32::from_be_bytes([0, 0, m[4], m[5]]));
        let filters = [[0xFF; 6], m];
        for (i, a) in filters.iter().enumerate() {
            let at = UMAC_MDF_ADDR + i * 8;
            r.write(at, u32::from_be_bytes([0, 0, a[0], a[1]]));
            r.write(at + 4, u32::from_be_bytes([a[2], a[3], a[4], a[5]]));
        }
        let n = filters.len() as u32;
        r.write(UMAC_MDF_CTRL, ((1 << n) - 1) << (MAX_MDF_FILTER - n));
        // Interrupciones: todas enmascaradas y borradas.
        for c in [INTRL2_0, INTRL2_1] {
            r.write(c + CPU_MASK_SET, u32::MAX);
            r.write(c + CPU_CLEAR, u32::MAX);
        }
        self.init_rings();
        // Solo avisa al recibir (cada buffer: `MBUF_DONE_THRESH` es 1).
        self.regs.write(INTRL2_0 + CPU_MASK_CLEAR, IRQ_RXDMA_MBDONE);
        // PHY: autonegociar.
        let id = (self.mdio_read(MII_PHYSID1)? as u32) << 16 | self.mdio_read(MII_PHYSID2)? as u32;
        let adv = self.mdio_read(MII_ADVERTISE)?;
        self.mdio_write(MII_ADVERTISE, (adv & !0x0DE0) | ADVERTISE_10_100)?;
        let c1000 = self.mdio_read(MII_CTRL1000)?;
        self.mdio_write(MII_CTRL1000, (c1000 & !0x0300) | ADVERTISE_1000FULL)?;
        let bmcr = self.mdio_read(MII_BMCR)?;
        self.mdio_write(MII_BMCR, bmcr | BMCR_ANENABLE | BMCR_ANRESTART)?;
        self.link = None;
        Ok(id)
    }

    /// Apaga la MAC y los dos DMA, y vacía la transmisión.
    fn stop(&mut self) -> Result<(), Error> {
        let r = &mut self.regs;
        let cmd = r.read(UMAC_CMD);
        r.write(UMAC_CMD, cmd & !(CMD_TX_EN | CMD_RX_EN));
        for d in [TDMA_REGS, RDMA_REGS] {
            r.write(d + DMA_CTRL, 0);
        }
        let mut stopped = false;
        for _ in 0..100 {
            stopped = [TDMA_REGS, RDMA_REGS]
                .iter()
                .all(|&d| r.read(d + DMA_STATUS) & DMA_DISABLED != 0);
            if stopped {
                break;
            }
            r.delay_us(10);
        }
        r.write(UMAC_TX_FLUSH, 1);
        r.delay_us(10);
        r.write(UMAC_TX_FLUSH, 0);
        if stopped {
            Ok(())
        } else {
            Err(Error::Stuck)
        }
    }

    /// Reinicia la UniMAC y los buffers de recepción (como U-Boot).
    fn reset_umac(&mut self) {
        let r = &mut self.regs;
        let f = r.read(SYS_RBUF_FLUSH_CTRL);
        r.write(SYS_RBUF_FLUSH_CTRL, f | 2);
        r.delay_us(10);
        r.write(SYS_RBUF_FLUSH_CTRL, f & !2);
        r.delay_us(10);
        r.write(SYS_RBUF_FLUSH_CTRL, 0);
        r.delay_us(10);
        r.write(UMAC_CMD, 0);
        r.write(UMAC_CMD, CMD_SW_RESET | CMD_LCL_LOOP_EN);
        r.delay_us(2);
        r.write(UMAC_CMD, 0);
        r.write(UMAC_MIB_CTRL, MIB_RESET_ALL);
        r.write(UMAC_MIB_CTRL, 0);
        r.write(UMAC_MAX_FRAME_LEN, 1536);
        let c = r.read(RBUF_CTRL);
        r.write(RBUF_CTRL, c | RBUF_ALIGN_2B);
        r.write(RBUF_TBUF_SIZE_CTRL, 1);
    }

    /// Arma las dos colas y las habilita.
    fn init_rings(&mut self) {
        let phys = self.dma.phys();
        let r = &mut self.regs;
        for (ring, dma, n) in [
            (RDMA_RING, RDMA_REGS, RX_DESCS),
            (TDMA_RING, TDMA_REGS, TX_DESCS),
        ] {
            r.write(dma + DMA_SCB_BURST_SIZE, 8);
            for off in [
                RING_START_ADDR,
                RING_START_ADDR_HI,
                RING_READ_PTR,
                RING_READ_PTR_HI,
                RING_WRITE_PTR,
                RING_WRITE_PTR_HI,
                RING_END_ADDR_HI,
                RING_CONS_INDEX_TX,
                RING_PROD_INDEX_TX,
            ] {
                r.write(ring + off, 0);
            }
            // Fin de la cola, en palabras de 32 bits.
            r.write(ring + RING_END_ADDR, (n * DESC_SIZE / 4 - 1) as u32);
            r.write(ring + RING_BUF_SIZE, (n as u32) << 16 | BUF_LEN as u32);
            r.write(ring + RING_MBUF_DONE_THRESH, 1);
            let flow = if ring == RDMA_RING {
                5 << 16 | (n as u32 >> 4)
            } else {
                0
            };
            r.write(ring + RING_FLOW, flow);
            r.write(dma + DMA_RING_CFG, DMA_RING16_CFG);
        }
        // Cada descriptor apunta a su buffer, para siempre.
        for i in 0..RX_DESCS {
            let d = RDMA_DESC + i * DESC_SIZE;
            let a = phys + (i * BUF_LEN) as u64;
            r.write(d + DESC_ADDR_LO, a as u32);
            r.write(d + DESC_ADDR_HI, (a >> 32) as u32);
            r.write(
                d + DESC_LENGTH_STATUS,
                (BUF_LEN as u32) << DESC_LEN_SHIFT | DESC_OWN,
            );
        }
        for i in 0..TX_DESCS {
            let d = TDMA_DESC + i * DESC_SIZE;
            let a = phys + ((RX_DESCS + i) * BUF_LEN) as u64;
            r.write(d + DESC_ADDR_LO, a as u32);
            r.write(d + DESC_ADDR_HI, (a >> 32) as u32);
            r.write(d + DESC_LENGTH_STATUS, 0);
        }
        self.rx_cons = 0;
        self.tx_prod = 0;
        for dma in [RDMA_REGS, TDMA_REGS] {
            r.write(dma + DMA_CTRL, DMA_RING16_BUF_EN | DMA_EN);
        }
    }

    /// Una operación de MDIO con el PHY; devuelve el registro de comando
    /// cuando terminó.
    fn mdio(&mut self, cmd: u32) -> Result<u32, Error> {
        let r = &mut self.regs;
        r.write(UMAC_MDIO_CMD, cmd);
        r.write(UMAC_MDIO_CMD, cmd | MDIO_START_BUSY);
        for _ in 0..MDIO_TRIES {
            let v = r.read(UMAC_MDIO_CMD);
            if v & MDIO_START_BUSY == 0 {
                return Ok(v);
            }
            r.delay_us(10);
        }
        Err(Error::Mdio)
    }

    fn mdio_addr(&self, reg: u8) -> u32 {
        (self.phy as u32 & 0x1F) << MDIO_PMD_SHIFT | (reg as u32 & 0x1F) << MDIO_REG_SHIFT
    }

    /// Lee el registro `reg` del PHY.
    pub fn mdio_read(&mut self, reg: u8) -> Result<u16, Error> {
        let v = self.mdio(MDIO_RD | self.mdio_addr(reg))?;
        if v & MDIO_READ_FAIL != 0 {
            return Err(Error::Mdio);
        }
        Ok(v as u16)
    }

    /// Escribe el registro `reg` del PHY.
    pub fn mdio_write(&mut self, reg: u8, val: u16) -> Result<(), Error> {
        self.mdio(MDIO_WR | self.mdio_addr(reg) | val as u32)
            .map(|_| ())
    }

    /// Consulta el PHY. Si el enlace cambió, reprograma la MAC y devuelve
    /// el estado nuevo (`Some(None)`: se cayó).
    pub fn poll_link(&mut self) -> Result<Option<Option<Link>>, Error> {
        // El bit de enlace se queda abajo hasta leerlo: la segunda lectura
        // es el estado actual.
        self.mdio_read(MII_BMSR)?;
        let bmsr = self.mdio_read(MII_BMSR)?;
        let up = bmsr & BMSR_LSTATUS != 0 && bmsr & BMSR_ANEGCOMPLETE != 0;
        let link = if up { Some(self.resolve()?) } else { None };
        if link == self.link {
            return Ok(None);
        }
        self.link = link;
        let r = &mut self.regs;
        let mut oob = r.read(EXT_RGMII_OOB_CTRL);
        let mut cmd = r.read(UMAC_CMD);
        match link {
            Some(l) => {
                oob &= !OOB_DISABLE;
                oob |= RGMII_LINK | RGMII_MODE_EN;
                if PhyMode::id_mode_dis(self.mode) {
                    oob |= ID_MODE_DIS;
                } else {
                    oob &= !ID_MODE_DIS;
                }
                let speed = match l.mbps {
                    1000 => SPEED_1000,
                    100 => SPEED_100,
                    _ => SPEED_10,
                };
                cmd &= !(CMD_SPEED_MASK | CMD_HD_EN | CMD_PROMISC);
                cmd |= speed << CMD_SPEED_SHIFT;
                if !l.full_duplex {
                    cmd |= CMD_HD_EN;
                }
                // No se anunció pausa: se ignoran las tramas de pausa.
                cmd |= CMD_RX_PAUSE_IGNORE | CMD_TX_PAUSE_IGNORE | CMD_TX_EN | CMD_RX_EN;
            }
            None => {
                oob &= !RGMII_LINK;
                cmd &= !(CMD_TX_EN | CMD_RX_EN);
            }
        }
        r.write(EXT_RGMII_OOB_CTRL, oob);
        r.write(UMAC_CMD, cmd);
        Ok(Some(link))
    }

    /// La velocidad que negociaron el PHY y el otro extremo.
    fn resolve(&mut self) -> Result<Link, Error> {
        let ctrl1000 = self.mdio_read(MII_CTRL1000)?;
        let stat1000 = self.mdio_read(MII_STAT1000)?;
        if ctrl1000 & ADVERTISE_1000FULL != 0 && stat1000 & LPA_1000FULL != 0 {
            return Ok(Link {
                mbps: 1000,
                full_duplex: true,
            });
        }
        let common = self.mdio_read(MII_ADVERTISE)? & self.mdio_read(MII_LPA)?;
        let (mbps, full_duplex) = if common & ADVERTISE_100FULL != 0 {
            (100, true)
        } else if common & ADVERTISE_100HALF != 0 {
            (100, false)
        } else if common & ADVERTISE_10FULL != 0 {
            (10, true)
        } else {
            (10, false)
        };
        Ok(Link { mbps, full_duplex })
    }

    /// Manda una trama (sin el FCS, que agrega la MAC). Las de menos de
    /// [`FRAME_PAD`] bytes se rellenan con ceros. No espera: si la cola
    /// está llena, devuelve [`Error::Busy`].
    pub fn transmit(&mut self, frame: &[u8]) -> Result<(), Error> {
        if !(FRAME_MIN..=FRAME_MAX).contains(&frame.len()) {
            return Err(Error::BadFrame);
        }
        let cons = (self.regs.read(TDMA_RING + TDMA_CONS_INDEX) & INDEX_MASK) as u16;
        match pending(self.tx_prod, cons, TX_DESCS) {
            None => return Err(Error::Ring),
            Some(n) if n == TX_DESCS => return Err(Error::Busy),
            Some(_) => {}
        }
        let i = slot(self.tx_prod, TX_DESCS);
        let off = (RX_DESCS + i) * BUF_LEN;
        self.dma.write(off, frame);
        let len = frame.len().max(FRAME_PAD);
        if frame.len() < FRAME_PAD {
            let zeros = [0u8; FRAME_PAD];
            self.dma
                .write(off + frame.len(), &zeros[..FRAME_PAD - frame.len()]);
        }
        let d = TDMA_DESC + i * DESC_SIZE;
        let a = self.dma.phys() + off as u64;
        self.regs.write(d + DESC_ADDR_LO, a as u32);
        self.regs.write(d + DESC_ADDR_HI, (a >> 32) as u32);
        self.regs
            .write(d + DESC_LENGTH_STATUS, tx_length_status(len));
        self.tx_prod = self.tx_prod.wrapping_add(1);
        self.regs
            .write(TDMA_RING + TDMA_PROD_INDEX, self.tx_prod as u32);
        Ok(())
    }

    /// Entrega a `f` las tramas recibidas (de a una, en el orden en que
    /// llegaron) y devuelve los buffers al hardware. Las tramas con error
    /// se descartan. Devuelve cuántas entregó.
    pub fn poll_rx(&mut self, mut f: impl FnMut(&[u8])) -> Result<usize, Error> {
        let prod = (self.regs.read(RDMA_RING + RDMA_PROD_INDEX) & INDEX_MASK) as u16;
        let n = pending(prod, self.rx_cons, RX_DESCS).ok_or(Error::Ring)?;
        let mut delivered = 0;
        let mut buf = [0u8; FRAME_MAX];
        for _ in 0..n {
            let i = slot(self.rx_cons, RX_DESCS);
            let ls = self
                .regs
                .read(RDMA_DESC + i * DESC_SIZE + DESC_LENGTH_STATUS);
            if let Some((start, len)) = rx_frame(ls) {
                let frame = &mut buf[..len];
                self.dma.read(i * BUF_LEN + start, frame);
                f(frame);
                delivered += 1;
            }
            self.rx_cons = self.rx_cons.wrapping_add(1);
            self.regs
                .write(RDMA_RING + RDMA_CONS_INDEX, self.rx_cons as u32);
        }
        Ok(delivered)
    }

    /// Lee y borra las interrupciones pendientes que no están enmascaradas;
    /// devuelve cuáles eran.
    pub fn ack_irq(&mut self) -> u32 {
        let r = &mut self.regs;
        let v = r.read(INTRL2_0 + CPU_STAT) & !r.read(INTRL2_0 + CPU_MASK_STATUS);
        r.write(INTRL2_0 + CPU_CLEAR, v);
        v
    }

    /// Los registros (para las pruebas).
    #[cfg(test)]
    pub(crate) fn regs(&mut self) -> &mut R {
        &mut self.regs
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Con cualquier `LENGTH_STATUS`, la trama que acepta `rx_frame` cae
    /// entera en su buffer y tiene el largo de una trama Ethernet.
    #[kani::proof]
    fn rx_frame_any() {
        let ls: u32 = kani::any();
        if let Some((start, len)) = rx_frame(ls) {
            assert!(start + len <= BUF_LEN);
            assert!((FRAME_MIN..=FRAME_MAX).contains(&len));
        }
    }

    /// Con cualquier par de índices, lo pendiente no pasa del tamaño de la
    /// cola y el descriptor cae en la cola; y avanzar el consumidor de a
    /// uno recorre descriptores dentro de la cola.
    #[kani::proof]
    #[kani::unwind(3)]
    fn ring_any() {
        let (prod, cons): (u16, u16) = (kani::any(), kani::any());
        for n in [RX_DESCS, TX_DESCS] {
            if let Some(k) = pending(prod, cons, n) {
                assert!(k <= n);
                if k > 0 {
                    let next = cons.wrapping_add(1);
                    assert!(pending(prod, next, n) == Some(k - 1));
                }
            }
            assert!(slot(cons, n) < n);
            // El buffer del descriptor cae en la memoria de DMA.
            assert!((RX_DESCS + slot(cons, TX_DESCS) + 1) * BUF_LEN <= DMA_LEN);
        }
    }

    /// Ninguna configuración de 11 bytes hace entrar en pánico a `decode`,
    /// y lo que acepta vuelve a codificarse igual.
    #[kani::proof]
    #[kani::unwind(12)]
    fn config_any() {
        let b: [u8; CONFIG_LEN] = kani::any();
        if let Some(c) = Config::decode(&b) {
            assert!(c.phy_addr < 32);
            assert!(Config::decode(&c.encode()) == Some(c));
        }
    }
}
