//! Mapa de registros de la GENET v5 (desplazamientos desde el principio de
//! sus 64 KiB). Sale de los drivers de Linux (`bcmgenet.h`), U-Boot y
//! NetBSD; acá están solo los que usa el driver.

// Bloque SYS.
pub const SYS_REV_CTRL: usize = 0x0000;
pub const SYS_PORT_CTRL: usize = 0x0004;
pub const SYS_RBUF_FLUSH_CTRL: usize = 0x0008;
/// `SYS_PORT_CTRL`: PHY externo (por RGMII).
pub const PORT_MODE_EXT_GPHY: u32 = 3;

// Bloque EXT.
pub const EXT_RGMII_OOB_CTRL: usize = 0x008C;
pub const RGMII_LINK: u32 = 1 << 4;
pub const OOB_DISABLE: u32 = 1 << 5;
pub const RGMII_MODE_EN: u32 = 1 << 6;
pub const ID_MODE_DIS: u32 = 1 << 16;

// Controladores de interrupciones (dos: el 0 tiene la cola por defecto).
pub const INTRL2_0: usize = 0x0200;
pub const INTRL2_1: usize = 0x0240;
pub const CPU_STAT: usize = 0x00;
pub const CPU_CLEAR: usize = 0x08;
pub const CPU_MASK_STATUS: usize = 0x0C;
pub const CPU_MASK_SET: usize = 0x10;
pub const CPU_MASK_CLEAR: usize = 0x14;
/// Terminó de llenar `MBUF_DONE_THRESH` buffers de recepción.
pub const IRQ_RXDMA_MBDONE: u32 = 1 << 13;
pub const IRQ_RXDMA_PDONE: u32 = 1 << 14;
pub const IRQ_RXDMA_BDONE: u32 = 1 << 15;
pub const IRQ_TXDMA_MBDONE: u32 = 1 << 16;

// Bloque RBUF.
pub const RBUF_CTRL: usize = 0x0300;
/// Dos bytes de relleno antes de cada trama recibida (alinea la cabecera
/// IP a 4 bytes).
pub const RBUF_ALIGN_2B: u32 = 1 << 1;
pub const RBUF_TBUF_SIZE_CTRL: usize = 0x03B4;

// UniMAC.
pub const UMAC_CMD: usize = 0x0808;
pub const UMAC_MAC0: usize = 0x080C;
pub const UMAC_MAC1: usize = 0x0810;
pub const UMAC_MAX_FRAME_LEN: usize = 0x0814;
pub const UMAC_TX_FLUSH: usize = 0x0B34;
pub const UMAC_MIB_CTRL: usize = 0x0D80;
pub const UMAC_MDIO_CMD: usize = 0x0E14;
pub const UMAC_MDF_CTRL: usize = 0x0E50;
pub const UMAC_MDF_ADDR: usize = 0x0E54;

// `UMAC_CMD`.
pub const CMD_TX_EN: u32 = 1 << 0;
pub const CMD_RX_EN: u32 = 1 << 1;
pub const CMD_SPEED_SHIFT: u32 = 2;
pub const CMD_SPEED_MASK: u32 = 3 << CMD_SPEED_SHIFT;
pub const CMD_PROMISC: u32 = 1 << 4;
pub const CMD_RX_PAUSE_IGNORE: u32 = 1 << 8;
pub const CMD_HD_EN: u32 = 1 << 10;
pub const CMD_SW_RESET: u32 = 1 << 13;
pub const CMD_LCL_LOOP_EN: u32 = 1 << 15;
pub const CMD_TX_PAUSE_IGNORE: u32 = 1 << 28;
pub const SPEED_10: u32 = 0;
pub const SPEED_100: u32 = 1;
pub const SPEED_1000: u32 = 2;

// `UMAC_MIB_CTRL`: poner a cero los contadores.
pub const MIB_RESET_ALL: u32 = 0b111;

// `UMAC_MDIO_CMD`.
pub const MDIO_START_BUSY: u32 = 1 << 29;
pub const MDIO_READ_FAIL: u32 = 1 << 28;
pub const MDIO_RD: u32 = 2 << 26;
pub const MDIO_WR: u32 = 1 << 26;
pub const MDIO_PMD_SHIFT: u32 = 21;
pub const MDIO_REG_SHIFT: u32 = 16;

/// Entradas del filtro de direcciones de destino (MDF).
pub const MAX_MDF_FILTER: u32 = 17;

// DMA. Los descriptores viven en el espacio de registros (no en RAM): 256
// de recepción y 256 de transmisión, de 12 bytes. El driver usa la cola
// 16 (la de por defecto) con los primeros de cada tabla.
pub const RDMA_DESC: usize = 0x2000;
pub const TDMA_DESC: usize = 0x4000;
pub const DESC_SIZE: usize = 12;
pub const DESC_LENGTH_STATUS: usize = 0x00;
pub const DESC_ADDR_LO: usize = 0x04;
pub const DESC_ADDR_HI: usize = 0x08;
/// Registros de la cola 16.
pub const RDMA_RING: usize = 0x3000;
pub const TDMA_RING: usize = 0x5000;
/// Registros generales de cada DMA (después de las 17 colas).
pub const RDMA_REGS: usize = 0x3040;
pub const TDMA_REGS: usize = 0x5040;

