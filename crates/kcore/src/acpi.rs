//! Lector de las tablas ACPI que usa el kernel: RSDP, RSDT/XSDT y DMAR (la
//! que describe los IOMMU de Intel, VT-d).
//!
//! Como el device tree en ARM64 (`crate::fdt`), estas tablas las escribe el
//! firmware y **no son de confianza**: una tabla rota no puede hacer entrar
//! en pánico al kernel ni leer fuera de los bytes que se le pasan. Solo se
//! usan índices verificados (`get`, `checked_add`); Kani lo demuestra para
//! entradas acotadas y `fuzz/fuzz_targets/acpi.rs` para cualquier largo.
//!
//! Lo que devuelve son datos (direcciones de tablas y de registros) que el
//! kernel todavía tiene que mapear.
//!
//! Referencia: ACPI 6.5, capítulo 5.2; Intel VT-d 4.1, capítulo 8.

use alloc::vec::Vec;

/// Largo de la cabecera común de las tablas (`System Description Table`).
pub const HEADER_LEN: usize = 36;

fn u8_at(b: &[u8], o: usize) -> Option<u8> {
    b.get(o).copied()
}
fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    let s = b.get(o..o.checked_add(2)?)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}
fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    let s = b.get(o..o.checked_add(4)?)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}
fn u64_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u32_at(b, o)? as u64 | (u32_at(b, o.checked_add(4)?)? as u64) << 32)
}

/// ¿Suman cero (módulo 256) los bytes?
fn checksum_ok(b: &[u8]) -> bool {
    b.iter().fold(0u8, |a, &x| a.wrapping_add(x)) == 0
}

/// Lo que importa del RSDP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rsdp {
    /// Dirección física de la RSDT.
    pub rsdt: u32,
    /// Dirección física de la XSDT (ACPI 2.0 en adelante).
    pub xsdt: Option<u64>,
}

/// Bytes del RSDP que hay que leer como máximo.
pub const RSDP_LEN: usize = 36;

/// Valida un RSDP (firma y sumas de verificación).
pub fn rsdp(b: &[u8]) -> Option<Rsdp> {
    if b.get(..8)? != b"RSD PTR " || !checksum_ok(b.get(..20)?) {
        return None;
    }
    let rsdt = u32_at(b, 16)?;
    let xsdt = if u8_at(b, 15)? >= 2 {
        let len = u32_at(b, 20)? as usize;
        let ext = b.get(..len)?;
        (len >= RSDP_LEN && checksum_ok(ext))
            .then(|| u64_at(b, 24))
            .flatten()
            .filter(|&x| x != 0)
    } else {
        None
    };
    Some(Rsdp { rsdt, xsdt })
}

/// Largo total que dice la cabecera de una tabla (para saber cuánto leer).
pub fn table_len(header: &[u8]) -> Option<usize> {
    let len = u32_at(header, 4)? as usize;
    (len >= HEADER_LEN).then_some(len)
}

/// Una tabla validada: firma y sus bytes (exactamente `length`).
#[derive(Clone, Copy, Debug)]
pub struct Table<'a> {
    /// Firma (`b"DMAR"`, ...).
    pub sig: [u8; 4],
    /// Bytes de la tabla, cabecera incluida.
    pub data: &'a [u8],
}

/// Valida una tabla: largo dentro de `b` y suma de verificación.
pub fn table(b: &[u8]) -> Option<Table<'_>> {
    let len = table_len(b)?;
    let data = b.get(..len)?;
    if !checksum_ok(data) {
        return None;
    }
    let s = data.get(..4)?;
    Some(Table {
        sig: [s[0], s[1], s[2], s[3]],
        data,
    })
}

/// Direcciones de las tablas que lista una RSDT (`wide` = false, de 32 bits)
/// o una XSDT (`wide` = true, de 64).
pub fn entries<'a>(t: &Table<'a>, wide: bool) -> impl Iterator<Item = u64> + 'a {
    let size = if wide { 8 } else { 4 };
    let body = t.data.get(HEADER_LEN..).unwrap_or(&[]);
    body.chunks_exact(size).map(move |c| {
        if wide {
            u64_at(c, 0).unwrap_or(0)
        } else {
            u32_at(c, 0).unwrap_or(0) as u64
        }
    })
}

