//! Recursos de la plataforma que salen del device tree, y las reglas para
//! usarlos sin romper el aislamiento.
//!
//! El device tree dice dónde están los dispositivos, pero es un dato de
//! afuera. Antes de mapear una región o de entregar un rango de E/S a una
//! cell, el kernel exige:
//!
//! 1. **MMIO fuera de la RAM** ([`mmio_allowed`]): una región de
//!    dispositivo (redondeada a páginas, como la mapea el kernel) no toca
//!    ninguna región del mapa de memoria. Si no, un DTB malo podría hacer
//!    que el kernel mapee como "dispositivo" sus propias tablas de páginas o
//!    la memoria de una cell.
//! 2. **Rangos de E/S disjuntos** ([`IoAllocator`]): en ARM64 el kernel
//!    asigna los BAR de E/S de los dispositivos PCI. Cada rango sale de la
//!    ventana de E/S y no se solapa con ningún otro: dos cells driver nunca
//!    comparten registros.
//! 3. **Acceso dentro de la ventana** ([`pio_offset`]): un acceso de una
//!    cell a su rango de E/S cae entero dentro de ese rango y de la ventana
//!    mapeada.
//! 4. **Registros MMIO alineados y dentro** ([`mmio_offset`]): un acceso de
//!    una cell a los registros de un dispositivo de plataforma (la Ethernet
//!    GENET de la Raspberry Pi 4) cae entero en la región y está alineado a
//!    su ancho (un acceso desalineado a memoria de dispositivo es una
//!    excepción en el kernel).
//!
//! Las pruebas de Kani de este módulo demuestran las cuatro.

use crate::fdt::{read_cells, Fdt};

/// Tamaño de página con el que el kernel mapea MMIO.
pub const PAGE: u64 = 4096;

/// Región física `[base, base + len)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    /// Inicio.
    pub base: u64,
    /// Largo en bytes.
    pub len: u64,
}

impl Region {
    /// Fin exclusivo, si no desborda.
    pub fn end(&self) -> Option<u64> {
        self.base.checked_add(self.len)
    }

    /// La región redondeada a páginas enteras (lo que mapea el kernel).
    pub fn page_rounded(&self) -> Option<Region> {
        let base = self.base & !(PAGE - 1);
        let end = self.end()?.checked_add(PAGE - 1)? & !(PAGE - 1);
        Some(Region {
            base,
            len: end - base,
        })
    }

    /// ¿Se solapan? (una región vacía no se solapa con nada).
    pub fn overlaps(&self, o: &Region) -> bool {
        match (self.end(), o.end()) {
            (Some(a), Some(b)) => self.len > 0 && o.len > 0 && self.base < b && o.base < a,
            // Una región que desborda se trata como si llegara hasta el final.
            (None, Some(b)) => o.len > 0 && self.base < b,
            (Some(a), None) => self.len > 0 && o.base < a,
            (None, None) => true,
        }
    }
}

/// ¿Puede el kernel mapear `dev` como dispositivo? Tiene que tener largo,
/// no desbordar (ni redondeada a páginas) y no tocar ninguna región de
/// `ram` (todas las entradas del mapa de memoria que no son "reservadas").
pub fn mmio_allowed(dev: Region, ram: &[Region]) -> bool {
    if dev.len == 0 {
        return false;
    }
    let Some(r) = dev.page_rounded() else {
        return false;
    };
    ram.iter().all(|m| !r.overlaps(m))
}

/// Ventana de E/S de un controlador PCI: los puertos `[bus, bus + len)`
/// del bus están en `[cpu, cpu + len)` de la CPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IoWindow {
    /// Dirección física de la ventana.
    pub cpu: u64,
    /// Primer puerto (dirección de E/S del bus).
    pub bus: u64,
    /// Largo.
    pub len: u64,
}

/// Puertos de E/S que se reparten. Los primeros 4 KiB quedan sin usar (por
/// costumbre: algunos dispositivos tratan el 0 como "sin asignar").
pub const IO_FIRST: u64 = 0x1000;
/// Los puertos son de 16 bits (como en x86, y como los guarda `PortRange`).
pub const IO_LIMIT: u64 = 0x1_0000;

/// Asignador de rangos de E/S: entrega rangos alineados a su tamaño, en
/// orden creciente, sin solaparse nunca y siempre dentro de la ventana.
#[derive(Clone, Copy, Debug)]
pub struct IoAllocator {
    /// Primer puerto libre. Invariante: `IO_FIRST <= next <= IO_LIMIT`.
    next: u64,
    /// Fin de la ventana (como mucho `IO_LIMIT`).
    end: u64,
}

