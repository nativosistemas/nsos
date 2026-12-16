//! Un modelo de la GENET v5 en memoria, para probar el driver en el host
//! (QEMU no emula la GENET). Hace lo que el driver usa, como lo describen
//! los drivers de Linux, U-Boot y NetBSD: registros, MDIO con un PHY,
//! la cola de transmisión (captura las tramas cuando avanza el productor)
//! y la de recepción (escribe las tramas inyectadas en los buffers, con el
//! filtro de destino), y las interrupciones. No modela tiempos.

use crate::regs::*;
use crate::{Dma, Regs};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::vec;
use std::vec::Vec;

pub struct Sim {
    pub regs: BTreeMap<usize, u32>,
    /// La RAM que ve el DMA, desde `phys`.
    pub mem: Vec<u8>,
    pub phys: u64,
    /// Registros del PHY, en la dirección `phy_addr`.
    pub phy: [u16; 32],
    pub phy_addr: u8,
    /// Tramas que salieron por el cable (con el relleno, sin FCS).
    pub sent: Vec<Vec<u8>>,
    /// Tramas que llegaron pero el filtro o la cola llena descartaron.
    pub dropped: usize,
    /// El DMA no se detiene nunca (para probar el error).
    pub stuck: bool,
    /// Microsegundos esperados.
    pub waited: u64,
}

pub type Shared = Rc<RefCell<Sim>>;

impl Sim {
    pub fn new(phys: u64, len: usize) -> Shared {
        let mut regs = BTreeMap::new();
        regs.insert(SYS_REV_CTRL, 0x0600_0000);
        // Lo que deja el firmware: una MAC y el DMA andando.
        regs.insert(UMAC_MAC0, 0xdca6_3201);
        regs.insert(UMAC_MAC1, 0x0000_0203);
        regs.insert(UMAC_CMD, CMD_TX_EN | CMD_RX_EN);
        regs.insert(RDMA_REGS + DMA_CTRL, DMA_EN | DMA_RING16_BUF_EN);
        regs.insert(TDMA_REGS + DMA_CTRL, DMA_EN | DMA_RING16_BUF_EN);
        regs.insert(INTRL2_0 + CPU_MASK_STATUS, 0);
        let mut phy = [0u16; 32];
        phy[MII_PHYSID1 as usize] = 0x600d;
        phy[MII_PHYSID2 as usize] = 0x84a2;
        phy[MII_BMSR as usize] = 0x7949;
        phy[MII_ADVERTISE as usize] = 0x0de1;
        phy[MII_CTRL1000 as usize] = 0x0300;
        Rc::new(RefCell::new(Sim {
            regs,
            mem: vec![0; len],
            phys,
            phy,
            phy_addr: 1,
            sent: Vec::new(),
            dropped: 0,
            stuck: false,
            waited: 0,
        }))
    }

    pub fn get(&self, off: usize) -> u32 {
        self.regs.get(&off).copied().unwrap_or(0)
    }

    fn set(&mut self, off: usize, v: u32) {
        self.regs.insert(off, v);
    }

    /// El otro extremo del cable: enlace arriba o abajo, con lo que anuncia.
    pub fn set_link(&mut self, up: bool, lpa: u16, stat1000: u16) {
        let b = &mut self.phy[MII_BMSR as usize];
        if up {
            *b |= BMSR_LSTATUS | BMSR_ANEGCOMPLETE;
        } else {
            *b &= !(BMSR_LSTATUS | BMSR_ANEGCOMPLETE);
        }
        self.phy[MII_LPA as usize] = lpa;
        self.phy[MII_STAT1000 as usize] = stat1000;
    }

    fn mdio(&mut self, cmd: u32) -> u32 {
        let pmd = (cmd >> MDIO_PMD_SHIFT) & 0x1F;
        let reg = ((cmd >> MDIO_REG_SHIFT) & 0x1F) as usize;
        let op = cmd & (3 << 26);
        let mut out = cmd & !MDIO_START_BUSY & !0xFFFF;
        if pmd != self.phy_addr as u32 {
            return out | MDIO_READ_FAIL | 0xFFFF;
        }
        if op == MDIO_RD {
            out |= self.phy[reg] as u32;
        } else if op == MDIO_WR {
            let mut v = cmd as u16;
            if reg == MII_BMCR as usize {
                v &= !BMCR_ANRESTART; // se borra solo
            }
            self.phy[reg] = v;
        }
        out
    }