/// Un dispositivo que lista un DRHD: un endpoint PCI en `bus` con
/// `dev`/`func`. Solo se toman los que cuelgan directamente del bus de
/// inicio (camino de un paso); los que están detrás de un puente quedan con
/// la unidad que cubre todo el segmento.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Endpoint {
    /// Bus.
    pub bus: u8,
    /// Dispositivo.
    pub dev: u8,
    /// Función.
    pub func: u8,
}

/// Una unidad de remapeo de DMA (un IOMMU).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Drhd {
    /// Segmento PCI.
    pub segment: u16,
    /// Dirección física de sus registros (4 KiB).
    pub base: u64,
    /// Cubre todos los dispositivos del segmento que no cubre otra unidad.
    pub include_all: bool,
    /// Dispositivos que cubre (si no es `include_all`).
    pub endpoints: Vec<Endpoint>,
    /// IOAPIC detrás de esta unidad: (identificador, su origen como bus,
    /// dispositivo y función). Hace falta para que las entradas de
    /// remapeo de sus líneas solo acepten mensajes de él.
    pub ioapics: Vec<(u8, Endpoint)>,
}

/// Lo que importa de la tabla DMAR.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dmar {
    /// Bits de dirección física de la plataforma.
    pub host_addr_bits: u8,
    /// Unidades de remapeo (DRHD).
    pub units: Vec<Drhd>,
}

/// Máximo de unidades que se aceptan (una tabla con más está rota).
pub const MAX_UNITS: usize = 16;
/// Máximo de dispositivos por unidad que se aceptan.
pub const MAX_ENDPOINTS: usize = 64;

/// Una estructura dentro de `b` que empieza en `off`: su tipo, sus bytes y
/// dónde empieza la siguiente. `hdr` es el largo de la cabecera de cada
/// estructura (4 en la DMAR, 2 en los dispositivos) y `min` su largo
/// mínimo. `None` si está rota; así el recorrido siempre avanza y termina.
pub fn next_item(b: &[u8], off: usize, wide: bool, min: usize) -> Option<(u16, &[u8], usize)> {
    let (kind, len) = if wide {
        (u16_at(b, off)?, u16_at(b, off.checked_add(2)?)? as usize)
    } else {
        (
            u8_at(b, off)? as u16,
            u8_at(b, off.checked_add(1)?)? as usize,
        )
    };
    if len < min.max(1) {
        return None;
    }
    let end = off.checked_add(len)?;
    Some((kind, b.get(off..end)?, end))
}

/// Lee una tabla DMAR ya validada con [`table`].
pub fn dmar(t: &Table) -> Option<Dmar> {
    if &t.sig != b"DMAR" {
        return None;
    }
    let b = t.data;
    let haw = u8_at(b, HEADER_LEN)?.checked_add(1)?;
    let mut units = Vec::new();
    let mut off = 48usize;
    while off < b.len() {
        let (kind, s, next) = next_item(b, off, true, 4)?;
        if kind == 0 {
            if units.len() == MAX_UNITS {
                return None;
            }
            units.push(drhd(s)?);
        }
        off = next;
    }
    Some(Dmar {
        host_addr_bits: haw,
        units,
    })
}

/// Endpoint de un dispositivo de un DRHD (tipo 1, camino de un paso).
pub fn endpoint(sc: &[u8]) -> Option<Endpoint> {
    scope(sc, 1).map(|(_, e)| e)
}

/// IOAPIC de un DRHD (tipo 3): su identificador y su origen.
pub fn ioapic(sc: &[u8]) -> Option<(u8, Endpoint)> {
    scope(sc, 3)
}

