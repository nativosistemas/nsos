//! IOMMU de Intel (VT-d): cada dispositivo PCI solo hace DMA a los objetos
//! `Memory` que el kernel creó para él.
//!
//! Diseño demostrado en `verification/lean/Nsos/Iommu.lean`
//! (`dma_only_own`). Al arrancar, el kernel busca la tabla DMAR de ACPI
//! (`nsos_kcore::acpi`), arma una tabla raíz vacía en cada unidad y prende la
//! traducción: desde ahí, todo dispositivo sin dominio queda sin DMA. Cuando
//! el kernel le entrega a un driver un objeto para DMA, lo mapea en el
//! dominio del dispositivo ([`attach`]) con la dirección física como dirección
//! de DMA, así el driver no cambia. El dominio guarda una referencia al
//! objeto: sus marcos no se liberan mientras el dispositivo los alcance
//! (`inDom` en el modelo). Cuando solo el dominio lo referencia (su driver
//! terminó), [`reclaim`] lo quita, vacía la IOTLB y recién ahí lo libera.
//!
//! **Interrupciones** (`verification/lean/Nsos/IntRemap.lean`): una escritura
//! de un dispositivo en `0xFEE00000` es una interrupción, no DMA, y no pasa
//! por las tablas del dominio. Con el remapeo prendido, el formato
//! compatible (el vector en el mensaje) queda bloqueado, y el remapeable
//! solo vale con una entrada de la tabla de remapeo cuyo origen coincida.
//! El kernel solo escribe entradas para las líneas del IOAPIC, con el IOAPIC
//! de origen: ningún otro dispositivo dispara interrupciones. Las
//! invalidaciones van por la cola de invalidación (la de las entradas de
//! remapeo no tiene registro).
//!
//! El formato de las entradas está en `nsos_kcore::vtd` (Kani).
//!
//! # Invariantes (`unsafe`)
//! - Los registros de cada unidad están en la página que dice la DMAR,
//!   mapeada sin caché con `mm::map_mmio`; se leen y escriben con accesos
//!   volátiles de 32 y 64 bits, como pide la especificación.
//! - Las tablas (raíz, contexto, segundo nivel, remapeo de interrupciones)
//!   y la cola de invalidación son marcos del kernel reservados con
//!   `pmm::alloc_frame` (en cero), accedidos por el HHDM. Solo se escriben
//!   con el lock de [`IOMMU`] tomado; una tabla de segundo nivel o de
//!   contexto que queda vacía se libera recién después de invalidar.
//! - Las tablas ACPI se leen con `mm::map_mmio` y copias volátiles: el
//!   contenido lo valida `nsos_kcore::acpi` sin confiar en él.

use super::time::now_ns as time_ns;
use crate::cell::MemObj;
use crate::kprintln;
use crate::mm::{self, phys_to_virt, pmm, PhysAddr};
use crate::pci::Device;
use crate::sync::IrqSpinLock;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicBool, Ordering};
use nsos_kcore::{acpi, vtd};

// Registros (VT-d 4.1, 11.4).
const CAP: usize = 0x08;
const ECAP: usize = 0x10;
const GCMD: usize = 0x18;
const GSTS: usize = 0x1c;
const RTADDR: usize = 0x20;
const CCMD: usize = 0x28;
const FSTS: usize = 0x34;
const IQT: usize = 0x88;
const IQA: usize = 0x90;
const IRTA: usize = 0xb8;

const GCMD_TE: u32 = 1 << 31;
const GCMD_SRTP: u32 = 1 << 30;
const GCMD_WBF: u32 = 1 << 27;
const GCMD_QIE: u32 = 1 << 26;
const GCMD_IRE: u32 = 1 << 25;
const GCMD_SIRTP: u32 = 1 << 24;
const CAP_RWBF: u64 = 1 << 4;
const ECAP_QI: u64 = 1 << 1;
const ECAP_IR: u64 = 1 << 3;
/// Entradas de la tabla de remapeo: una página (256 de 16 bytes, `S` = 7).
const IRT_ENTRIES: u64 = 256;
/// Descriptores de la cola de invalidación: una página (`QS` = 0).
const QI_ENTRIES: u64 = 256;

