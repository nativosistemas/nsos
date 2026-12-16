//! Guardia del DMA de la Ethernet GENET de la Raspberry Pi 4.
//!
//! La Pi 4 no tiene IOMMU para la GENET: el dispositivo escribe y lee la
//! RAM en las direcciones que le dan sus descriptores. Los descriptores
//! están en el espacio de registros, y la cell `genet` los escribe por su
//! capacidad de registros (`ioport_write`). Sin control, esa cell podría
//! hacer que el DMA lea o escriba cualquier parte de la RAM (el kernel
//! incluido).
//!
//! Por eso el kernel revisa cada escritura de la cell a los registros de la
//! GENET con [`write_ok`] y rechaza las que podrían llevar el DMA afuera de
//! la memoria que le entregó para eso (la ventana):
//!
//! * Solo escrituras de 32 bits (una de 8 o 16 bits a la mitad de una
//!   dirección se saltearía la revisión).
//! * Dirección de un buffer (`ADDR_LO` de cualquier descriptor de
//!   recepción o transmisión): todo el tramo que puede tocar el DMA desde
//!   ahí, [`DMA_REACH`] bytes, cae en la ventana.
//! * Parte alta de esa dirección (`ADDR_HI`): cero (la ventana está debajo
//!   de 4 GiB).
//! * Tamaño de buffer de una cola (`DMA_RING_BUF_SIZE` de cualquiera de
//!   las 17 colas): a lo sumo [`BUF_MAX`] bytes.
//!
//! El resto de los registros no apunta a memoria. La prueba de Kani
//! `guard_any` demuestra que, con cualquier escritura que se acepta, un
//! descriptor no apunta afuera de la ventana.

/// Descriptores de recepción y de transmisión: tablas de 256 de 12 bytes.
const DESC_TABLES: [u64; 2] = [0x2000, 0x4000];
const DESC_SIZE: u64 = 12;
const DESCS: u64 = 256;
/// Registros de las 17 colas de cada DMA (de 0x40 bytes).
const RING_TABLES: [u64; 2] = [0x2C00, 0x4C00];
const RING_SIZE: u64 = 0x40;
const RINGS: u64 = 17;
const RING_BUF_SIZE: u64 = 0x10;

/// Tamaño máximo de buffer que se puede programar en una cola.
pub const BUF_MAX: u32 = 2048;
/// Lo más lejos que llega el DMA desde la dirección de un descriptor: un
/// largo de transmisión es de 12 bits (hasta 4095 bytes) y uno de
/// recepción, a lo sumo [`BUF_MAX`].
pub const DMA_REACH: u64 = 4096;

/// Qué es el registro en `off` para la guardia.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    AddrLo,
    AddrHi,
    BufSize,
    Other,
}

fn kind(off: u64) -> Kind {
    for t in DESC_TABLES {
        if let Some(rel) = off.checked_sub(t) {
            if rel < DESCS * DESC_SIZE {
                return match rel % DESC_SIZE {
                    4 => Kind::AddrLo,
                    8 => Kind::AddrHi,
                    _ => Kind::Other,
                };
            }
        }
    }
    for t in RING_TABLES {
        if let Some(rel) = off.checked_sub(t) {
            if rel < RINGS * RING_SIZE && rel % RING_SIZE == RING_BUF_SIZE {
                return Kind::BufSize;
            }
        }
    }
    Kind::Other
}

/// Si la cell puede escribir `val` (de `width` bytes) en el registro `off`
/// de la GENET, con la ventana de DMA `[base, base + len)`.
pub fn write_ok(off: u64, width: u64, val: u32, base: u64, len: u64) -> bool {
    if width != 4 {
        return false;
    }
    match kind(off) {
        Kind::AddrLo => {
            let Some(end) = base.checked_add(len) else {
                return false;
            };
            let a = val as u64;
            a >= base && a.checked_add(DMA_REACH).is_some_and(|e| e <= end)
        }
        Kind::AddrHi => val == 0,
        Kind::BufSize => val & 0xFFFF <= BUF_MAX,
        Kind::Other => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u64 = 0x3000_0000;
    const LEN: u64 = 25 * 4096;

    #[test]
    fn descriptors() {
        // ADDR_LO del primer descriptor de recepción y del último de
        // transmisión.
        for off in [0x2004, 0x4000 + 255 * 12 + 4] {
            assert!(write_ok(off, 4, BASE as u32, BASE, LEN));
            assert!(write_ok(off, 4, (BASE + LEN - 4096) as u32, BASE, LEN));
            assert!(!write_ok(off, 4, (BASE + LEN - 4095) as u32, BASE, LEN));
            assert!(!write_ok(off, 4, (BASE - 1) as u32, BASE, LEN));
            assert!(!write_ok(off, 4, 0, BASE, LEN));
            assert!(!write_ok(off, 2, BASE as u32, BASE, LEN));
            assert!(!write_ok(off + 4, 4, 1, BASE, LEN)); // ADDR_HI
            assert!(write_ok(off + 4, 4, 0, BASE, LEN));
        }
        // Largo y estado: cualquiera.
        assert!(write_ok(0x2000, 4, u32::MAX, BASE, LEN));
        // Después de las tablas: otros registros.
        assert!(write_ok(0x2000 + 256 * 12 + 4, 4, 0, BASE, LEN));
    }

    #[test]
    fn ring_buffer_size() {
        // Cola 16 de recepción y cola 0 de transmisión.
        for off in [0x3010, 0x4C10] {
            assert!(write_ok(off, 4, (32 << 16) | 2048, BASE, LEN));
            assert!(!write_ok(off, 4, (32 << 16) | 2049, BASE, LEN));
        }
        // Otros registros de la cola, sin límite.
        assert!(write_ok(0x3014, 4, u32::MAX, BASE, LEN));
        assert!(write_ok(0x3050, 4, u32::MAX, BASE, LEN)); // ya no es cola
                                                           // Cualquier registro, solo de 32 bits.
        assert!(!write_ok(0x0808, 1, 0, BASE, LEN));
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Con cualquier escritura aceptada y cualquier ventana debajo de
    /// 4 GiB: si es la dirección de un buffer, todo lo que alcanza el DMA
    /// cae en la ventana; si es la parte alta, es cero; si es el tamaño de
    /// buffer de una cola, no pasa de `BUF_MAX`.
    #[kani::proof]
    #[kani::unwind(3)]
    fn guard_any() {
        let (off, val, base, len): (u64, u32, u64, u64) =
            (kani::any(), kani::any(), kani::any(), kani::any());
        let width: u64 = kani::any();
        if write_ok(off, width, val, base, len) {
            assert!(width == 4);
            match kind(off) {
                Kind::AddrLo => {
                    let a = val as u64;
                    assert!(a >= base && a + DMA_REACH <= base + len);
                }
                Kind::AddrHi => assert!(val == 0),
                Kind::BufSize => assert!(val & 0xFFFF <= BUF_MAX),
                Kind::Other => {}
            }
        }
    }

    /// `kind` reconoce cada `ADDR_LO` de las dos tablas.
    #[kani::proof]
    #[kani::unwind(3)]
    fn every_descriptor_addr() {
        let (t, i): (bool, u64) = (kani::any(), kani::any());
        kani::assume(i < DESCS);
        let table = if t { DESC_TABLES[1] } else { DESC_TABLES[0] };
        assert!(kind(table + i * DESC_SIZE + 4) == Kind::AddrLo);
        assert!(kind(table + i * DESC_SIZE + 8) == Kind::AddrHi);
    }
}