/// Dispositivo de tipo `kind` con camino de un paso: (número de
/// enumeración, bus/dispositivo/función).
fn scope(sc: &[u8], kind: u8) -> Option<(u8, Endpoint)> {
    if sc.len() != 8 || u8_at(sc, 0)? != kind {
        return None;
    }
    Some((
        sc[4],
        Endpoint {
            bus: sc[5],
            dev: sc[6] & 0x1f,
            func: sc[7] & 0x7,
        },
    ))
}

fn drhd(s: &[u8]) -> Option<Drhd> {
    let flags = u8_at(s, 4)?;
    let segment = u16_at(s, 6)?;
    let base = u64_at(s, 8)?;
    let mut endpoints = Vec::new();
    let mut ioapics = Vec::new();
    let mut off = 16usize;
    while off < s.len() {
        let (_, sc, next) = next_item(s, off, false, 6)?;
        if let Some(e) = endpoint(sc) {
            if endpoints.len() == MAX_ENDPOINTS {
                return None;
            }
            endpoints.push(e);
        }
        if let Some(a) = ioapic(sc) {
            if ioapics.len() == MAX_ENDPOINTS {
                return None;
            }
            ioapics.push(a);
        }
        off = next;
    }
    Some(Drhd {
        segment,
        base,
        include_all: flags & 1 != 0,
        endpoints,
        ioapics,
    })
}