/// Una unidad de remapeo.
struct Unit {
    regs: usize,
    cap: u64,
    ecap: u64,
    levels: u8,
    /// Tabla raíz (256 entradas de 16 bytes).
    root: PhysAddr,
    domains: Vec<Domain>,
    /// Lo que el kernel tiene prendido en `GCMD` (TE, QIE, IRE).
    gcmd: u32,
    /// Cola de invalidación, si la unidad la tiene y está prendida.
    qi: Option<Qi>,
    /// Tabla de remapeo de interrupciones, si está prendido.
    irt: Option<PhysAddr>,
}

/// Cola de invalidación: una página de descriptores y una palabra donde el
/// IOMMU escribe al terminar.
struct Qi {
    queue: PhysAddr,
    tail: u64,
    status: PhysAddr,
}

/// El dominio de un dispositivo: sus tablas de segundo nivel y los objetos
/// que tiene mapeados (la referencia los mantiene vivos).
struct Domain {
    dev: Device,
    id: u16,
    slpt: PhysAddr,
    objs: Vec<Arc<MemObj>>,
}

struct Iommu {
    dmar: acpi::Dmar,
    units: Vec<(u64, Unit)>,
}

static IOMMU: IrqSpinLock<Option<Iommu>> = IrqSpinLock::new(None);

/// ¿Lista la DMAR el origen de algún IOAPIC?
static HAVE_IOAPIC: AtomicBool = AtomicBool::new(false);

/// Copia `len` bytes de memoria física (tablas ACPI).
fn read_phys(phys: u64, len: usize) -> Vec<u8> {
    let v = mm::map_mmio(phys, len as u64) as *const u8;
    // SAFETY: rango recién mapeado por `map_mmio`; lectura volátil byte a byte.
    (0..len)
        .map(|i| unsafe { read_volatile(v.add(i)) })
        .collect()
}

/// Lee una tabla ACPI entera (como mucho 64 KiB) y la valida.
fn read_table(phys: u64) -> Option<Vec<u8>> {
    let len = acpi::table_len(&read_phys(phys, acpi::HEADER_LEN))?;
    if len > 64 * 1024 {
        return None;
    }
    let b = read_phys(phys, len);
    acpi::table(&b)?;
    Some(b)
}

/// Busca la DMAR desde el RSDP que entrega Limine.
fn find_dmar() -> Option<acpi::Dmar> {
    let rsdp_phys = crate::boot::limine::RSDP.response()?.phys();
    let hhdm = mm::phys_to_virt(0);
    // Por si una versión vieja de Limine la da en el HHDM.
    let rsdp_phys = if rsdp_phys >= hhdm {
        rsdp_phys - hhdm
    } else {
        rsdp_phys
    };
    let r = acpi::rsdp(&read_phys(rsdp_phys, acpi::RSDP_LEN))?;
    let (root, wide) = match r.xsdt {
        Some(x) => (x, true),
        None => (r.rsdt as u64, false),
    };
    let root = read_table(root)?;
    let root = acpi::table(&root)?;
    for addr in acpi::entries(&root, wide) {
        let Some(t) = read_table(addr) else { continue };
        if t.get(..4) == Some(b"DMAR") {
            return acpi::dmar(&acpi::table(&t)?);
        }
    }
    None
}

impl Unit {
    fn r32(&self, off: usize) -> u32 {
        // SAFETY: registro de la unidad (ver invariantes).
        unsafe { read_volatile((self.regs + off) as *const u32) }
    }
    fn w32(&self, off: usize, v: u32) {
        // SAFETY: ídem.
        unsafe { write_volatile((self.regs + off) as *mut u32, v) }
    }
    fn r64(&self, off: usize) -> u64 {
        // SAFETY: ídem.
        unsafe { read_volatile((self.regs + off) as *const u64) }
    }
    fn w64(&self, off: usize, v: u64) {
        // SAFETY: ídem.
        unsafe { write_volatile((self.regs + off) as *mut u64, v) }
    }

