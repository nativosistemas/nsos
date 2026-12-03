//! IOMMU de ARM (SMMUv3): cada dispositivo PCI solo hace DMA a los objetos
//! `Memory` que el kernel creó para él.
//!
//! El mismo diseño que VT-d en x86_64 (`verification/lean/Nsos/Iommu.lean`,
//! `dma_only_own`). El SMMU sale del device tree (`arm,smmu-v3` y el
//! `iommu-map` del controlador PCI, `nsos_kcore::platform`). Al arrancar, el
//! kernel arma una tabla de streams lineal con todas las entradas inválidas
//! y prende el SMMU: desde ahí, el SMMU aborta todo el DMA de un dispositivo
//! sin dominio. [`attach`] arma el dominio de un dispositivo (un descriptor
//! de contexto con sus tablas de etapa 1, del mismo formato que las de la
//! CPU: `crate::arch::paging::AddressSpace`, verificado con Kani en
//! `nsos_kcore::paging_arm64`) y le mapea el objeto con la dirección física
//! como dirección de DMA. Un dispositivo PCI accede como EL0: las páginas
//! van con `USER`, `WRITABLE` y `NO_EXECUTE`. [`reclaim`] quita los objetos
//! que solo el dominio referencia, invalida y recién ahí los libera.
//!
//! **Interrupciones**: en ARM una MSI es una escritura por DMA en el
//! *doorbell* del controlador de interrupciones (en QEMU `virt`, el GICv2m),
//! y pasa por las tablas del dominio como cualquier otra. Como el kernel no
//! mapea el doorbell en ningún dominio, ningún dispositivo dispara
//! interrupciones por MSI (los drivers usan las líneas INTx).
//!
//! El formato de las entradas, los comandos y las colas está en
//! `nsos_kcore::smmu` (Kani).
//!
//! # Invariantes (`unsafe`)
//! - Los registros están en la región del device tree, validada fuera de la
//!   RAM (`mmio_allowed`) y mapeada como dispositivo con `mm::map_mmio`; se
//!   acceden con lecturas y escrituras volátiles de 32 y 64 bits.
//! - La tabla de streams, las colas y los descriptores de contexto son
//!   marcos del kernel (puestos en cero al reservarlos), accedidos por el
//!   HHDM; solo se escriben con el lock de [`SMMU`] tomado. Si el SMMU no ve
//!   la caché de la CPU (`IDR0.COHACC` = 0), cada escritura se limpia de la
//!   caché (`dc cvac`) antes de avisarle.

use super::paging::{AddressSpace, PageSize};
use super::time::now_ns;
use crate::cell::MemObj;
use crate::kprintln;
use crate::mm::{self, phys_to_virt, pmm, PhysAddr};
use crate::pci::Device;
use crate::sync::IrqSpinLock;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};
use nsos_kcore::paging::flags;
use nsos_kcore::platform::SidMap;
use nsos_kcore::smmu::{self as s, Queue};

// Registros (SMMUv3, 6.3). La cola de eventos tiene sus índices en la
// segunda página.
const IDR0: usize = 0x00;
const IDR1: usize = 0x04;
const IDR5: usize = 0x14;
const CR0: usize = 0x20;
const CR0ACK: usize = 0x24;
const CR1: usize = 0x28;
const CR2: usize = 0x2c;
const GERROR: usize = 0x60;
const STRTAB_BASE: usize = 0x80;
const STRTAB_BASE_CFG: usize = 0x88;
const CMDQ_BASE: usize = 0x90;
const CMDQ_PROD: usize = 0x98;
const CMDQ_CONS: usize = 0x9c;
const EVENTQ_BASE: usize = 0xa0;
const EVENTQ_PROD: usize = 0x1_00a8;
const EVENTQ_CONS: usize = 0x1_00ac;

const CR0_SMMUEN: u32 = 1 << 0;
const CR0_EVENTQEN: u32 = 1 << 2;
const CR0_CMDQEN: u32 = 1 << 3;

/// Streams de la tabla lineal: los del bus 0 (el identificador PCI es el
/// stream en QEMU `virt`). Un stream fuera de la tabla se aborta.
const STE_LOG2: u8 = 8;
const CMDQ_LOG2: u8 = 8;
const EVTQ_LOG2: u8 = 7;

struct Domain {
    dev: Device,
    sid: u32,
    asid: u16,
    cd: PhysAddr,
    space: AddressSpace,
    objs: Vec<Arc<MemObj>>,
}

