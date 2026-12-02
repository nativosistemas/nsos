//! Formato de las tablas de Intel VT-d (el IOMMU de x86_64), sin tocar
//! hardware: entradas de la tabla raíz, de las tablas de contexto y de las
//! tablas de segundo nivel (las que traducen el DMA de un dispositivo).
//!
//! El kernel (`kernel/src/arch/x86_64/iommu.rs`) escribe en memoria lo que
//! devuelven estas funciones. Kani demuestra que cada entrada tiene solo los
//! bits que se pidieron (dirección alineada, sin bits reservados) y que los
//! índices caen dentro de la tabla.
//!
//! Referencia: Intel VT-d 4.1, capítulo 9 (modo legado, no escalable).

/// Entradas por tabla (todas ocupan una página).
pub const ENTRIES: usize = 512;
/// Entradas de la tabla raíz y de cada tabla de contexto (16 bytes cada una).
pub const CTX_ENTRIES: usize = 256;

/// Bits de dirección física de una entrada (12..=51).
const ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;

/// Permiso de lectura en una entrada de segundo nivel.
pub const SL_READ: u64 = 1 << 0;
/// Permiso de escritura en una entrada de segundo nivel.
pub const SL_WRITE: u64 = 1 << 1;

/// Entrada de la tabla raíz para un bus: su tabla de contexto (parte baja;
/// la alta es 0). Bit 0 = presente.
pub fn root_entry(context_table: u64) -> u64 {
    (context_table & ADDR_MASK) | 1
}

/// Entrada de contexto de un dispositivo: (parte baja, parte alta).
///
/// Baja: presente (bit 0), tipo de traducción 0 (solo pedidos sin
/// traducir, por las tablas de segundo nivel), raíz de esas tablas.
/// Alta: ancho de dirección (`AW`: 1 = 3 niveles, 2 = 4) y dominio.
pub fn context_entry(slpt_root: u64, domain: u16, levels: u8) -> (u64, u64) {
    let aw = if levels == 4 { 2 } else { 1 };
    ((slpt_root & ADDR_MASK) | 1, aw | (domain as u64) << 8)
}

/// Entrada de segundo nivel: un marco (hoja) o la tabla del nivel
/// siguiente, con permisos de lectura y escritura del dispositivo.
pub fn sl_entry(addr: u64, read: bool, write: bool) -> u64 {
    (addr & ADDR_MASK) | if read { SL_READ } else { 0 } | if write { SL_WRITE } else { 0 }
}

/// ¿Está presente una entrada de segundo nivel? (VT-d no tiene bit de
/// presencia: una entrada sin lectura ni escritura no traduce nada.)
pub fn sl_present(e: u64) -> bool {
    e & (SL_READ | SL_WRITE) != 0
}

/// Dirección a la que apunta una entrada.
pub fn sl_addr(e: u64) -> u64 {
    e & ADDR_MASK
}

/// Índice en la tabla del nivel `level` (1 = la de las hojas) para la
/// dirección de DMA `iova`.
pub fn index(iova: u64, level: u8) -> usize {
    let shift = 12 + 9 * (level.clamp(1, 4) as u32 - 1);
    ((iova >> shift) & 0x1ff) as usize
}

/// Niveles a usar según `SAGAW` (bits 8..=12 de `CAP`): 4 si el IOMMU
/// soporta 48 bits, si no 3 (39 bits), si no ninguno que el kernel sepa usar.
pub fn levels_from_cap(cap: u64) -> Option<u8> {
    let sagaw = (cap >> 8) & 0x1f;
    if sagaw & 0b100 != 0 {
        Some(4)
    } else if sagaw & 0b010 != 0 {
        Some(3)
    } else {
        None
    }
}

/// Mayor dirección de DMA (excluida) que traducen `levels` niveles.
pub fn iova_limit(levels: u8) -> u64 {
    1u64 << (12 + 9 * levels.clamp(3, 4) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries() {
        assert_eq!(root_entry(0x1234_5000), 0x1234_5001);
        assert_eq!(context_entry(0x7000, 3, 4), (0x7001, 0x302));
        assert_eq!(context_entry(0x7000, 3, 3), (0x7001, 0x301));
        let e = sl_entry(0xabc_d000, true, true);
        assert!(sl_present(e) && sl_addr(e) == 0xabc_d000);
        assert!(!sl_present(sl_entry(0xabc_d000, false, false)));
        assert_eq!(index(0x0000_0040_0020_3000, 1), 3);
        assert_eq!(index(0x0000_0040_0020_3000, 2), 1);
        assert_eq!(index(0x0000_0040_0020_3000, 3), 256);
        assert_eq!(levels_from_cap(0b110 << 8), Some(4));
        assert_eq!(levels_from_cap(0b010 << 8), Some(3));
        assert_eq!(levels_from_cap(0), None);
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Las entradas solo tienen los bits que se pidieron: la dirección,
    /// alineada y sin pasar de 52 bits, y los de control. Nada en los bits
    /// reservados que el IOMMU podría interpretar.
    #[kani::proof]
    fn entries_any() {
        let (a, d, l, r, w): (u64, u16, u8, bool, bool) = (
            kani::any(),
            kani::any(),
            kani::any(),
            kani::any(),
            kani::any(),
        );
        assert!(root_entry(a) & !(ADDR_MASK | 1) == 0);
        let (lo, hi) = context_entry(a, d, l);
        assert!(lo & !(ADDR_MASK | 1) == 0 && lo & 1 == 1);
        assert!(hi >> 24 == 0 && (hi & 0xff == 1 || hi & 0xff == 2));
        assert!((hi >> 8) as u16 == d);
        let e = sl_entry(a, r, w);
        assert!(e & !(ADDR_MASK | SL_READ | SL_WRITE) == 0);
        assert!(sl_addr(e) == a & ADDR_MASK);
        assert!(sl_present(e) == (r || w));
        assert!((e & SL_WRITE != 0) == w && (e & SL_READ != 0) == r);
    }

    /// Los índices caen en la tabla, y los de una dirección por debajo del
    /// límite la reconstruyen (dos direcciones distintas de página no
    /// comparten la hoja).
    #[kani::proof]
    fn index_any() {
        let iova: u64 = kani::any();
        let levels: u8 = kani::any();
        kani::assume(levels == 3 || levels == 4);
        kani::assume(iova < iova_limit(levels));
        let mut back = 0u64;
        let mut l = 1u8;
        while l <= levels {
            let i = index(iova, l);
            assert!(i < ENTRIES);
            back |= (i as u64) << (12 + 9 * (l as u32 - 1));
            l += 1;
        }
        assert!(back == iova & !0xfff);
    }
}