impl Dmar {
    /// Unidad que traduce el DMA de un dispositivo del segmento 0: la que
    /// lo lista, o si ninguna, la que cubre todo el segmento.
    pub fn unit_for(&self, bus: u8, dev: u8, func: u8) -> Option<&Drhd> {
        let e = Endpoint { bus, dev, func };
        self.units
            .iter()
            .find(|u| u.segment == 0 && u.endpoints.contains(&e))
            .or_else(|| self.units.iter().find(|u| u.segment == 0 && u.include_all))
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec;

    /// Ajusta el byte `sum_at` para que los primeros `n` bytes sumen cero.
    fn fix_n(mut t: std::vec::Vec<u8>, sum_at: usize, n: usize) -> std::vec::Vec<u8> {
        let s = t[..n].iter().fold(0u8, |a, &x| a.wrapping_add(x));
        t[sum_at] = t[sum_at].wrapping_sub(s);
        t
    }

    fn fix(mut t: std::vec::Vec<u8>, sum_at: usize) -> std::vec::Vec<u8> {
        let s = t.iter().fold(0u8, |a, &x| a.wrapping_add(x));
        t[sum_at] = t[sum_at].wrapping_sub(s);
        t
    }

    fn header(sig: &[u8; 4], body: &[u8]) -> std::vec::Vec<u8> {
        let mut t = vec![0u8; HEADER_LEN];
        t[..4].copy_from_slice(sig);
        let len = (HEADER_LEN + body.len()) as u32;
        t[4..8].copy_from_slice(&len.to_le_bytes());
        t.extend_from_slice(body);
        fix(t, 9)
    }

    #[test]
    fn rsdp_v1_and_v2() {
        let mut r = vec![0u8; 36];
        r[..8].copy_from_slice(b"RSD PTR ");
        r[16..20].copy_from_slice(&0x1234u32.to_le_bytes());
        let v1 = fix_n(r.clone(), 8, 20);
        assert_eq!(
            rsdp(&v1),
            Some(Rsdp {
                rsdt: 0x1234,
                xsdt: None
            })
        );
        r[15] = 2;
        r[20..24].copy_from_slice(&36u32.to_le_bytes());
        r[24..32].copy_from_slice(&0xabcdu64.to_le_bytes());
        let mut v2 = fix_n(r, 8, 20);
        v2 = fix(v2, 32);
        assert_eq!(rsdp(&v2).unwrap().xsdt, Some(0xabcd));
        v2[0] = b'X';
        assert_eq!(rsdp(&v2), None);
    }

    #[test]
    fn xsdt_and_dmar() {
        let x = header(
            b"XSDT",
            &[0x10, 0, 0, 0, 0, 0, 0, 0, 0x20, 0, 0, 0, 1, 0, 0, 0],
        );
        let t = table(&x).unwrap();
        assert_eq!(
            entries(&t, true).collect::<std::vec::Vec<_>>(),
            [0x10, 0x1_0000_0020]
        );
        // DMAR: HAW 39 bits; una unidad para 00:02.0 y otra que cubre todo.
        let mut body = vec![38u8, 0];
        body.extend([0u8; 10]);
        let mut gfx = vec![0, 0, 24, 0, 0, 0, 0, 0];
        gfx.extend(0xfed9_0000u64.to_le_bytes());
        gfx.extend([1, 8, 0, 0, 0, 0, 2, 0]);
        let mut all = vec![0, 0, 24, 0, 1, 0, 0, 0];
        all.extend(0xfed9_1000u64.to_le_bytes());
        all.extend([3, 8, 0, 0, 0, 0xff, 0, 0]); // IOAPIC 0 en ff:00.0
        body.extend(gfx);
        body.extend(all);
        let d = header(b"DMAR", &body);
        let dm = dmar(&table(&d).unwrap()).unwrap();
        assert_eq!(dm.host_addr_bits, 39);
        assert_eq!(dm.unit_for(0, 2, 0).unwrap().base, 0xfed9_0000);
        assert_eq!(dm.unit_for(0, 3, 0).unwrap().base, 0xfed9_1000);
        assert_eq!(
            dm.units[1].ioapics,
            [(
                0,
                Endpoint {
                    bus: 0xff,
                    dev: 0,
                    func: 0
                }
            )]
        );
        // Una suma de verificación mala invalida la tabla.
        let mut bad = d.clone();
        bad[40] ^= 1;
        assert!(table(&bad).is_none());
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Con cualquier RSDP de hasta 36 bytes: sin pánicos.
    #[kani::proof]
    #[kani::unwind(37)]
    fn rsdp_any() {
        let b: [u8; 36] = kani::any();
        let n: usize = kani::any();
        kani::assume(n <= 36);
        let _ = rsdp(&b[..n]);
    }

    /// Con cualquier tabla de hasta 40 bytes: sin pánicos, y si se acepta,
    /// sus bytes son exactamente los que dice su cabecera y están dentro.
    #[kani::proof]
    #[kani::unwind(41)]
    fn table_any() {
        let b: [u8; 40] = kani::any();
        let n: usize = kani::any();
        kani::assume(n <= 40);
        if let Some(t) = table(&b[..n]) {
            assert!(t.data.len() >= HEADER_LEN && t.data.len() <= n);
            assert!(Some(t.data.len()) == table_len(&b[..n]));
            for a in entries(&t, true) {
                let _ = a;
            }
        }
    }

    /// Con cualquier estructura de una DMAR (o dispositivo de un DRHD):
    /// sin pánicos; si se acepta, está dentro de los bytes, empieza donde
    /// se pidió y el recorrido avanza (así siempre termina).
    #[kani::proof]
    #[kani::unwind(3)]
    fn next_item_any() {
        let b: [u8; 24] = kani::any();
        let (n, off, wide, min): (usize, usize, bool, usize) =
            (kani::any(), kani::any(), kani::any(), kani::any());
        kani::assume(n <= 24 && min <= 8);
        if let Some((_, s, next)) = next_item(&b[..n], off, wide, min) {
            assert!(next > off && next <= n);
            assert!(s.len() == next - off && s.len() >= min);
        }
    }

    /// Con cualquier dispositivo de un DRHD: sin pánicos, y la función y el
    /// dispositivo quedan en rango.
    #[kani::proof]
    fn endpoint_any() {
        let b: [u8; 8] = kani::any();
        let n: usize = kani::any();
        kani::assume(n <= 8);
        if let Some(e) = endpoint(&b[..n]) {
            assert!(e.dev < 32 && e.func < 8);
        }
        if let Some((_, e)) = ioapic(&b[..n]) {
            assert!(e.dev < 32 && e.func < 8 && b[0] == 3 && n == 8);
        }
    }
}