struct Smmu {
    regs: usize,
    map: SidMap,
    coherent: bool,
    ips: u8,
    strtab: PhysAddr,
    cmdq: PhysAddr,
    cmd_prod: u32,
    evtq: PhysAddr,
    domains: Vec<Domain>,
}

static SMMU: IrqSpinLock<Option<Smmu>> = IrqSpinLock::new(None);

/// Marcos contiguos en cero.
fn zeroed(pages: usize) -> PhysAddr {
    let p = pmm::alloc_contiguous(pages, pages).expect("sin marcos para el SMMU");
    // SAFETY: marcos recién reservados, nuestros, en el HHDM.
    unsafe { core::ptr::write_bytes(phys_to_virt(p) as *mut u8, 0, pages * 4096) };
    p
}

impl Smmu {
    fn r32(&self, off: usize) -> u32 {
        // SAFETY: registro del SMMU (ver invariantes).
        unsafe { read_volatile((self.regs + off) as *const u32) }
    }
    fn w32(&self, off: usize, v: u32) {
        // SAFETY: ídem.
        unsafe { write_volatile((self.regs + off) as *mut u32, v) }
    }
    fn w64(&self, off: usize, v: u64) {
        // SAFETY: ídem.
        unsafe { write_volatile((self.regs + off) as *mut u64, v) }
    }

    fn wait(&self, what: &str, done: impl Fn(&Smmu) -> bool) {
        let t0 = now_ns();
        while !done(self) {
            if now_ns() - t0 > 1_000_000_000 {
                panic!("smmu: no respondió a {}", what);
            }
            core::hint::spin_loop();
        }
    }

    /// Escribe una palabra de una estructura en memoria y, si el SMMU no ve
    /// la caché, la limpia.
    fn store(&self, addr: PhysAddr, v: u64) {
        let p = phys_to_virt(addr) as *mut u64;
        // SAFETY: estructura del SMMU (ver invariantes).
        unsafe { write_volatile(p, v) };
        if !self.coherent {
            // SAFETY: limpiar una línea de caché no cambia memoria.
            unsafe { core::arch::asm!("dc cvac, {}", in(reg) p, options(nostack)) };
        }
    }

    fn load(addr: PhysAddr) -> u64 {
        // SAFETY: ídem.
        unsafe { read_volatile(phys_to_virt(addr) as *const u64) }
    }

    /// Manda comandos y un `CMD_SYNC`, y espera a que el SMMU los consuma.
    fn submit(&mut self, cmds: &[s::Cmd]) {
        let q = Queue { log2: CMDQ_LOG2 };
        for c in cmds.iter().chain(&[s::CMD_SYNC]) {
            let cons = self.r32(CMDQ_CONS);
            self.wait("la cola de comandos llena", |u| {
                !q.full(u.cmd_prod, u.r32(CMDQ_CONS) & 0x00ff_ffff)
            });
            let _ = cons;
            let at = self.cmdq + q.slot(self.cmd_prod) as u64 * 16;
            self.store(at, c[0]);
            self.store(at + 8, c[1]);
            self.cmd_prod = q.next(self.cmd_prod);
        }
        // Lo escrito en memoria, antes de avisar.
        // SAFETY: barrera, no cambia memoria.
        unsafe { core::arch::asm!("dsb sy", options(nostack)) };
        self.w32(CMDQ_PROD, self.cmd_prod);
        let prod = self.cmd_prod;
        self.wait("la cola de comandos", |u| {
            q.empty(prod, u.r32(CMDQ_CONS) & 0x00ff_ffff) || u.r32(GERROR) & 1 != 0
        });
        assert!(
            self.r32(GERROR) & 1 == 0,
            "smmu: error en la cola de comandos"
        );
    }

    fn set_cr0(&self, v: u32) {
        self.w32(CR0, v);
        self.wait("CR0", |u| u.r32(CR0ACK) == v);
    }

    /// Escribe la entrada de la tabla de streams de `sid` (la palabra con el
    /// bit de válida, la última) e invalida lo que el SMMU tenga guardado.
    fn write_ste(&mut self, sid: u32, ste: [u64; s::STE_WORDS]) {
        let at = self.strtab + sid as u64 * 64;
        if ste[0] & 1 == 0 {
            self.store(at, 0); // primero deja de ser válida
        }
        for (i, w) in ste.iter().enumerate().skip(1) {
            self.store(at + i as u64 * 8, *w);
        }
        self.store(at, ste[0]);
        self.submit(&[s::cmd_cfgi_ste(sid), s::cmd_cfgi_cd_all(sid)]);
    }

