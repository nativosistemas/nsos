//! Pruebas del driver contra el modelo de la GENET (`sim`).

use crate::regs::*;
use crate::sim::{Shared, Sim, SimDma, SimRegs};
use crate::*;
use std::vec;
use std::vec::Vec;

const PHYS: u64 = 0x3000_0000;
const MAC: [u8; 6] = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
const CFG: Config = Config {
    mac: None,
    phy_addr: 1,
    phy_mode: Some(PhyMode::RgmiiRxid),
};

type Drv = Genet<SimRegs, SimDma>;

fn setup() -> (Drv, Shared) {
    let sim = Sim::new(PHYS, DMA_LEN);
    let mut g = Genet::new(SimRegs(sim.clone()), SimDma(sim.clone()), MAC, &CFG).unwrap();
    assert_eq!(g.init(), Ok(0x600d_84a2));
    (g, sim)
}

/// Con el enlace arriba a `mbps` (full duplex).
fn up(mbps: u16) -> (Drv, Shared) {
    let (mut g, sim) = setup();
    match mbps {
        1000 => sim.borrow_mut().set_link(true, 0x45e1, LPA_1000FULL),
        100 => sim.borrow_mut().set_link(true, 0x41e1, 0),
        _ => sim.borrow_mut().set_link(true, 0x4061, 0),
    }
    let link = Link {
        mbps,
        full_duplex: true,
    };
    assert_eq!(g.poll_link(), Ok(Some(Some(link))));
    (g, sim)
}

fn frame(dst: [u8; 6], len: usize, fill: u8) -> Vec<u8> {
    let mut f = vec![fill; len];
    f[..6].copy_from_slice(&dst);
    f[6..12].copy_from_slice(&[0x02, 0, 0, 0, 0, 9]);
    f[12..14].copy_from_slice(&[0x08, 0x00]);
    f
}

fn rx(g: &mut Drv) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    g.poll_rx(|f| out.push(f.to_vec())).unwrap();
    out
}

#[test]
fn rejects_other_versions_and_bad_dma() {
    let sim = Sim::new(PHYS, DMA_LEN);
    sim.borrow_mut().regs.insert(SYS_REV_CTRL, 0x0500_0000);
    let e = Genet::new(SimRegs(sim.clone()), SimDma(sim.clone()), MAC, &CFG).err();
    assert_eq!(e, Some(Error::Version(5)));
    let sim = Sim::new(PHYS, DMA_LEN - 1);
    let e = Genet::new(SimRegs(sim.clone()), SimDma(sim.clone()), MAC, &CFG).err();
    assert_eq!(e, Some(Error::DmaTooSmall));
    // El DMA de la GENET no ve más allá de 0xfc000000.
    let sim = Sim::new(DMA_LIMIT - DMA_LEN as u64 + 4096, DMA_LEN);
    let e = Genet::new(SimRegs(sim.clone()), SimDma(sim.clone()), MAC, &CFG).err();
    assert_eq!(e, Some(Error::DmaUnreachable));
    let sim = Sim::new(u64::MAX - 10, DMA_LEN);
    let e = Genet::new(SimRegs(sim.clone()), SimDma(sim.clone()), MAC, &CFG).err();
    assert_eq!(e, Some(Error::DmaUnreachable));
    let sim = Sim::new(DMA_LIMIT - DMA_LEN as u64, DMA_LEN);
    assert!(Genet::new(SimRegs(sim.clone()), SimDma(sim), MAC, &CFG).is_ok());
}