    fn ring_size(&self, ring: usize) -> usize {
        (self.get(ring + RING_BUF_SIZE) >> 16) as usize
    }

    fn running(&self, dma: usize, cmd_bit: u32) -> bool {
        self.get(UMAC_CMD) & cmd_bit != 0
            && self.get(dma + DMA_CTRL) & (DMA_EN | DMA_RING16_BUF_EN) == DMA_EN | DMA_RING16_BUF_EN
    }

    fn mem_at(&self, addr: u64, len: usize) -> Option<std::ops::Range<usize>> {
        let start = usize::try_from(addr.checked_sub(self.phys)?).ok()?;
        let end = start.checked_add(len)?;
        (end <= self.mem.len()).then_some(start..end)
    }

    /// El driver avanzó el productor de transmisión: salen las tramas.
    fn transmit(&mut self, prod: u32) {
        if !self.running(TDMA_REGS, CMD_TX_EN) {
            return;
        }
        let n = self.ring_size(TDMA_RING);
        let mut cons = self.get(TDMA_RING + TDMA_CONS_INDEX) as u16;
        while cons != prod as u16 {
            let d = TDMA_DESC + (cons as usize % n) * DESC_SIZE;
            let ls = self.get(d + DESC_LENGTH_STATUS);
            let addr =
                self.get(d + DESC_ADDR_LO) as u64 | (self.get(d + DESC_ADDR_HI) as u64) << 32;
            let len = ((ls >> DESC_LEN_SHIFT) & DESC_LEN_MASK) as usize;
            assert_eq!(ls & (DESC_SOP | DESC_EOP), DESC_SOP | DESC_EOP);
            assert_ne!(ls & DESC_TX_APPEND_CRC, 0);
            let r = self.mem_at(addr, len).expect("DMA fuera de la memoria");
            let frame = self.mem[r].to_vec();
            self.sent.push(frame);
            cons = cons.wrapping_add(1);
        }
        self.set(TDMA_RING + TDMA_CONS_INDEX, cons as u32);
    }

    /// Llega una trama por el cable (sin FCS).
    pub fn receive(&mut self, frame: &[u8]) {
        let dst: [u8; 6] = frame[..6].try_into().unwrap();
        if !self.accepts(&dst) {
            self.dropped += 1;
            return;
        }
        self.receive_raw(frame, DESC_SOP | DESC_EOP);
    }

    /// Escribe `frame` en el próximo buffer de recepción con los bits de
    /// estado `status`, sin filtrar.
    pub fn receive_raw(&mut self, frame: &[u8], status: u32) {
        if !self.running(RDMA_REGS, CMD_RX_EN) {
            self.dropped += 1;
            return;
        }
        let n = self.ring_size(RDMA_RING);
        let prod = self.get(RDMA_RING + RDMA_PROD_INDEX) as u16;
        let cons = self.get(RDMA_RING + RDMA_CONS_INDEX) as u16;
        if prod.wrapping_sub(cons) as usize >= n {
            self.dropped += 1;
            return;
        }
        let d = RDMA_DESC + (prod as usize % n) * DESC_SIZE;
        let addr = self.get(d + DESC_ADDR_LO) as u64 | (self.get(d + DESC_ADDR_HI) as u64) << 32;
        let len = (frame.len() + 2).min(BUF_LEN_SIM);
        let r = self.mem_at(addr, len).expect("DMA fuera de la memoria");
        let pad = if self.get(RBUF_CTRL) & RBUF_ALIGN_2B != 0 {
            2
        } else {
            0
        };
        let mut data = vec![0u8; pad];
        data.extend_from_slice(frame);
        data.truncate(len);
        self.mem[r.start..r.start + data.len()].copy_from_slice(&data);
        self.set(
            d + DESC_LENGTH_STATUS,
            ((data.len() as u32 & DESC_LEN_MASK) << DESC_LEN_SHIFT) | status,
        );
        self.set(RDMA_RING + RDMA_PROD_INDEX, prod.wrapping_add(1) as u32);
        let stat = self.get(INTRL2_0 + CPU_STAT);
        self.set(INTRL2_0 + CPU_STAT, stat | IRQ_RXDMA_MBDONE);
    }