    fn domain(&mut self, dev: Device) -> Option<usize> {
        if let Some(i) = self.domains.iter().position(|d| d.dev == dev) {
            return Some(i);
        }
        let rid = (dev.bus as u16) << 8 | (dev.dev as u16) << 3 | dev.func as u16;
        let sid = self.map.sid(rid).filter(|&s| s < 1 << STE_LOG2)?;
        let asid = (1..=u16::MAX).find(|a| self.domains.iter().all(|d| d.asid != *a))?;
        let space = AddressSpace::new(&mut pmm::alloc_frame)?;
        let cd = pmm::alloc_frame()?;
        for (i, w) in s::cd(space.root(), nsos_kcore::paging_arm64::MAIR, self.ips, asid)
            .iter()
            .enumerate()
        {
            self.store(cd + i as u64 * 8, *w);
        }
        self.write_ste(sid, s::ste_translate(cd));
        self.domains.push(Domain {
            dev,
            sid,
            asid,
            cd,
            space,
            objs: Vec::new(),
        });
        Some(self.domains.len() - 1)
    }

    fn reclaim(&mut self) {
        let mut dropped = Vec::new();
        let mut asids = Vec::new();
        for d in &mut self.domains {
            let (gone, keep): (Vec<_>, Vec<_>) =
                d.objs.drain(..).partition(|o| Arc::strong_count(o) == 1);
            d.objs = keep;
            for o in &gone {
                for p in 0..o.pages as u64 {
                    d.space.unmap(o.phys + p * 4096);
                }
            }
            if !gone.is_empty() {
                asids.push(d.asid);
            }
            dropped.extend(gone);
        }
        // Dominios vacíos: la entrada del stream vuelve a ser inválida.
        let mut free = Vec::new();
        let mut i = 0;
        while i < self.domains.len() {
            if !self.domains[i].objs.is_empty() {
                i += 1;
                continue;
            }
            let d = self.domains.swap_remove(i);
            self.write_ste(d.sid, [0; s::STE_WORDS]);
            free.push((d.cd, d.space));
        }
        if dropped.is_empty() && free.is_empty() {
            return;
        }
        // El dispositivo ya no alcanza nada de esto: recién ahora se libera.
        let cmds: Vec<s::Cmd> = asids.iter().map(|&a| s::cmd_tlbi_asid(a)).collect();
        self.submit(&cmds);
        drop(dropped);
        for (cd, space) in free {
            pmm::free_frame(cd);
            space.destroy_user(&mut pmm::free_frame);
        }
    }
}

/// Busca el SMMU en la plataforma y lo prende con todos los streams
/// inválidos. Sin SMMU (QEMU sin `iommu=smmuv3`, o una placa que no lo
/// tiene) no hace nada: el DMA queda sin restricciones.
pub fn init() {
    let Some(p) = super::platform::get().smmu else {
        kprintln!(
            "iommu: no hay SMMU en el device tree; el DMA de los dispositivos no está restringido"
        );
        return;
    };
    let regs = mm::map_mmio(p.regs.base, p.regs.len.min(0x2_0000)) as usize;
    let mut u = Smmu {
        regs,
        map: p.map,
        coherent: false,
        ips: 0,
        strtab: 0,
        cmdq: 0,
        cmd_prod: 0,
        evtq: 0,
        domains: Vec::new(),
    };
    let idr0 = u.r32(IDR0);
    let idr1 = u.r32(IDR1);
    // Etapa 1, tablas AArch64, y lugar para 256 streams.
    if idr0 & 1 << 1 == 0 || (idr0 >> 2) & 3 == 1 || idr1 & 0x3f < STE_LOG2 as u32 {
        kprintln!("iommu: el SMMU no tiene etapa 1 de AArch64; queda apagado");
        return;
    }
    u.coherent = idr0 & 1 << 4 != 0;
    u.ips = (u.r32(IDR5) & 0b111) as u8;
    u.set_cr0(0);
    u.strtab = zeroed(1 << STE_LOG2 >> 6); // 64 bytes por entrada
    u.cmdq = zeroed(1);
    u.evtq = zeroed(1);
    // Tablas y colas en memoria write-back, interna compartible.
    u.w32(CR1, 3 << 10 | 1 << 8 | 1 << 6 | 3 << 4 | 1 << 2 | 1);
    u.w32(CR2, 1 << 1); // registrar streams inválidos
    u.w64(STRTAB_BASE, 1 << 62 | u.strtab);
    u.w32(STRTAB_BASE_CFG, STE_LOG2 as u32);
    u.w64(CMDQ_BASE, s::queue_base(u.cmdq, CMDQ_LOG2));
    u.w32(CMDQ_PROD, 0);
    u.w32(CMDQ_CONS, 0);
    u.w64(EVENTQ_BASE, s::queue_base(u.evtq, EVTQ_LOG2));
    u.w32(EVENTQ_PROD, 0);
    u.w32(EVENTQ_CONS, 0);
    u.set_cr0(CR0_CMDQEN);
    u.submit(&[s::CMD_CFGI_ALL, s::CMD_TLBI_NSNH_ALL]);
    u.set_cr0(CR0_CMDQEN | CR0_EVENTQEN);
    u.set_cr0(CR0_CMDQEN | CR0_EVENTQEN | CR0_SMMUEN);
    kprintln!(
        "iommu: SMMUv3 en {:#x}, traducción prendida (streams 0..{}){}",
        p.regs.base,
        1 << STE_LOG2,
        if u.coherent {
            ""
        } else {
            ", sin coherencia de caché"
        }
    );
    *SMMU.lock() = Some(u);
}