#[test]
fn init_programs_the_mac() {
    let (mut g, sim) = setup();
    let s = sim.borrow();
    // Detuvo lo que dejó andando el firmware y no habilita la MAC hasta
    // que suba el enlace.
    assert_eq!(s.get(UMAC_CMD) & (CMD_TX_EN | CMD_RX_EN), 0);
    assert_eq!(s.get(SYS_PORT_CTRL), PORT_MODE_EXT_GPHY);
    assert_eq!(s.get(UMAC_MAC0), 0x0211_2233);
    assert_eq!(s.get(UMAC_MAC1), 0x4455);
    assert_eq!(s.get(UMAC_MDF_CTRL), 0x18000);
    assert_ne!(s.get(RBUF_CTRL) & RBUF_ALIGN_2B, 0);
    assert_eq!(s.get(RDMA_RING + RING_BUF_SIZE), (32 << 16) | 2048);
    assert_eq!(s.get(RDMA_RING + RING_END_ADDR), 95);
    assert_eq!(s.get(TDMA_RING + RING_END_ADDR), 47);
    assert_eq!(s.get(RDMA_REGS + DMA_CTRL), (1 << 17) | 1);
    assert_eq!(s.get(TDMA_REGS + DMA_CTRL), (1 << 17) | 1);
    // Los buffers de recepción, en orden y dentro de la memoria.
    for i in 0..RX_DESCS {
        let d = RDMA_DESC + i * DESC_SIZE;
        assert_eq!(s.get(d + DESC_ADDR_LO) as u64, PHYS + (i * BUF_LEN) as u64);
        assert_eq!(s.get(d + DESC_ADDR_HI), 0);
    }
    // Solo la interrupción de recepción, nada pendiente.
    assert_eq!(s.get(INTRL2_0 + CPU_MASK_STATUS), !IRQ_RXDMA_MBDONE);
    assert_eq!(s.get(INTRL2_1 + CPU_MASK_STATUS), u32::MAX);
    assert!(!s.irq());
    // El PHY anuncia 10/100 y 1000 full duplex, sin pausa, y negocia.
    assert_eq!(s.phy[MII_ADVERTISE as usize], 0x01e1);
    assert_eq!(s.phy[MII_CTRL1000 as usize], 0x0200);
    assert_ne!(s.phy[MII_BMCR as usize] & BMCR_ANENABLE, 0);
    drop(s);
    // Sin enlace, nada cambia.
    assert_eq!(g.poll_link(), Ok(None));
    assert_eq!(g.link(), None);
}

#[test]
fn firmware_mac() {
    let sim = Sim::new(PHYS, DMA_LEN);
    let mut r = SimRegs(sim.clone());
    assert_eq!(
        Drv::firmware_mac(&mut r),
        Some([0xdc, 0xa6, 0x32, 0x01, 0x02, 0x03])
    );
    sim.borrow_mut().regs.insert(UMAC_MAC0, 0);
    sim.borrow_mut().regs.insert(UMAC_MAC1, 0);
    assert_eq!(Drv::firmware_mac(&mut r), None);
    // Una dirección de grupo no sirve.
    sim.borrow_mut().regs.insert(UMAC_MAC0, 0x0100_0000);
    assert_eq!(Drv::firmware_mac(&mut r), None);
}

#[test]
fn link_speeds() {
    for mbps in [10, 100, 1000] {
        let (_, sim) = up(mbps);
        let s = sim.borrow();
        let cmd = s.get(UMAC_CMD);
        let speed = match mbps {
            1000 => SPEED_1000,
            100 => SPEED_100,
            _ => SPEED_10,
        };
        assert_eq!((cmd & CMD_SPEED_MASK) >> CMD_SPEED_SHIFT, speed);
        assert_eq!(cmd & (CMD_TX_EN | CMD_RX_EN), CMD_TX_EN | CMD_RX_EN);
        assert_eq!(cmd & (CMD_HD_EN | CMD_PROMISC), 0);
        let oob = s.get(EXT_RGMII_OOB_CTRL);
        assert_eq!(oob & OOB_DISABLE, 0);
        // `rgmii-rxid`: la MAC no agrega el retardo de transmisión.
        let want = RGMII_LINK | RGMII_MODE_EN | ID_MODE_DIS;
        assert_eq!(oob & want, want);
    }
}

#[test]
fn half_duplex_and_link_down() {
    let (mut g, sim) = setup();
    // El otro extremo solo hace 100 semi duplex.
    sim.borrow_mut().set_link(true, 0x4081, 0);
    let l = Link {
        mbps: 100,
        full_duplex: false,
    };
    assert_eq!(g.poll_link(), Ok(Some(Some(l))));
    assert_ne!(sim.borrow().get(UMAC_CMD) & CMD_HD_EN, 0);
    assert_eq!(g.poll_link(), Ok(None));
    sim.borrow_mut().set_link(false, 0, 0);
    assert_eq!(g.poll_link(), Ok(Some(None)));
    let s = sim.borrow();
    assert_eq!(s.get(UMAC_CMD) & (CMD_TX_EN | CMD_RX_EN), 0);
    assert_eq!(s.get(EXT_RGMII_OOB_CTRL) & RGMII_LINK, 0);
}

