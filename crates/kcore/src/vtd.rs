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

/// Entrada de la tabla de remapeo de interrupciones (IRTE), modo xAPIC:
/// (parte baja, parte alta). Presente, entrega fija al APIC `dest` con
/// `vector`, por nivel si `level`, y **solo** para mensajes del origen
/// `sid` (bus, dispositivo y función): `SVT` = 01, `SQ` = 00.
pub fn irte(vector: u8, dest: u8, sid: u16, level: bool) -> (u64, u64) {
    let lo = 1 | (level as u64) << 4 | (vector as u64) << 16 | (dest as u64) << 40;
    (lo, sid as u64 | 1 << 18)
}

/// Origen (`SID`) de bus, dispositivo y función.
pub fn source_id(bus: u8, dev: u8, func: u8) -> u16 {
    (bus as u16) << 8 | ((dev as u16) & 0x1f) << 3 | (func as u16) & 7
}

/// Entrada de redirección del IOAPIC en formato remapeable: el mensaje
/// lleva el índice `index` de la tabla de remapeo en vez del destino. Por
/// nivel y activa en alto; `vector` se repite para que el EOI del APIC
/// local llegue a la línea. (palabra baja, alta).
pub fn ioapic_entry_remapped(vector: u8, index: u16, masked: bool) -> (u32, u32) {
    const LEVEL: u32 = 1 << 15;
    const MASKED: u32 = 1 << 16;
    let lo =
        vector as u32 | LEVEL | if masked { MASKED } else { 0 } | ((index as u32 >> 15) & 1) << 11;
    (lo, 1 << 16 | (index as u32 & 0x7fff) << 17)
}

/// Valor de `IRTA`: dirección de la tabla de remapeo, modo xAPIC, `2^(s+1)`
/// entradas.
pub fn irta(table: u64, s: u8) -> u64 {
    (table & ADDR_MASK) | (s & 0xf) as u64
}

/// Descriptor de la cola de invalidación: vaciar la caché de contexto
/// entera.
pub const QI_CONTEXT_GLOBAL: (u64, u64) = (0x1 | 1 << 4, 0);
/// Descriptor: vaciar la IOTLB entera (lecturas y escrituras pendientes).
pub const QI_IOTLB_GLOBAL: (u64, u64) = (0x2 | 1 << 4 | 1 << 6 | 1 << 7, 0);
/// Descriptor: vaciar la caché de entradas de remapeo de interrupciones.
pub const QI_IEC_GLOBAL: (u64, u64) = (0x4, 0);

/// Descriptor de espera: cuando el IOMMU llega acá (y terminó lo anterior),
/// escribe `data` en `status` (4 bytes, alineado).
pub fn qi_wait(status: u64, data: u32) -> (u64, u64) {
    (0x5 | 1 << 5 | (data as u64) << 32, status & !3)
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

    #[test]
    fn interrupts() {
        let (lo, hi) = irte(53, 0, source_id(0xff, 0, 0), true);
        assert_eq!(lo, 0x0035_0011);
        assert_eq!(hi, 0xff00 | 1 << 18);
        assert_eq!(source_id(0, 4, 0), 0x20);
        let (lo, hi) = ioapic_entry_remapped(53, 5, true);
        assert_eq!(lo, 53 | 1 << 15 | 1 << 16);
        assert_eq!(hi, 1 << 16 | 5 << 17);
        assert_eq!(ioapic_entry_remapped(48, 0x8000, false).0 >> 11 & 1, 1);
        assert_eq!(irta(0x1234_5000, 7), 0x1234_5007);
        assert_eq!(qi_wait(0x1000, 1), (0x1_0000_0025, 0x1000));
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

    /// Una entrada de remapeo tiene presente, entrega fija, el vector, el
    /// destino y el origen pedidos, y **siempre** verifica el origen
    /// (`SVT` = 01, `SQ` = 00: los 16 bits enteros). Nada en los bits
    /// reservados.
    #[kani::proof]
    fn irte_any() {
        let (v, d, sid, level): (u8, u8, u16, bool) =
            (kani::any(), kani::any(), kani::any(), kani::any());
        let (lo, hi) = irte(v, d, sid, level);
        assert!(lo & 1 == 1);
        assert!((lo >> 5) & 7 == 0); // entrega fija
        assert!((lo >> 15) & 1 == 0); // remapeada, no posteada
        assert!((lo >> 16) as u8 == v && (lo >> 40) as u8 == d);
        assert!(((lo >> 4) & 1 == 1) == level);
        assert!(lo & !(1 | 1 << 4 | 0xff << 16 | 0xff << 40) == 0);
        assert!(hi as u16 == sid && (hi >> 16) & 3 == 0 && (hi >> 18) & 3 == 1);
        assert!(hi >> 20 == 0);
    }

    /// Una entrada del IOAPIC remapeable lleva el índice entero (16 bits) y
    /// el bit de formato, por nivel, con el vector y la máscara pedidos.
    #[kani::proof]
    fn ioapic_remapped_any() {
        let (v, i, m): (u8, u16, bool) = (kani::any(), kani::any(), kani::any());
        let (lo, hi) = ioapic_entry_remapped(v, i, m);
        assert!(hi >> 16 & 1 == 1);
        let back = ((lo >> 11) & 1) << 15 | (hi >> 17);
        assert!(back == i as u32);
        assert!(lo as u8 == v && lo >> 15 & 1 == 1 && (lo >> 16 & 1 == 1) == m);
        assert!((lo >> 8) & 7 == 0 && hi & 0xffff == 0 && lo >> 17 == 0);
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