    /// Espera hasta que `done` sea cierto (como mucho un segundo).
    fn wait(&self, what: &str, done: impl Fn(&Unit) -> bool) {
        let t0 = time_ns();
        while !done(self) {
            if time_ns() - t0 > 1_000_000_000 {
                panic!("iommu: la unidad no respondió a {}", what);
            }
            core::hint::spin_loop();
        }
    }

    /// Prende o apaga algo de `GCMD` (TE, QIE, IRE) y espera su estado.
    fn command(&mut self, bit: u32, on: bool) {
        self.gcmd = if on {
            self.gcmd | bit
        } else {
            self.gcmd & !bit
        };
        self.w32(GCMD, self.gcmd);
        self.wait("GCMD", |u| (u.r32(GSTS) & bit != 0) == on);
    }

    /// Manda un comando de un disparo (SRTP, SIRTP) y espera su estado.
    fn oneshot(&self, bit: u32) {
        self.w32(GCMD, self.gcmd | bit);
        self.wait("GCMD", |u| u.r32(GSTS) & bit != 0);
    }

    /// Manda descriptores por la cola de invalidación y espera que el IOMMU
    /// los termine (con un descriptor de espera al final).
    fn submit(&mut self, descs: &[(u64, u64)]) {
        let qi = self.qi.as_ref().expect("cola de invalidación apagada");
        let (queue, status) = (qi.queue, qi.status);
        let mut tail = qi.tail;
        // SAFETY: palabra de estado de la cola (ver invariantes).
        unsafe { write_volatile(phys_to_virt(status) as *mut u32, 0) };
        for &(lo, hi) in descs.iter().chain(&[vtd::qi_wait(status, 1)]) {
            self.store(queue + tail * 16, lo);
            self.store(queue + tail * 16 + 8, hi);
            tail = (tail + 1) % QI_ENTRIES;
        }
        self.qi.as_mut().expect("ídem").tail = tail;
        self.w64(IQT, tail * 16);
        self.wait("la cola de invalidación", |u| {
            let p = phys_to_virt(status) as *const u32;
            if u.ecap & 1 == 0 {
                // SAFETY: `clflush` de una dirección mapeada.
                unsafe { core::arch::asm!("clflush [{}]", in(reg) p, options(nostack)) };
            }
            // SAFETY: ídem.
            unsafe { read_volatile(p) == 1 }
        });
    }

    /// Después de cambiar tablas: vacía el búfer de escritura (si la unidad
    /// lo pide), la caché de contexto y la IOTLB enteras.
    fn invalidate(&mut self) {
        if self.cap & CAP_RWBF != 0 {
            self.w32(GCMD, self.gcmd | GCMD_WBF);
            self.wait("WBF", |u| u.r32(GSTS) & GCMD_WBF == 0);
        }
        if self.qi.is_some() {
            self.submit(&[vtd::QI_CONTEXT_GLOBAL, vtd::QI_IOTLB_GLOBAL]);
            return;
        }
        // Sin cola: por registros. Caché de contexto, global (ICC, CIRG = 01).
        self.w64(CCMD, 1 << 63 | 1 << 61);
        self.wait("CCMD", |u| u.r64(CCMD) & 1 << 63 == 0);
        // IOTLB, global (IVT, IIRG = 001), vaciando lecturas y escrituras.
        let iotlb = ((self.ecap >> 8) & 0x3ff) as usize * 16 + 8;
        self.w64(iotlb, 1 << 63 | 1 << 60 | 1 << 49 | 1 << 48);
        self.wait("IOTLB", |u| u.r64(iotlb) & 1 << 63 == 0);
    }