impl IoAllocator {
    /// Reparte los puertos `[IO_FIRST, min(len, IO_LIMIT))` de una ventana
    /// que empieza en el puerto 0 del bus.
    pub fn new(window: &IoWindow) -> Option<IoAllocator> {
        if window.bus != 0 {
            return None;
        }
        Some(IoAllocator {
            next: IO_FIRST,
            end: window.len.min(IO_LIMIT),
        })
    }

    /// Un rango de `size` puertos (potencia de dos, al menos 4), alineado a
    /// su tamaño (como exige un BAR). `None` si no queda lugar.
    pub fn alloc(&mut self, size: u64) -> Option<Region> {
        if !size.is_power_of_two() || size < 4 {
            return None;
        }
        let base = self.next.checked_add(size - 1)? & !(size - 1);
        let end = base.checked_add(size)?;
        if end > self.end {
            return None;
        }
        self.next = end;
        Some(Region { base, len: size })
    }

    /// Primer puerto todavía libre.
    pub fn next_free(&self) -> u64 {
        self.next
    }
}

/// Desplazamiento dentro de la ventana de E/S para un acceso de `width`
/// bytes en `off` de un rango `[base, base + len)` que se entregó a una
/// cell. `None` si el rango no cabe en la ventana o si el acceso no cae
/// entero en el rango.
pub fn pio_offset(base: u64, len: u64, off: u64, width: u64, window_len: u64) -> Option<u64> {
    if !matches!(width, 1 | 2 | 4) || base.checked_add(len)? > window_len {
        return None;
    }
    let end = off.checked_add(width)?;
    if end > len {
        return None;
    }
    base.checked_add(off)
}

/// Desplazamiento de un acceso de `width` bytes en `off` dentro de una
/// región de registros MMIO de `len` bytes que se entregó a una cell.
/// `None` si el ancho no es 1, 2 o 4, si el acceso no cae entero en la
/// región o si no está alineado a su ancho.
pub fn mmio_offset(len: u64, off: u64, width: u64) -> Option<u64> {
    if !matches!(width, 1 | 2 | 4) || !off.is_multiple_of(width) {
        return None;
    }
    (off.checked_add(width)? <= len).then_some(off)
}

/// Cómo se conecta el PHY a la MAC (`phy-mode` del device tree): qué lado
/// agrega los retardos del reloj de RGMII.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhyMode {
    /// `rgmii`: ninguno de los dos (los da el circuito).
    Rgmii,
    /// `rgmii-id`: el PHY, en los dos sentidos.
    RgmiiId,
    /// `rgmii-rxid`: el PHY, solo al recibir (la Raspberry Pi 4).
    RgmiiRxid,
    /// `rgmii-txid`: el PHY, solo al transmitir.
    RgmiiTxid,
}

impl PhyMode {
    /// Lee el valor de `phy-mode` (una cadena terminada en cero).
    pub fn from_dt(v: &[u8]) -> Option<PhyMode> {
        match v.split(|&c| c == 0).next()? {
            b"rgmii" => Some(PhyMode::Rgmii),
            b"rgmii-id" => Some(PhyMode::RgmiiId),
            b"rgmii-rxid" => Some(PhyMode::RgmiiRxid),
            b"rgmii-txid" => Some(PhyMode::RgmiiTxid),
            _ => None,
        }
    }
}

/// Controlador Ethernet GENET v5 (`brcm,bcm2711-genet-v5`, la placa de red
/// de la Raspberry Pi 4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Genet {
    /// Registros (64 KiB).
    pub regs: Region,
    /// INTID del GIC de su primera interrupción (la de la cola por defecto
    /// y el enlace), si es una SPI.
    pub irq: Option<u32>,
    /// MAC que puso el firmware (`local-mac-address` o `mac-address`).
    pub mac: Option<[u8; 6]>,
    /// Dirección del PHY en el bus MDIO (`reg` del nodo de `phy-handle`;
    /// 1, la de la Pi 4, si no está).
    pub phy_addr: u8,
    /// `phy-mode`, si es uno de los RGMII.
    pub phy_mode: Option<PhyMode>,
}

/// Controlador PCI genérico con ECAM (`pci-host-ecam-generic`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PciHost {
    /// Región ECAM (1 MiB por bus).
    pub ecam: Region,
    /// Primer bus que decodifica la región.
    pub bus_start: u8,
    /// Último bus.
    pub bus_end: u8,
    /// Ventana de E/S, si tiene.
    pub io: Option<IoWindow>,
}

impl PciHost {
    /// Dirección física del espacio de configuración de una función, si
    /// cae dentro de la región ECAM.
    pub fn config_addr(&self, bus: u8, dev: u8, func: u8) -> Option<u64> {
        if bus < self.bus_start || bus > self.bus_end || dev >= 32 || func >= 8 {
            return None;
        }
        let off = (u64::from(bus - self.bus_start) << 20)
            | (u64::from(dev) << 15)
            | (u64::from(func) << 12);
        if off.checked_add(PAGE)? > self.ecam.len {
            return None;
        }
        self.ecam.base.checked_add(off)
    }
}