// Registros de una cola (desde `RDMA_RING` o `TDMA_RING`).
pub const RING_READ_PTR: usize = 0x00; // RDMA_WRITE_PTR en recepción
pub const RING_READ_PTR_HI: usize = 0x04;
pub const RING_CONS_INDEX_TX: usize = 0x08; // RDMA_PROD_INDEX en recepción
pub const RING_PROD_INDEX_TX: usize = 0x0C; // RDMA_CONS_INDEX en recepción
pub const RING_BUF_SIZE: usize = 0x10;
pub const RING_START_ADDR: usize = 0x14;
pub const RING_START_ADDR_HI: usize = 0x18;
pub const RING_END_ADDR: usize = 0x1C;
pub const RING_END_ADDR_HI: usize = 0x20;
pub const RING_MBUF_DONE_THRESH: usize = 0x24;
pub const RING_FLOW: usize = 0x28; // TDMA_FLOW_PERIOD / RDMA_XON_XOFF_THRESH
pub const RING_WRITE_PTR: usize = 0x2C; // RDMA_READ_PTR en recepción
pub const RING_WRITE_PTR_HI: usize = 0x30;
/// En recepción, los nombres de los índices se invierten: el hardware
/// produce y el driver consume.
pub const RDMA_PROD_INDEX: usize = RING_CONS_INDEX_TX;
pub const RDMA_CONS_INDEX: usize = RING_PROD_INDEX_TX;
pub const TDMA_CONS_INDEX: usize = RING_CONS_INDEX_TX;
pub const TDMA_PROD_INDEX: usize = RING_PROD_INDEX_TX;

// Registros generales de un DMA (desde `RDMA_REGS` o `TDMA_REGS`).
pub const DMA_RING_CFG: usize = 0x00;
pub const DMA_CTRL: usize = 0x04;
pub const DMA_STATUS: usize = 0x08;
pub const DMA_SCB_BURST_SIZE: usize = 0x0C;
pub const DMA_EN: u32 = 1 << 0;
pub const DMA_DISABLED: u32 = 1 << 0;
/// Cola 16: su bit en `DMA_RING_CFG` y su habilitación en `DMA_CTRL`.
pub const RING16: u32 = 16;
pub const DMA_RING16_CFG: u32 = 1 << RING16;
pub const DMA_RING16_BUF_EN: u32 = 1 << (RING16 + 1);

// Campo `LENGTH_STATUS` de un descriptor.
pub const DESC_LEN_SHIFT: u32 = 16;
pub const DESC_LEN_MASK: u32 = 0x0FFF;
pub const DESC_OWN: u32 = 0x8000;
pub const DESC_EOP: u32 = 0x4000;
pub const DESC_SOP: u32 = 0x2000;
pub const DESC_WRAP: u32 = 0x1000;
pub const DESC_TX_APPEND_CRC: u32 = 0x0040;
pub const DESC_TX_QTAG: u32 = 0x3F << 7;
pub const DESC_RX_OV: u32 = 0x0001;
pub const DESC_RX_CRC_ERROR: u32 = 0x0002;
pub const DESC_RX_RXER: u32 = 0x0004;
pub const DESC_RX_NO: u32 = 0x0008;
pub const DESC_RX_LG: u32 = 0x0010;
pub const DESC_RX_ERRORS: u32 =
    DESC_RX_OV | DESC_RX_CRC_ERROR | DESC_RX_RXER | DESC_RX_NO | DESC_RX_LG;

/// Los índices de productor y consumidor son contadores de 16 bits.
pub const INDEX_MASK: u32 = 0xFFFF;

// PHY (Cláusula 22 de IEEE 802.3).
pub const MII_BMCR: u8 = 0;
pub const MII_BMSR: u8 = 1;
pub const MII_PHYSID1: u8 = 2;
pub const MII_PHYSID2: u8 = 3;
pub const MII_ADVERTISE: u8 = 4;
pub const MII_LPA: u8 = 5;
pub const MII_CTRL1000: u8 = 9;
pub const MII_STAT1000: u8 = 10;
pub const BMCR_ANRESTART: u16 = 1 << 9;
pub const BMCR_ANENABLE: u16 = 1 << 12;
pub const BMSR_LSTATUS: u16 = 1 << 2;
pub const BMSR_ANEGCOMPLETE: u16 = 1 << 5;
/// 10/100 en semi y full duplex, selector 802.3.
pub const ADVERTISE_10_100: u16 = 0x01E1;
pub const ADVERTISE_10FULL: u16 = 0x0040;
pub const ADVERTISE_100HALF: u16 = 0x0080;
pub const ADVERTISE_100FULL: u16 = 0x0100;
pub const ADVERTISE_1000FULL: u16 = 0x0200;
pub const LPA_1000FULL: u16 = 0x0800;