    /// Prende la cola de invalidación (si la unidad la tiene).
    fn enable_qi(&mut self) {
        if self.ecap & ECAP_QI == 0 {
            return;
        }
        let queue = pmm::alloc_frame().expect("sin marcos para el IOMMU");
        let status = pmm::alloc_frame().expect("sin marcos para el IOMMU");
        self.w64(IQT, 0);
        self.w64(IQA, queue); // QS = 0: 256 descriptores
        self.qi = Some(Qi {
            queue,
            tail: 0,
            status,
        });
        self.command(GCMD_QIE, true);
    }

    /// Prende el remapeo de interrupciones con la tabla vacía y el formato
    /// compatible bloqueado (`CFI` apagado): desde acá, ningún dispositivo
    /// dispara interrupciones hasta que el kernel escriba una entrada.
    fn enable_ir(&mut self) -> bool {
        if self.ecap & ECAP_IR == 0 || self.qi.is_none() || !HAVE_IOAPIC.load(Ordering::Relaxed) {
            return false;
        }
        let irt = pmm::alloc_frame().expect("sin marcos para el IOMMU");
        self.w64(IRTA, vtd::irta(irt, 7));
        self.oneshot(GCMD_SIRTP);
        self.submit(&[vtd::QI_IEC_GLOBAL]);
        self.irt = Some(irt);
        self.command(GCMD_IRE, true);
        true
    }

    /// Escribe la entrada `i` de la tabla de remapeo y vacía la caché de
    /// entradas.
    fn set_irte(&mut self, i: u64, e: (u64, u64)) {
        let irt = self.irt.expect("remapeo apagado");
        assert!(i < IRT_ENTRIES);
        // La parte alta (origen) primero: la entrada vale con el bit de
        // presente de la baja.
        self.store(irt + i * 16 + 8, e.1);
        self.store(irt + i * 16, e.0);
        self.submit(&[vtd::QI_IEC_GLOBAL]);
    }

    /// Escribe en memoria de tablas y la empuja a RAM si la unidad no ve la
    /// caché de la CPU (`ECAP.C` = 0).
    fn store(&self, addr: PhysAddr, v: u64) {
        let p = phys_to_virt(addr) as *mut u64;
        // SAFETY: entrada de una tabla del IOMMU (ver invariantes).
        unsafe { write_volatile(p, v) };
        if self.ecap & 1 == 0 {
            // SAFETY: `clflush` de una dirección mapeada; no cambia memoria.
            unsafe { core::arch::asm!("clflush [{}]", in(reg) p, options(nostack)) };
        }
    }

    fn load(addr: PhysAddr) -> u64 {
        // SAFETY: ídem.
        unsafe { read_volatile(phys_to_virt(addr) as *const u64) }
    }

    /// Dominio del dispositivo, creándolo si hace falta (tabla de contexto
    /// de su bus, entrada de contexto, raíz de segundo nivel).
    fn domain(&mut self, dev: Device) -> Option<usize> {
        if let Some(i) = self.domains.iter().position(|d| d.dev == dev) {
            return Some(i);
        }
        // El menor identificador libre (el 0 no se usa).
        let id = (1..=u16::MAX).find(|i| self.domains.iter().all(|d| d.id != *i))?;
        let re = self.root + dev.bus as u64 * 16;
        let mut ctx = Self::load(re);
        if ctx & 1 == 0 {
            let t = pmm::alloc_frame()?;
            self.store(re + 8, 0);
            self.store(re, vtd::root_entry(t));
            ctx = vtd::root_entry(t);
        }
        let slpt = pmm::alloc_frame()?;
        let ce = vtd::sl_addr(ctx) + (dev.dev as u64 * 8 + dev.func as u64) * 16;
        let (lo, hi) = vtd::context_entry(slpt, id, self.levels);
        // La parte alta primero: la entrada se vuelve válida con el bit de
        // presente de la baja.
        self.store(ce + 8, hi);
        self.store(ce, lo);
        self.domains.push(Domain {
            dev,
            id,
            slpt,
            objs: Vec::new(),
        });
        Some(self.domains.len() - 1)
    }