/// ¿Hay un SMMU traduciendo?
pub fn active() -> bool {
    SMMU.lock().is_some()
}

/// En ARM las MSI pasan por las tablas del dominio: no hay remapeo aparte.
#[allow(dead_code)]
pub fn remapping() -> bool {
    false
}

/// Mapea `obj` en el dominio de `dev` (paso `attach` del modelo).
pub fn attach(dev: &Device, obj: &Arc<MemObj>) -> bool {
    let mut g = SMMU.lock();
    let Some(u) = g.as_mut() else { return false };
    let Some(i) = u.domain(*dev) else {
        kprintln!(
            "iommu: {:02x}:{:02x}.{} no tiene stream en la tabla del SMMU",
            dev.bus,
            dev.dev,
            dev.func
        );
        return false;
    };
    let fl = flags::PRESENT | flags::WRITABLE | flags::USER | flags::NO_EXECUTE;
    for p in 0..obj.pages as u64 {
        let a = obj.phys + p * 4096;
        u.domains[i]
            .space
            .map(a, a, PageSize::Size4K, fl, &mut pmm::alloc_frame)
            .expect("iommu: no se pudo mapear un objeto de DMA");
    }
    u.domains[i].objs.push(obj.clone());
    let asid = u.domains[i].asid;
    u.submit(&[s::cmd_tlbi_asid(asid)]);
    true
}

/// Quita de los dominios los objetos que ya no usa nadie más y los libera,
/// después de invalidar.
pub fn reclaim() {
    if let Some(u) = SMMU.lock().as_mut() {
        u.reclaim();
    }
}

/// Un acceso de DMA que el SMMU bloqueó.
#[derive(Clone, Copy, Debug)]
pub struct Fault {
    /// Bus, dispositivo y función del que lo pidió (si el stream es el
    /// identificador PCI, como en QEMU `virt`).
    pub source: (u8, u8, u8),
    /// Dirección de DMA (página).
    pub addr: u64,
    /// Tipo de evento (SMMUv3, 7.3).
    pub reason: u8,
}

/// Saca los eventos de la cola de eventos.
pub fn take_faults() -> Vec<Fault> {
    let mut out = Vec::new();
    let g = SMMU.lock();
    let Some(u) = g.as_ref() else { return out };
    let q = Queue { log2: EVTQ_LOG2 };
    let mut cons = u.r32(EVENTQ_CONS) & 0xff;
    loop {
        let prod = u.r32(EVENTQ_PROD) & 0xff;
        if q.empty(prod, cons) {
            break;
        }
        let at = u.evtq + q.slot(cons) as u64 * 32;
        let e = [
            Smmu::load(at),
            Smmu::load(at + 8),
            Smmu::load(at + 16),
            Smmu::load(at + 24),
        ];
        let (kind, sid, addr) = s::event(&e);
        out.push(Fault {
            source: ((sid >> 8) as u8, ((sid >> 3) & 0x1f) as u8, (sid & 7) as u8),
            addr: addr & !0xfff,
            reason: kind,
        });
        cons = q.next(cons);
        u.w32(EVENTQ_CONS, cons);
    }
    out
}