    /// Si el filtro de destino (o el modo promiscuo) deja pasar `dst`.
    fn accepts(&self, dst: &[u8; 6]) -> bool {
        if self.get(UMAC_CMD) & CMD_PROMISC != 0 {
            return true;
        }
        let ctrl = self.get(UMAC_MDF_CTRL);
        (0..MAX_MDF_FILTER as usize).any(|i| {
            let on = ctrl & (1 << (MAX_MDF_FILTER as usize - 1 - i)) != 0;
            let a = self.get(UMAC_MDF_ADDR + i * 8).to_be_bytes();
            let b = self.get(UMAC_MDF_ADDR + i * 8 + 4).to_be_bytes();
            on && [a[2], a[3], b[0], b[1], b[2], b[3]] == *dst
        })
    }

    /// La interrupción de la GENET (la línea de la cola por defecto).
    pub fn irq(&self) -> bool {
        self.get(INTRL2_0 + CPU_STAT) & !self.get(INTRL2_0 + CPU_MASK_STATUS) != 0
    }
}

/// El tamaño de buffer que programa el driver (el modelo lo usa para no
/// escribir afuera).
const BUF_LEN_SIM: usize = crate::BUF_LEN;

pub struct SimRegs(pub Shared);
pub struct SimDma(pub Shared);

impl Regs for SimRegs {
    fn read(&mut self, off: usize) -> u32 {
        assert!(off.is_multiple_of(4) && off < 0x1_0000, "registro {off:#x}");
        let s = self.0.borrow();
        match off {
            o if o == TDMA_REGS + DMA_STATUS || o == RDMA_REGS + DMA_STATUS => {
                let dma = o - DMA_STATUS;
                let on = s.get(dma + DMA_CTRL) & DMA_EN != 0;
                (s.stuck || on) as u32 ^ DMA_DISABLED
            }
            _ => s.get(off),
        }
    }

    fn write(&mut self, off: usize, val: u32) {
        assert!(off.is_multiple_of(4) && off < 0x1_0000, "registro {off:#x}");
        let mut s = self.0.borrow_mut();
        match off {
            UMAC_MDIO_CMD if val & MDIO_START_BUSY != 0 => {
                let v = s.mdio(val);
                s.set(off, v);
            }
            o if o == TDMA_RING + TDMA_PROD_INDEX => {
                s.set(off, val);
                s.transmit(val);
            }
            o if o == INTRL2_0 + CPU_CLEAR || o == INTRL2_1 + CPU_CLEAR => {
                let st = o - CPU_CLEAR + CPU_STAT;
                let v = s.get(st) & !val;
                s.set(st, v);
            }
            o if o == INTRL2_0 + CPU_MASK_SET || o == INTRL2_1 + CPU_MASK_SET => {
                let m = o - CPU_MASK_SET + CPU_MASK_STATUS;
                let v = s.get(m) | val;
                s.set(m, v);
            }
            o if o == INTRL2_0 + CPU_MASK_CLEAR || o == INTRL2_1 + CPU_MASK_CLEAR => {
                let m = o - CPU_MASK_CLEAR + CPU_MASK_STATUS;
                let v = s.get(m) & !val;
                s.set(m, v);
            }
            _ => s.set(off, val),
        }
    }

    fn delay_us(&mut self, us: u32) {
        self.0.borrow_mut().waited += us as u64;
    }
}

impl Dma for SimDma {
    fn phys(&self) -> u64 {
        self.0.borrow().phys
    }

    fn size(&self) -> usize {
        self.0.borrow().mem.len()
    }

    fn read(&self, off: usize, buf: &mut [u8]) {
        buf.copy_from_slice(&self.0.borrow().mem[off..off + buf.len()]);
    }

    fn write(&mut self, off: usize, data: &[u8]) {
        self.0.borrow_mut().mem[off..off + data.len()].copy_from_slice(data);
    }
}