    /// Mapea la página `phys` (lectura y escritura) en las tablas de
    /// segundo nivel con raíz `slpt`, con `phys` como dirección de DMA.
    fn map_page(&self, slpt: PhysAddr, phys: PhysAddr) -> Option<()> {
        if phys >= vtd::iova_limit(self.levels) {
            return None;
        }
        let mut table = slpt;
        let mut level = self.levels;
        while level > 1 {
            let e = table + vtd::index(phys, level) as u64 * 8;
            let cur = Self::load(e);
            table = if vtd::sl_present(cur) {
                vtd::sl_addr(cur)
            } else {
                let t = pmm::alloc_frame()?;
                self.store(e, vtd::sl_entry(t, true, true));
                t
            };
            level -= 1;
        }
        self.store(
            table + vtd::index(phys, 1) as u64 * 8,
            vtd::sl_entry(phys, true, true),
        );
        Some(())
    }

    /// ¿No tiene ninguna entrada presente la tabla `t` de `n` palabras de
    /// 64 bits (de a `step`)?
    fn empty(t: PhysAddr, n: u64, step: u64) -> bool {
        (0..n).all(|i| Self::load(t + i * 8 * step) & 3 == 0)
    }

    /// Quita la página `phys` de las tablas con raíz `slpt`. Las tablas que
    /// quedan vacías se desenganchan y van a `free` (se liberan después de
    /// invalidar la IOTLB, no antes).
    fn unmap_page(&self, slpt: PhysAddr, phys: PhysAddr, free: &mut Vec<PhysAddr>) {
        // Camino: la entrada de cada nivel, de la raíz a la hoja.
        let mut path = [0u64; 4];
        let mut table = slpt;
        let mut level = self.levels;
        loop {
            let e = table + vtd::index(phys, level) as u64 * 8;
            path[level as usize - 1] = e;
            if level == 1 {
                break;
            }
            let cur = Self::load(e);
            if !vtd::sl_present(cur) {
                return;
            }
            table = vtd::sl_addr(cur);
            level -= 1;
        }
        self.store(path[0], 0);
        // De abajo hacia arriba, mientras la tabla quede vacía (la raíz no).
        for l in 1..self.levels as usize {
            let t = path[l - 1] & !0xfff;
            if !Self::empty(t, vtd::ENTRIES as u64, 1) {
                break;
            }
            self.store(path[l], 0);
            free.push(t);
        }
    }

    /// Quita del dominio `i` los objetos que solo él referencia (paso
    /// `detach` del modelo). Si el dominio queda vacío, también su entrada
    /// de contexto y sus tablas. Invalida antes de liberar nada.
    fn reclaim(&mut self) {
        let mut free = Vec::new();
        let mut dropped = Vec::new();
        let mut pages = Vec::new();
        for d in &mut self.domains {
            let (gone, keep): (Vec<_>, Vec<_>) =
                d.objs.drain(..).partition(|o| Arc::strong_count(o) == 1);
            d.objs = keep;
            for o in &gone {
                for p in 0..o.pages as u64 {
                    pages.push((d.slpt, o.phys + p * crate::arch::paging::PAGE_SIZE));
                }
            }
            dropped.extend(gone);
        }
        for (slpt, page) in pages {
            self.unmap_page(slpt, page, &mut free);
        }
        // Dominios sin objetos: fuera la entrada de contexto (y la tabla de
        // contexto del bus si queda vacía).
        let mut i = 0;
        while i < self.domains.len() {
            if !self.domains[i].objs.is_empty() {
                i += 1;
                continue;
            }
            let d = self.domains.swap_remove(i);
            let re = self.root + d.dev.bus as u64 * 16;
            let ctx = vtd::sl_addr(Self::load(re));
            let ce = ctx + (d.dev.dev as u64 * 8 + d.dev.func as u64) * 16;
            self.store(ce, 0);
            self.store(ce + 8, 0);
            free.push(d.slpt);
            if Self::empty(ctx, vtd::CTX_ENTRIES as u64, 2) {
                self.store(re, 0);
                free.push(ctx);
            }
        }
        if dropped.is_empty() && free.is_empty() {
            return;
        }
        // El dispositivo ya no alcanza nada de esto: recién ahora se libera.
        self.invalidate();
        drop(dropped);
        for f in free {
            pmm::free_frame(f);
        }
    }
}