#[test]
fn rgmii_id_keeps_mac_delay() {
    let sim = Sim::new(PHYS, DMA_LEN);
    let cfg = Config {
        phy_mode: Some(PhyMode::RgmiiId),
        ..CFG
    };
    let mut g = Genet::new(SimRegs(sim.clone()), SimDma(sim.clone()), MAC, &cfg).unwrap();
    g.init().unwrap();
    sim.borrow_mut().set_link(true, 0x41e1, 0);
    g.poll_link().unwrap();
    assert_eq!(sim.borrow().get(EXT_RGMII_OOB_CTRL) & ID_MODE_DIS, 0);
}

#[test]
fn transmit_pads_and_wraps() {
    let (mut g, sim) = up(1000);
    // Más tramas que descriptores: el índice da la vuelta a la cola.
    let mut want = Vec::new();
    for i in 0..(3 * TX_DESCS + 5) {
        let len = [14, 59, 60, 61, 1514][i % 5];
        let f = frame([0xff; 6], len, i as u8);
        g.transmit(&f).unwrap();
        let mut padded = f.clone();
        padded.resize(len.max(FRAME_PAD), 0);
        want.push(padded);
    }
    assert_eq!(sim.borrow().sent, want);
    assert_eq!(g.transmit(&[0; 13]), Err(Error::BadFrame));
    assert_eq!(g.transmit(&[0; 1515]), Err(Error::BadFrame));
}

#[test]
fn transmit_full_ring_and_bogus_index() {
    let (mut g, sim) = setup();
    // Sin enlace la MAC no manda: la cola se llena.
    for _ in 0..TX_DESCS {
        g.transmit(&frame([0xff; 6], 60, 0)).unwrap();
    }
    assert_eq!(g.transmit(&frame([0xff; 6], 60, 0)), Err(Error::Busy));
    assert!(sim.borrow().sent.is_empty());
    // Un consumidor imposible (más adelante que el productor) no se sigue.
    g.regs().write(TDMA_RING + TDMA_CONS_INDEX, 0x8000);
    assert_eq!(g.transmit(&frame([0xff; 6], 60, 0)), Err(Error::Ring));
}

#[test]
fn receive_filters_and_strips_padding() {
    let (mut g, sim) = up(100);
    let mine = frame(MAC, 100, 1);
    let bcast = frame([0xff; 6], 342, 2);
    let other = frame([0x02, 0, 0, 0, 0, 7], 80, 3);
    let mcast = frame([0x01, 0, 0x5e, 0, 0, 1], 80, 4);
    for f in [&mine, &other, &bcast, &mcast] {
        sim.borrow_mut().receive(f);
    }
    assert_eq!(sim.borrow().dropped, 2);
    assert!(sim.borrow().irq());
    assert_eq!(g.ack_irq(), IRQ_RXDMA_MBDONE);
    assert!(!sim.borrow().irq());
    assert_eq!(rx(&mut g), vec![mine, bcast]);
    assert_eq!(rx(&mut g), Vec::<Vec<u8>>::new());
    assert_eq!(sim.borrow().get(RDMA_RING + RDMA_CONS_INDEX), 2);
}

#[test]
fn receive_many_wraps_ring() {
    let (mut g, sim) = up(1000);
    let mut n = 0u32;
    for round in 0..(70_000 / RX_DESCS) {
        // Llena la cola entera; la que sobra se descarta.
        let batch: Vec<_> = (0..=RX_DESCS)
            .map(|i| frame(MAC, 60 + (round + i) % 1400, i as u8))
            .collect();
        for f in &batch {
            sim.borrow_mut().receive(f);
        }
        assert_eq!(rx(&mut g), batch[..RX_DESCS].to_vec());
        n += RX_DESCS as u32;
    }
    // Los índices de 16 bits dieron la vuelta.
    assert!(n > 0x1_0000);
    assert_eq!(sim.borrow().get(RDMA_RING + RDMA_CONS_INDEX), n & 0xffff);
}