/// IOMMU de ARM (SMMUv3, `arm,smmu-v3`) que traduce el DMA del controlador
/// PCI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Smmu {
    /// Registros (dos páginas de 64 KiB).
    pub regs: Region,
    /// Cómo se pasa del identificador PCI (bus, dispositivo y función) al
    /// número de stream del SMMU (`iommu-map` del controlador PCI).
    pub map: SidMap,
}

/// Una entrada de `iommu-map`: los identificadores PCI
/// `rid_base..rid_base + len` van a los streams `sid_base..`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SidMap {
    /// Primer identificador PCI.
    pub rid_base: u32,
    /// Stream del primero.
    pub sid_base: u32,
    /// Cuántos.
    pub len: u32,
}

impl SidMap {
    /// Stream de un identificador PCI, si lo cubre la entrada.
    pub fn sid(&self, rid: u16) -> Option<u32> {
        let off = (rid as u32).checked_sub(self.rid_base)?;
        if off >= self.len {
            return None;
        }
        self.sid_base.checked_add(off)
    }
}

/// Lee `iommu-map` (entradas de 4 celdas: rid, phandle, sid, largo) y
/// devuelve la primera que apunta al nodo con `phandle`.
pub fn iommu_map(prop: &[u8], phandle: u32) -> Option<SidMap> {
    for e in prop.as_chunks::<16>().0 {
        let cell = |i: usize| read_cells(e.get(4 * i..)?, 1).map(|v| v as u32);
        if cell(1)? == phandle {
            return Some(SidMap {
                rid_base: cell(0)?,
                sid_base: cell(2)?,
                len: cell(3)?,
            });
        }
    }
    None
}

/// Lo que el kernel necesita del device tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Platform {
    /// UART PL011 de la consola.
    pub uart: Option<Region>,
    /// GICv2: distribuidor.
    pub gicd: Option<Region>,
    /// GICv2: interfaz de CPU.
    pub gicc: Option<Region>,
    /// Controlador PCI.
    pub pci: Option<PciHost>,
    /// Líneas INTx de PCI hacia el GIC (`interrupt-map` del controlador).
    pub intx: Option<crate::irq::IntxMap>,
    /// SMMU que traduce el DMA del controlador PCI, si hay.
    pub smmu: Option<Smmu>,
    /// Generador de números al azar por hardware (el RNG200 de la
    /// Raspberry Pi 4, `brcm,bcm2711-rng200`).
    pub rng: Option<Region>,
    /// Semilla aleatoria del firmware (`/chosen/rng-seed`), hasta 64 bytes.
    pub rng_seed: [u8; 64],
    /// Cuántos bytes de `rng_seed` vinieron del firmware.
    pub rng_seed_len: usize,
    /// Ethernet GENET de la Raspberry Pi 4.
    pub genet: Option<Genet>,
}

/// Controladores GICv2 que entiende el kernel.
const GIC_COMPATIBLE: [&str; 3] = ["arm,gic-400", "arm,cortex-a15-gic", "arm,cortex-a7-gic"];

impl Platform {
    /// Lee el device tree. Lo que falta o no se entiende queda en `None`;
    /// validar las regiones es trabajo de quien las mapea
    /// ([`mmio_allowed`]).
    pub fn from_fdt(fdt: &Fdt<'_>) -> Platform {
        let mut p = Platform {
            uart: None,
            gicd: None,
            gicc: None,
            pci: None,
            intx: None,
            smmu: None,
            rng: None,
            rng_seed: [0; 64],
            rng_seed_len: 0,
            genet: None,
        };
        let region = |r: (u64, u64)| Region {
            base: r.0,
            len: r.1,
        };
        let chosen = fdt.find_path(b"/chosen");
        // Consola: la de `stdout-path` si es un PL011 (`find_path` resuelve
        // el alias y saca las opciones, como en `serial0:115200n8`); si no,
        // el primero habilitado. En la Raspberry Pi 4, `serial0` es el
        // mini-UART salvo con el overlay `miniuart-bt` (el que usa el
        // firmware UEFI de pftf), que se lo da al PL011.
        let stdout = chosen
            .and_then(|c| c.prop(b"stdout-path"))
            .and_then(|v| v.split(|&c| c == 0).next())
            .and_then(|path| fdt.find_path(path))
            .filter(|n| n.is_compatible("arm,pl011") && enabled(n));
        p.uart = stdout
            .or_else(|| {
                fdt.nodes()
                    .find(|n| n.is_compatible("arm,pl011") && enabled(n))
            })
            .and_then(|n| n.reg(0))
            .map(region);
        let gic = GIC_COMPATIBLE.iter().find_map(|c| fdt.find_compatible(c));
        if let Some(gic) = &gic {
            p.gicd = gic.reg(0).map(region);
            p.gicc = gic.reg(1).map(region);
        }
        let pci = fdt.find_compatible("pci-host-ecam-generic");
        p.pci = pci.as_ref().and_then(pci_host);
        p.intx = match (&pci, &gic) {
            (Some(pci), Some(gic)) => intx_map(pci, gic),
            _ => None,
        };
        // El SMMU que nombra el `iommu-map` del controlador PCI.
        if let (Some(pci), Some(smmu)) = (&pci, fdt.find_compatible("arm,smmu-v3")) {
            let map =
                prop_u32(&smmu, b"phandle").and_then(|ph| iommu_map(pci.prop(b"iommu-map")?, ph));
            if let (Some(regs), Some(map)) = (smmu.reg(0), map) {
                p.smmu = Some(Smmu {
                    regs: region(regs),
                    map,
                });
            }
        }
        p.rng = fdt
            .nodes()
            .find(|n| n.is_compatible("brcm,bcm2711-rng200") && enabled(n))
            .and_then(|n| n.reg(0))
            .map(region);
        if let Some(seed) = chosen.and_then(|c| c.prop(b"rng-seed")) {
            let n = seed.len().min(p.rng_seed.len());
            p.rng_seed[..n].copy_from_slice(&seed[..n]);
            p.rng_seed_len = n;
        }
        p.genet = genet(fdt, gic.as_ref());
        p
    }
}