/// Busca los IOMMU y prende la traducción con todos los dominios vacíos:
/// desde acá, ningún dispositivo hace DMA hasta que el kernel le asigne
/// objetos. Sin DMAR (QEMU sin `intel-iommu`, o el firmware no lo
/// declara) no hace nada: el DMA queda sin restricciones.
pub fn init() {
    let Some(dmar) = find_dmar() else {
        kprintln!("iommu: no hay (sin tabla DMAR); el DMA de los dispositivos no está restringido");
        return;
    };
    // Sin saber el origen del IOAPIC no se pueden escribir sus entradas: el
    // remapeo bloquearía también sus interrupciones. Se deja apagado.
    HAVE_IOAPIC.store(
        dmar.units.iter().any(|u| !u.ioapics.is_empty()),
        Ordering::Relaxed,
    );
    let mut units = Vec::new();
    for d in &dmar.units {
        let regs = mm::map_mmio(d.base, 0x1000) as usize;
        let mut u = Unit {
            regs,
            cap: 0,
            ecap: 0,
            levels: 0,
            root: 0,
            domains: Vec::new(),
            gcmd: 0,
            qi: None,
            irt: None,
        };
        u.cap = u.r64(CAP);
        u.ecap = u.r64(ECAP);
        let Some(levels) = vtd::levels_from_cap(u.cap) else {
            kprintln!(
                "iommu: la unidad en {:#x} no soporta 3 ni 4 niveles; queda apagada",
                d.base
            );
            continue;
        };
        u.levels = levels;
        u.root = pmm::alloc_frame().expect("sin marcos para el IOMMU");
        u.w64(RTADDR, u.root);
        u.oneshot(GCMD_SRTP);
        u.enable_qi();
        u.invalidate();
        let ir = u.enable_ir();
        u.command(GCMD_TE, true);
        kprintln!(
            "iommu: VT-d en {:#x} ({} niveles{}), traducción prendida; remapeo de interrupciones {}",
            d.base,
            levels,
            if d.include_all {
                ", todo el segmento"
            } else {
                ""
            },
            if ir {
                "prendido"
            } else {
                "no (la unidad no lo tiene o la DMAR no dice el origen del IOAPIC)"
            }
        );
        // Las líneas del IOAPIC detrás de esta unidad: una entrada por pin,
        // que solo acepta mensajes del IOAPIC.
        if ir {
            if let Some((_, src)) = d.ioapics.first() {
                let sid = vtd::source_id(src.bus, src.dev, src.func);
                // Al APIC del BSP (id 0), como las entradas sin remapeo.
                let dest = 0;
                for pin in 0..super::ioapic::pins() {
                    let v = super::ioapic::VECTOR_BASE + pin as u8;
                    u.set_irte(pin as u64, vtd::irte(v, dest, sid, true));
                }
                super::ioapic::use_remapped();
                kprintln!(
                    "iommu: líneas del IOAPIC remapeadas (origen {:02x}:{:02x}.{})",
                    src.bus,
                    src.dev,
                    src.func
                );
            }
        }
        units.push((d.base, u));
    }
    *IOMMU.lock() = Some(Iommu { dmar, units });
}

/// Cambia el destino de la entrada de remapeo del pin `pin` del IOAPIC
/// (índice = pin) al APIC `dest`, en las unidades que remapean las líneas
/// del IOAPIC. Lo usa `ioapic::route` con el pin enmascarado.
pub fn route_ioapic_pin(pin: u32, dest: u8) {
    let mut g = IOMMU.lock();
    let Some(Iommu { dmar, units }) = g.as_mut() else {
        return;
    };
    for (base, u) in units.iter_mut() {
        if u.irt.is_none() {
            continue;
        }
        let Some(d) = dmar.units.iter().find(|d| d.base == *base) else {
            continue;
        };
        if let Some((_, src)) = d.ioapics.first() {
            let sid = vtd::source_id(src.bus, src.dev, src.func);
            let v = super::ioapic::VECTOR_BASE + pin as u8;
            u.set_irte(pin as u64, vtd::irte(v, dest, sid, true));
        }
    }
}