#[test]
fn receive_drops_bad_descriptors() {
    let (mut g, sim) = up(1000);
    let good = frame(MAC, 64, 9);
    {
        let mut s = sim.borrow_mut();
        s.receive_raw(&good, DESC_SOP | DESC_EOP | DESC_RX_CRC_ERROR);
        s.receive_raw(&good, DESC_SOP); // sin el final
        s.receive_raw(&good[..12], DESC_SOP | DESC_EOP); // muy corta
        s.receive_raw(&good, DESC_SOP | DESC_EOP | DESC_RX_OV);
        s.receive_raw(&good, DESC_SOP | DESC_EOP);
    }
    assert_eq!(g.poll_rx(|_| {}), Ok(1));
    // Un largo mayor que el buffer: no se copia de más.
    sim.borrow_mut().receive_raw(&good, DESC_SOP | DESC_EOP);
    let d = RDMA_DESC + 5 * DESC_SIZE;
    g.regs()
        .write(d + DESC_LENGTH_STATUS, (0xfff << 16) | DESC_SOP | DESC_EOP);
    assert_eq!(rx(&mut g), Vec::<Vec<u8>>::new());
    // Un productor imposible: error, sin leer descriptores.
    g.regs().write(RDMA_RING + RDMA_PROD_INDEX, 0x1234);
    assert_eq!(g.poll_rx(|_| panic!()), Err(Error::Ring));
}

#[test]
fn reinit_after_traffic() {
    let (mut g, sim) = up(1000);
    for _ in 0..5 {
        sim.borrow_mut().receive(&frame(MAC, 60, 0));
        g.transmit(&frame([0xff; 6], 60, 0)).unwrap();
    }
    // Reiniciar (lo que hace la cell después de un error) vuelve a cero.
    g.init().unwrap();
    assert_eq!(sim.borrow().get(RDMA_RING + RDMA_CONS_INDEX), 0);
    sim.borrow_mut().set_link(true, 0x41e1, LPA_1000FULL);
    assert!(g.poll_link().unwrap().is_some());
    // El modelo no reinicia sus índices de recepción: el driver los puso
    // en cero y la recepción sigue desde ahí.
    sim.borrow_mut().regs.insert(RDMA_RING + RDMA_PROD_INDEX, 0);
    sim.borrow_mut().receive(&frame(MAC, 70, 5));
    assert_eq!(rx(&mut g), vec![frame(MAC, 70, 5)]);
}

#[test]
fn stuck_dma_and_missing_phy() {
    let sim = Sim::new(PHYS, DMA_LEN);
    sim.borrow_mut().stuck = true;
    let mut g = Genet::new(SimRegs(sim.clone()), SimDma(sim.clone()), MAC, &CFG).unwrap();
    assert_eq!(g.init(), Err(Error::Stuck));
    let sim = Sim::new(PHYS, DMA_LEN);
    sim.borrow_mut().phy_addr = 4;
    let mut g = Genet::new(SimRegs(sim.clone()), SimDma(sim.clone()), MAC, &CFG).unwrap();
    assert_eq!(g.init(), Err(Error::Mdio));
}

#[test]
fn config_roundtrip() {
    let c = Config {
        mac: Some([0xdc, 0xa6, 0x32, 1, 2, 3]),
        phy_addr: 1,
        phy_mode: Some(PhyMode::RgmiiRxid),
    };
    assert_eq!(Config::decode(&c.encode()), Some(c));
    assert_eq!(Config::decode(&CFG.encode()), Some(CFG));
    let mut b = c.encode();
    b[0] = b'X';
    assert_eq!(Config::decode(&b), None);
    let mut b = c.encode();
    b[9] = 32;
    assert_eq!(Config::decode(&b), None);
    let mut b = c.encode();
    b[10] = 9;
    assert_eq!(Config::decode(&b), None);
    assert_eq!(Config::decode(&c.encode()[..10]), None);
}

#[test]
fn helpers() {
    assert_eq!(pending(5, 3, 32), Some(2));
    assert_eq!(pending(1, 0xffff, 32), Some(2));
    assert_eq!(pending(3, 5, 32), None);
    assert_eq!(slot(0xffff, 32), 31);
    assert_eq!(rx_frame((62 << 16) | DESC_SOP | DESC_EOP), Some((2, 60)));
    assert_eq!(rx_frame((16 << 16) | DESC_SOP | DESC_EOP), Some((2, 14)));
    assert_eq!(rx_frame((15 << 16) | DESC_SOP | DESC_EOP), None);
    assert_eq!(rx_frame((1517 << 16) | DESC_SOP | DESC_EOP), None);
    assert_eq!(tx_length_status(60) >> 16, 60);
}