/// Compatibles de la GENET v5 que entiende el driver.
const GENET_COMPATIBLE: [&str; 2] = ["brcm,bcm2711-genet-v5", "brcm,genet-v5"];

/// La GENET habilitada, si hay.
fn genet(fdt: &Fdt<'_>, gic: Option<&crate::fdt::Node<'_>>) -> Option<Genet> {
    let node = fdt
        .nodes()
        .find(|n| GENET_COMPATIBLE.iter().any(|c| n.is_compatible(c)) && enabled(n))?;
    let (base, len) = node.reg(0)?;
    // La primera interrupción, si va al GIC como SPI (tres celdas: tipo,
    // número, flags; tipo 0 es SPI). El padre de interrupciones de la
    // GENET en la Pi 4 es el GIC de la raíz.
    let irq = gic
        .and_then(|g| (prop_u32(g, b"#interrupt-cells")? == 3).then_some(()))
        .and_then(|_| {
            let v = node.prop(b"interrupts")?;
            let kind = read_cells(v, 1)?;
            let spi = read_cells(v.get(4..)?, 1)?;
            (kind == 0 && spi <= 987).then_some(32 + spi as u32)
        });
    let mac = node
        .prop(b"local-mac-address")
        .or_else(|| node.prop(b"mac-address"))
        .and_then(|v| <[u8; 6]>::try_from(v).ok())
        .filter(|m| m != &[0; 6]);
    let phy_addr = prop_u32(&node, b"phy-handle")
        .and_then(|ph| fdt.nodes().find(|n| prop_u32(n, b"phandle") == Some(ph)))
        .and_then(|phy| read_cells(phy.prop(b"reg")?, 1))
        .filter(|&a| a < 32)
        .unwrap_or(1) as u8;
    Some(Genet {
        regs: Region { base, len },
        irq,
        mac,
        phy_addr,
        phy_mode: node.prop(b"phy-mode").and_then(PhyMode::from_dt),
    })
}

/// ¿Está habilitado el nodo? (Sin `status`, o `okay`.)
fn enabled(n: &crate::fdt::Node<'_>) -> bool {
    n.prop(b"status")
        .is_none_or(|v| v.split(|&c| c == 0).next() == Some(b"okay".as_slice()))
}

/// Una propiedad de una celda.
fn prop_u32(n: &crate::fdt::Node<'_>, name: &[u8]) -> Option<u32> {
    read_cells(n.prop(name)?, 1).map(|v| v as u32)
}

/// `interrupt-map` del controlador PCI, si apunta al GIC.
fn intx_map(pci: &crate::fdt::Node<'_>, gic: &crate::fdt::Node<'_>) -> Option<crate::irq::IntxMap> {
    let layout = crate::irq::IntxLayout {
        child_addr: pci.own_cells().0,
        child_int: prop_u32(pci, b"#interrupt-cells")?,
        parent_addr: prop_u32(gic, b"#address-cells").unwrap_or(0),
        parent_int: prop_u32(gic, b"#interrupt-cells")?,
    };
    crate::irq::parse_intx_map(
        pci.prop(b"interrupt-map")?,
        pci.prop(b"interrupt-map-mask")?,
        layout,
        prop_u32(gic, b"phandle")?,
    )
}

/// Espacio de un rango PCI (bits 24..=25 de la primera celda).
const PCI_SPACE_IO: u32 = 1;