/// ¿Está prendido el remapeo de interrupciones en todas las unidades?
pub fn remapping() -> bool {
    IOMMU
        .lock()
        .as_ref()
        .is_some_and(|i| !i.units.is_empty() && i.units.iter().all(|(_, u)| u.irt.is_some()))
}

/// ¿Hay algún IOMMU traduciendo?
pub fn active() -> bool {
    IOMMU.lock().as_ref().is_some_and(|i| !i.units.is_empty())
}

/// Mapea el objeto `obj` en el dominio de `dev` (paso `attach` del modelo):
/// el dispositivo puede leerlo y escribirlo. Sin IOMMU que cubra al
/// dispositivo no hace nada. Devuelve si quedó mapeado.
pub fn attach(dev: &Device, obj: &Arc<MemObj>) -> bool {
    let mut g = IOMMU.lock();
    let Some(io) = g.as_mut() else { return false };
    let Some(unit) = io.dmar.unit_for(dev.bus, dev.dev, dev.func) else {
        kprintln!(
            "iommu: {:02x}:{:02x}.{} no está detrás de ningún IOMMU",
            dev.bus,
            dev.dev,
            dev.func
        );
        return false;
    };
    let base = unit.base;
    let Some((_, u)) = io.units.iter_mut().find(|(b, _)| *b == base) else {
        return false;
    };
    let Some(i) = u.domain(*dev) else {
        return false;
    };
    let slpt = u.domains[i].slpt;
    for p in 0..obj.pages as u64 {
        if u.map_page(slpt, obj.phys + p * crate::arch::paging::PAGE_SIZE)
            .is_none()
        {
            panic!("iommu: no se pudo mapear un objeto de DMA");
        }
    }
    u.domains[i].objs.push(obj.clone());
    u.invalidate();
    true
}

/// Quita de los dominios los objetos que ya no usa nadie más (su driver
/// terminó o los soltó) y los libera, después de vaciar la IOTLB. Se llama
/// al terminar una cell.
pub fn reclaim() {
    let mut g = IOMMU.lock();
    let Some(io) = g.as_mut() else { return };
    for (_, u) in &mut io.units {
        u.reclaim();
    }
}

/// Un acceso de DMA que el IOMMU bloqueó.
#[derive(Clone, Copy, Debug)]
pub struct Fault {
    /// Bus, dispositivo y función del que lo pidió.
    pub source: (u8, u8, u8),
    /// Dirección de DMA (página).
    pub addr: u64,
    /// Motivo (VT-d 4.1, apéndice A).
    pub reason: u8,
}

/// Saca los fallos registrados por todas las unidades (y los borra).
pub fn take_faults() -> Vec<Fault> {
    let g = IOMMU.lock();
    let mut out = Vec::new();
    let Some(io) = g.as_ref() else { return out };
    for (_, u) in &io.units {
        let fro = ((u.cap >> 24) & 0x3ff) as usize * 16;
        let n = ((u.cap >> 40) & 0xff) as usize + 1;
        for i in 0..n {
            let off = fro + i * 16;
            let hi = u.r64(off + 8);
            if hi & 1 << 63 == 0 {
                continue;
            }
            let sid = (hi & 0xffff) as u16;
            out.push(Fault {
                source: ((sid >> 8) as u8, ((sid >> 3) & 0x1f) as u8, (sid & 7) as u8),
                addr: u.r64(off) & !0xfff,
                reason: ((hi >> 32) & 0xff) as u8,
            });
            // Se borra escribiendo 1 en F.
            u.w64(off + 8, 1 << 63);
        }
        // Fallo pendiente y desborde (escribir 1 para borrar).
        u.w32(FSTS, u.r32(FSTS) & 0b11);
    }
    out
}