fn pci_host(node: &crate::fdt::Node<'_>) -> Option<PciHost> {
    let ecam = node.reg(0)?;
    let (bus_start, bus_end) = match node.prop(b"bus-range") {
        Some(v) => (read_cells(v, 1)?, read_cells(v.get(4..)?, 1)?),
        None => (0, 255),
    };
    if bus_start > bus_end || bus_end > 255 {
        return None;
    }
    let (cac, csc) = node.own_cells();
    let (pac, _) = node.parent_cells();
    if cac != 3 {
        return None;
    }
    let mut io = None;
    if let Some(ranges) = node.prop(b"ranges") {
        let entry = 4 * (cac as usize + pac as usize + csc as usize);
        for e in ranges.chunks_exact(entry) {
            let hi = read_cells(e, 1)? as u32;
            if (hi >> 24) & 3 != PCI_SPACE_IO {
                continue;
            }
            let bus = read_cells(e.get(4..)?, 2)?;
            let cpu = read_cells(e.get(12..)?, pac)?;
            let len = read_cells(e.get(12 + 4 * pac as usize..)?, csc)?;
            io = Some(IoWindow { cpu, bus, len });
            break;
        }
    }
    Some(PciHost {
        ecam: Region {
            base: ecam.0,
            len: ecam.1,
        },
        bus_start: bus_start as u8,
        bus_end: bus_end as u8,
        io,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qemu_virt_platform() {
        let b = include_bytes!("../tests/data/qemu-virt.dtb");
        let p = Platform::from_fdt(&Fdt::new(b).unwrap());
        assert_eq!(
            p.uart,
            Some(Region {
                base: 0x0900_0000,
                len: 0x1000
            })
        );
        assert_eq!(p.gicd.map(|r| r.base), Some(0x0800_0000));
        assert_eq!(p.gicc.map(|r| r.base), Some(0x0801_0000));
        let pci = p.pci.unwrap();
        assert_eq!(pci.ecam.base, 0x40_1000_0000);
        assert_eq!((pci.bus_start, pci.bus_end), (0, 255));
        assert_eq!(
            pci.io,
            Some(IoWindow {
                cpu: 0x3eff_0000,
                bus: 0,
                len: 0x1_0000
            })
        );
        assert_eq!(pci.config_addr(0, 1, 0), Some(0x40_1000_8000));
        assert_eq!(pci.config_addr(0, 32, 0), None);
        // INTx: el swizzle de QEMU (SPI 3 + (ranura + pin - 1) % 4).
        let intx = p.intx.unwrap();
        assert_eq!(intx.len, 16);
        assert_eq!(intx.lookup(0, 1, 0, 1), Some(32 + 4));
        assert_eq!(intx.lookup(0, 3, 0, 2), Some(35)); // 32 + 3 + (3 + 2 - 1) % 4
        assert_eq!(p.rng_seed_len, 32);
        assert_eq!(p.rng, None);
        // Ninguna región se solapa con la RAM de QEMU (256 MiB en 1 GiB).
        let ram = [Region {
            base: 0x4000_0000,
            len: 0x1000_0000,
        }];
        for r in [p.uart, p.gicd, p.gicc, Some(pci.ecam)] {
            assert!(mmio_allowed(r.unwrap(), &ram));
        }
    }

    /// La consola de una Raspberry Pi 4: `stdout-path` con opciones
    /// (`serial0:115200n8`) y un alias a un PL011 que no es el primero del
    /// árbol; si no, el primero habilitado (no uno con `status = "disabled"`).
    #[test]
    fn pi4_console_and_rng() {
        use crate::fdt::tests::Builder;
        let tree = |serial0: &[u8], stdout: &[u8]| {
            Builder::new()
                .begin("")
                .cells("#address-cells", &[2])
                .cells("#size-cells", &[1])
                .begin("aliases")
                .prop("serial0", serial0)
                .end()
                .begin("chosen")
                .prop("stdout-path", stdout)
                .end()
                .begin("soc")
                .cells("#address-cells", &[1])
                .cells("#size-cells", &[1])
                .cells("ranges", &[0x7e00_0000, 0, 0xfe00_0000, 0x0180_0000])
                .begin("serial@7e201400")
                .prop("compatible", b"arm,pl011\0arm,primecell\0")
                .cells("reg", &[0x7e20_1400, 0x200])
                .prop("status", b"disabled\0")
                .end()
                .begin("serial@7e201600")
                .prop("compatible", b"arm,pl011\0arm,primecell\0")
                .cells("reg", &[0x7e20_1600, 0x200])
                .end()
                .begin("serial@7e215040")
                .prop("compatible", b"brcm,bcm2835-aux-uart\0")
                .cells("reg", &[0x7e21_5040, 0x40])
                .end()
                .begin("serial@7e201000")
                .prop("compatible", b"arm,pl011\0arm,primecell\0")
                .cells("reg", &[0x7e20_1000, 0x200])
                .prop("status", b"okay\0")
                .end()
                .begin("rng@7e104000")
                .prop("compatible", b"brcm,bcm2711-rng200\0")
                .cells("reg", &[0x7e10_4000, 0x28])
                .end()
                .end()
                .end()
                .build()
        };
        let uart = |b: &[u8]| Platform::from_fdt(&Fdt::new(b).unwrap()).uart;
        let uart0 = Some(Region {
            base: 0xfe20_1000,
            len: 0x200,
        });
        // Con `miniuart-bt` (pftf): `serial0` es el PL011.
        let b = tree(b"/soc/serial@7e201000\0", b"serial0:115200n8\0");
        assert_eq!(uart(&b), uart0);
        // El generador por hardware, traducido por los `ranges` del bus.
        assert_eq!(
            Platform::from_fdt(&Fdt::new(&b).unwrap()).rng,
            Some(Region {
                base: 0xfe10_4000,
                len: 0x28
            })
        );
        // Si `serial0` no es un PL011 (sin el overlay, es el mini-UART): el
        // primer PL011 habilitado, no el deshabilitado.
        let b = tree(b"/soc/serial@7e215040\0", b"serial0:115200n8\0");
        assert_eq!(
            uart(&b),
            Some(Region {
                base: 0xfe20_1600,
                len: 0x200
            })
        );
    }

    #[test]
    fn qemu_virt_smmu() {
        // `-M virt,iommu=smmuv3`.
        let b = include_bytes!("../tests/data/qemu-virt-smmu.dtb");
        let p = Platform::from_fdt(&Fdt::new(b).unwrap());
        let smmu = p.smmu.unwrap();
        assert_eq!(
            smmu.regs,
            Region {
                base: 0x905_0000,
                len: 0x2_0000
            }
        );
        assert_eq!(smmu.map.sid(0x20), Some(0x20));
        assert_eq!(smmu.map.sid(0xffff), Some(0xffff));
        let ram = [Region {
            base: 0x4000_0000,
            len: 0x1000_0000,
        }];
        assert!(mmio_allowed(smmu.regs, &ram));
        // Sin SMMU en el device tree, no hay.
        let b = include_bytes!("../tests/data/qemu-virt.dtb");
        assert_eq!(Platform::from_fdt(&Fdt::new(b).unwrap()).smmu, None);
    }

    #[test]
    fn mmio_rules() {
        let ram = [Region {
            base: 0x4000_0000,
            len: 0x1000,
        }];
        let r = |base, len| Region { base, len };
        assert!(mmio_allowed(r(0x3fff_f000, 0x1000), &ram));
        // Termina en el medio de la página anterior a la RAM: redondeada,
        // toca la RAM? No: llega justo hasta 0x4000_0000.
        assert!(mmio_allowed(r(0x3fff_ff00, 0x100), &ram));
        // Un byte de más ya toca la RAM.
        assert!(!mmio_allowed(r(0x3fff_ff00, 0x101), &ram));
        // Empieza en la página de la RAM aunque sea al final.
        assert!(!mmio_allowed(r(0x4000_0fff, 1), &ram));
        assert!(!mmio_allowed(r(0x5000_0000, 0), &ram));
        assert!(!mmio_allowed(r(u64::MAX - 10, 5), &ram));
        assert!(mmio_allowed(r(0x4000_1000, 0x10), &ram));
    }

    #[test]
    fn io_allocator() {
        let w = IoWindow {
            cpu: 0x3eff_0000,
            bus: 0,
            len: 0x1_0000,
        };
        let mut a = IoAllocator::new(&w).unwrap();
        assert_eq!(
            a.alloc(0x40),
            Some(Region {
                base: 0x1000,
                len: 0x40
            })
        );
        assert_eq!(
            a.alloc(0x100),
            Some(Region {
                base: 0x1100,
                len: 0x100
            })
        );
        assert_eq!(
            a.alloc(0x20),
            Some(Region {
                base: 0x1200,
                len: 0x20
            })
        );
        assert_eq!(a.alloc(3), None);
        assert_eq!(a.alloc(0x1_0000), None);
        assert!(IoAllocator::new(&IoWindow { bus: 0x1000, ..w }).is_none());
        assert_eq!(pio_offset(0x1000, 0x40, 0x3c, 4, 0x1_0000), Some(0x103c));
        assert_eq!(pio_offset(0x1000, 0x40, 0x3d, 4, 0x1_0000), None);
        assert_eq!(pio_offset(0xfffe, 0x40, 0, 4, 0x1_0000), None);
        assert_eq!(pio_offset(0x1000, 0x40, 0, 8, 0x1_0000), None);
    }

    /// La Ethernet de una Raspberry Pi 4 (como la describe el firmware UEFI
    /// de pftf): registros traducidos por los `ranges` del bus `scb`, la
    /// SPI 157, la MAC del firmware y el PHY 1 por `phy-handle`.
    #[test]
    fn pi4_genet() {
        use crate::fdt::tests::Builder;
        let tree = |status: &[u8], mac: &[u8], phy: u32| {
            Builder::new()
                .begin("")
                .cells("#address-cells", &[2])
                .cells("#size-cells", &[1])
                .begin("interrupt-controller@40041000")
                .prop("compatible", b"arm,gic-400\0")
                .cells("#interrupt-cells", &[3])
                .cells("reg", &[0, 0xff84_1000, 0x1000, 0, 0xff84_2000, 0x2000])
                .end()
                .begin("scb")
                .cells("#address-cells", &[2])
                .cells("#size-cells", &[1])
                .cells("ranges", &[0, 0x7c00_0000, 0, 0xfc00_0000, 0x0380_0000])
                .begin("ethernet@7d580000")
                .prop("compatible", b"brcm,bcm2711-genet-v5\0")
                .cells("reg", &[0, 0x7d58_0000, 0x1_0000])
                .cells("interrupts", &[0, 157, 4, 0, 158, 4])
                .prop("local-mac-address", mac)
                .prop("phy-mode", b"rgmii-rxid\0")
                .cells("phy-handle", &[7])
                .prop("status", status)
                .begin("mdio@e14")
                .prop("compatible", b"brcm,genet-mdio-v5\0")
                .cells("#address-cells", &[1])
                .cells("#size-cells", &[0])
                .begin("ethernet-phy@1")
                .cells("reg", &[phy])
                .cells("phandle", &[7])
                .end()
                .end()
                .end()
                .end()
                .end()
                .build()
        };
        let mac = [0xdc, 0xa6, 0x32, 0x01, 0x02, 0x03];
        let b = tree(b"okay\0", &mac, 1);
        let g = Platform::from_fdt(&Fdt::new(&b).unwrap()).genet.unwrap();
        assert_eq!(
            g.regs,
            Region {
                base: 0xfd58_0000,
                len: 0x1_0000
            }
        );
        assert_eq!(g.irq, Some(32 + 157));
        assert_eq!(g.mac, Some(mac));
        assert_eq!(g.phy_addr, 1);
        assert_eq!(g.phy_mode, Some(PhyMode::RgmiiRxid));
        let ram = [Region {
            base: 0,
            len: 0xfc00_0000,
        }];
        assert!(mmio_allowed(g.regs, &ram));
        // Otro PHY; una MAC en cero o de otro largo no cuenta.
        let b = tree(b"okay\0", &[0; 6], 3);
        let g = Platform::from_fdt(&Fdt::new(&b).unwrap()).genet.unwrap();
        assert_eq!((g.mac, g.phy_addr), (None, 3));
        let b = tree(b"okay\0", &mac[..4], 40);
        let g = Platform::from_fdt(&Fdt::new(&b).unwrap()).genet.unwrap();
        assert_eq!((g.mac, g.phy_addr), (None, 1));
        // Deshabilitada: no hay.
        let b = tree(b"disabled\0", &mac, 1);
        assert_eq!(Platform::from_fdt(&Fdt::new(&b).unwrap()).genet, None);
        // En QEMU no hay.
        let b = include_bytes!("../tests/data/qemu-virt.dtb");
        assert_eq!(Platform::from_fdt(&Fdt::new(b).unwrap()).genet, None);
        assert_eq!(PhyMode::from_dt(b"sgmii\0"), None);
        assert_eq!(PhyMode::from_dt(b"rgmii\0"), Some(PhyMode::Rgmii));
    }

    #[test]
    fn mmio_offsets() {
        assert_eq!(mmio_offset(0x1_0000, 0xfffc, 4), Some(0xfffc));
        assert_eq!(mmio_offset(0x1_0000, 0xfffe, 4), None); // desalineado
        assert_eq!(mmio_offset(0x1_0000, 0x1_0000, 4), None); // afuera
        assert_eq!(mmio_offset(0x1_0000, 0xffff, 1), Some(0xffff));
        assert_eq!(mmio_offset(0x1_0000, 0, 8), None);
        assert_eq!(mmio_offset(0x1_0000, u64::MAX - 1, 2), None);
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Con cualquier `iommu-map` de hasta dos entradas y cualquier
    /// identificador PCI: sin pánicos ni desbordes, y el stream que da está
    /// dentro del rango de la entrada.
    #[kani::proof]
    #[kani::unwind(3)]
    fn sid_map_any() {
        let b: [u8; 32] = kani::any();
        let n: usize = kani::any();
        kani::assume(n <= 32);
        if let Some(m) = iommu_map(&b[..n], kani::any()) {
            let rid: u16 = kani::any();
            if let Some(sid) = m.sid(rid) {
                assert!(rid as u32 >= m.rid_base && (rid as u32) - m.rid_base < m.len);
                assert!(sid == m.sid_base + (rid as u32 - m.rid_base));
            }
        }
    }

    fn any_region() -> Region {
        Region {
            base: kani::any(),
            len: kani::any(),
        }
    }

    /// Si `mmio_allowed` acepta una región, ningún byte de las páginas que
    /// mapea el kernel cae en la RAM.
    #[kani::proof]
    fn mmio_never_touches_ram() {
        let dev = any_region();
        let ram = [any_region(), any_region()];
        if mmio_allowed(dev, &ram) {
            let r = dev.page_rounded().unwrap();
            // Las páginas cubren el dispositivo entero.
            assert!(r.base <= dev.base && dev.end().unwrap() <= r.end().unwrap());
            let x: u64 = kani::any();
            kani::assume(x >= r.base && x - r.base < r.len);
            for m in ram {
                assert!(!(x >= m.base && x - m.base < m.len));
            }
        }
    }

    /// Un paso del asignador de E/S, desde cualquier estado alcanzable y
    /// con cualquier tamaño: el rango entregado empieza en o después de
    /// `next`, termina justo en el `next` nuevo, está alineado a su tamaño
    /// y cabe en la ventana y en 16 bits. Por inducción, todos los rangos
    /// entregados son disjuntos: cada uno queda por debajo de `next`, y el
    /// siguiente empieza en o después de él.
    #[kani::proof]
    fn io_ranges_disjoint() {
        let w = IoWindow {
            cpu: kani::any(),
            bus: 0,
            len: kani::any(),
        };
        let Some(mut a) = IoAllocator::new(&w) else {
            return;
        };
        // Invariante (lo mantienen `new` y `alloc`):
        // IO_FIRST <= next <= IO_LIMIT.
        let next: u64 = kani::any();
        kani::assume(next >= IO_FIRST && next <= IO_LIMIT);
        a.next = next;
        let size: u64 = kani::any();
        match a.alloc(size) {
            Some(r) => {
                let end = r.end().unwrap();
                assert!(r.base >= next && end == a.next_free());
                assert!(r.len == size && r.base & (size - 1) == 0);
                assert!(end <= w.len && end <= IO_LIMIT);
            }
            None => assert!(a.next_free() == next),
        }
    }

    /// Dos rangos seguidos (caso concreto del argumento de inducción, con
    /// tamaños cualesquiera de hasta 16 bits) no se solapan.
    #[kani::proof]
    fn io_two_ranges_disjoint() {
        let mut a = IoAllocator {
            next: IO_FIRST,
            end: IO_LIMIT,
        };
        let (s1, s2): (u64, u64) = (kani::any(), kani::any());
        kani::assume(s1 <= IO_LIMIT && s2 <= IO_LIMIT);
        if let (Some(x), Some(y)) = (a.alloc(s1), a.alloc(s2)) {
            assert!(!x.overlaps(&y));
        }
    }

    /// Un acceso que acepta `pio_offset` cae entero en el rango y en la
    /// ventana.
    #[kani::proof]
    fn pio_access_in_range() {
        let (base, len, off, width, wlen): (u64, u64, u64, u64, u64) = (
            kani::any(),
            kani::any(),
            kani::any(),
            kani::any(),
            kani::any(),
        );
        if let Some(at) = pio_offset(base, len, off, width, wlen) {
            assert!(at >= base && at + width <= base + len);
            assert!(at + width <= wlen);
        }
    }

    /// Un acceso que acepta `mmio_offset` cae entero en la región y está
    /// alineado a su ancho (1, 2 o 4 bytes).
    #[kani::proof]
    fn mmio_access_in_range() {
        let (len, off, width): (u64, u64, u64) = (kani::any(), kani::any(), kani::any());
        if let Some(at) = mmio_offset(len, off, width) {
            assert!(at == off && matches!(width, 1 | 2 | 4));
            assert!(at % width == 0 && at + width <= len);
        }
    }

    /// La dirección de configuración de cualquier función cae, con su
    /// página entera, dentro de la región ECAM.
    #[kani::proof]
    fn ecam_addr_in_region() {
        let h = PciHost {
            ecam: any_region(),
            bus_start: kani::any(),
            bus_end: kani::any(),
            io: None,
        };
        let (b, d, f): (u8, u8, u8) = (kani::any(), kani::any(), kani::any());
        if let Some(a) = h.config_addr(b, d, f) {
            assert!(a >= h.ecam.base && a - h.ecam.base + PAGE <= h.ecam.len);
        }
    }
}
