//! Tablas de páginas x86_64 de 4 niveles.
//!
//! Las tablas se acceden a través del mapeo directo de memoria física (HHDM),
//! así que este módulo no necesita mapeos recursivos.
//!
//! # Invariantes (`unsafe`)
//! - Toda dirección física de tabla proviene del allocador de marcos (marco
//!   propio, de 4 KiB, puesto a cero) o de una entrada presente de una tabla
//!   válida; por eso convertirla a `&mut [u64; 512]` vía HHDM es correcto.
//! - Un `AddressSpace` es dueño exclusivo de sus tablas intermedias; el
//!   acceso concurrente lo serializa quien lo contenga (un lock).

use crate::mm::{phys_to_virt, PhysAddr, VirtAddr};
use nsos_kcore::paging::{self as pt, Tables, ADDR_MASK};
pub use nsos_kcore::paging::{flags, MapError, PageSize, HUGE_PAGE_SIZE, PAGE_SIZE};

type Table = [u64; 512];

fn table_mut(phys: PhysAddr) -> &'static mut Table {
    // SAFETY: ver invariantes del módulo.
    unsafe { &mut *(phys_to_virt(phys) as *mut Table) }
}

/// Las tablas vistas a través del HHDM.
struct Hhdm;

impl Tables for Hhdm {
    fn read(&self, table: u64, i: usize) -> u64 {
        table_mut(table)[i]
    }
    fn write(&mut self, table: u64, i: usize, v: u64) {
        table_mut(table)[i] = v;
    }
}

/// Un espacio de direcciones (raíz PML4).
pub struct AddressSpace {
    pml4: PhysAddr,
    /// KPTI: raíz con la que corre la cell en anillo 3 (0 si no es de una
    /// cell). Comparte las tablas de la mitad baja con `pml4`; de la alta
    /// solo tiene lo de `super::kpti::template`.
    user_pml4: PhysAddr,
}

impl AddressSpace {
    /// Crea un espacio vacío. `alloc` devuelve marcos físicos a cero.
    pub fn new(alloc: &mut dyn FnMut() -> Option<PhysAddr>) -> Option<Self> {
        Some(Self {
            pml4: alloc()?,
            user_pml4: 0,
        })
    }

    /// Dirección física de la raíz (valor para CR3).
    pub fn root(&self) -> PhysAddr {
        self.pml4
    }

    /// Raíz con la que corre la cell en anillo 3 (KPTI); 0 si no es de una
    /// cell.
    pub fn user_root(&self) -> PhysAddr {
        self.user_pml4
    }

    /// Traduce con la raíz de usuario (KPTI) y devuelve los permisos
    /// efectivos; `None` si no está mapeada ahí (o no hay raíz de usuario).
    pub fn translate_user(&self, virt: VirtAddr) -> Option<(PhysAddr, u64)> {
        if self.user_pml4 == 0 {
            return None;
        }
        pt::translate_with_flags(&Hhdm, self.user_pml4, virt)
    }

    /// Las entradas 256..512 de la raíz (para armar la plantilla de KPTI).
    pub fn high_half(&self) -> [u64; 256] {
        let mut out = [0; 256];
        out.copy_from_slice(&table_mut(self.pml4)[pt::KERNEL_HALF..]);
        out
    }

    /// Mapea una página `virt → phys` con `flags` (PRESENT se agrega solo).
    /// En un espacio de cell, la entrada del PML4 de la mitad baja se copia
    /// también a la raíz de usuario: así las dos ven las mismas tablas.
    pub fn map(
        &mut self,
        virt: VirtAddr,
        phys: PhysAddr,
        size: PageSize,
        flags: u64,
        alloc: &mut dyn FnMut() -> Option<PhysAddr>,
    ) -> Result<(), MapError> {
        let r = pt::map(&mut Hhdm, self.pml4, virt, phys, size, flags, alloc);
        let i = ((virt >> 39) & 511) as usize;
        if self.user_pml4 != 0 && i < pt::KERNEL_HALF {
            table_mut(self.user_pml4)[i] = table_mut(self.pml4)[i];
        }
        r
    }

    /// Mapea un rango usando páginas de 2 MiB donde sea posible.
    pub fn map_range(
        &mut self,
        virt: VirtAddr,
        phys: PhysAddr,
        len: u64,
        flags: u64,
        alloc: &mut dyn FnMut() -> Option<PhysAddr>,
    ) -> Result<(), MapError> {
        let mut off = 0;
        while off < len {
            let (v, p) = (virt + off, phys + off);
            let size = if v % HUGE_PAGE_SIZE == 0
                && p % HUGE_PAGE_SIZE == 0
                && len - off >= HUGE_PAGE_SIZE
            {
                PageSize::Size2M
            } else {
                PageSize::Size4K
            };
            match self.map(v, p, size, flags, alloc) {
                // Regiones contiguas del mapa de memoria pueden compartir una
                // página de borde: no es un error mapearla dos veces igual.
                Err(MapError::AlreadyMapped) if self.translate(v) == Some(p) => {}
                Err(MapError::HugePageConflict) if self.translate(v) == Some(p) => {}
                r => r?,
            }
            off += size.bytes();
        }
        Ok(())
    }

    /// Quita el mapeo de una página de 4 KiB. Devuelve la física que había.
    pub fn unmap(&mut self, virt: VirtAddr) -> Option<PhysAddr> {
        let phys = pt::unmap(&mut Hhdm, self.pml4, virt)?;
        super::cpu::invlpg(virt);
        if self.user_pml4 != 0 {
            // PCID: `invlpg` solo limpió el identificador cargado.
            super::kpti::invalidate(self.pml4);
        }
        Some(phys)
    }

    /// Traduce una dirección virtual a física.
    pub fn translate(&self, virt: VirtAddr) -> Option<PhysAddr> {
        pt::translate(&Hhdm, self.pml4, virt)
    }

    /// Traduce y devuelve los permisos *efectivos* (USER y WRITABLE solo si
    /// están en todos los niveles; NX si está en alguno).
    pub fn translate_with_flags(&self, virt: VirtAddr) -> Option<(PhysAddr, u64)> {
        pt::translate_with_flags(&Hhdm, self.pml4, virt)
    }

    /// Crea las tablas de nivel 3 de toda la mitad alta (entradas 256..512),
    /// para que cualquier mapeo posterior del kernel sea visible en todos los
    /// espacios de cells que copian estas entradas.
    pub fn prealloc_kernel_half(
        &mut self,
        alloc: &mut dyn FnMut() -> Option<PhysAddr>,
    ) -> Result<(), MapError> {
        let pml4 = table_mut(self.pml4);
        for e in pml4[pt::KERNEL_HALF..].iter_mut() {
            if *e & flags::PRESENT == 0 {
                *e = alloc().ok_or(MapError::OutOfFrames)? | flags::PRESENT | flags::WRITABLE;
            }
        }
        Ok(())
    }

    /// Crea un espacio de cell: mitad baja vacía, mitad alta compartida con
    /// `kernel` (mismas tablas de nivel 3, sin el bit USER).
    /// Con KPTI, también la raíz de usuario (si no hay marco para ella,
    /// devuelve la primera con `free`).
    pub fn new_user(
        kernel: &AddressSpace,
        alloc: &mut dyn FnMut() -> Option<PhysAddr>,
        free: &mut dyn FnMut(PhysAddr),
    ) -> Option<Self> {
        let pml4 = alloc()?;
        let Some(user_pml4) = alloc() else {
            free(pml4);
            return None;
        };
        let src = table_mut(kernel.pml4);
        table_mut(pml4)[pt::KERNEL_HALF..].copy_from_slice(&src[pt::KERNEL_HALF..]);
        table_mut(user_pml4)[pt::KERNEL_HALF..].copy_from_slice(&super::kpti::template());
        Some(Self { pml4, user_pml4 })
    }

    /// Libera las tablas de la mitad baja y el PML4 (no las páginas hoja,
    /// que pertenecen a la cell y se liberan aparte).
    pub fn destroy_user(self, free: &mut dyn FnMut(PhysAddr)) {
        fn walk(table: PhysAddr, level: u32, free: &mut dyn FnMut(PhysAddr)) {
            if level > 1 {
                for &e in table_mut(table).iter() {
                    if e & flags::PRESENT != 0 && e & flags::HUGE == 0 {
                        walk(e & ADDR_MASK, level - 1, free);
                    }
                }
            }
            free(table);
        }
        let pml4 = table_mut(self.pml4);
        for &e in pml4[..pt::KERNEL_HALF].iter() {
            if e & flags::PRESENT != 0 {
                walk(e & ADDR_MASK, 3, free);
            }
        }
        // PCID: que ninguna raíz nueva con esta dirección herede su TLB.
        super::kpti::forget(self.pml4);
        free(self.pml4);
        if self.user_pml4 != 0 {
            free(self.user_pml4);
        }
    }

    /// Activa este espacio en la CPU actual.
    ///
    /// # Safety
    /// El espacio debe mapear el código, la pila y los datos en uso.
    pub unsafe fn activate(&self) {
        // SAFETY: delegada al llamador.
        unsafe { super::cpu::write_cr3(self.pml4) };
    }
}

/// Cambia al espacio de direcciones con raíz `root` si no es el activo.
///
/// # Safety
/// `root` debe ser la raíz del espacio del kernel o de una cell viva: todos
/// mapean la mitad alta completa (kernel, HHDM, pilas de kernel).
pub unsafe fn switch_to(root: PhysAddr) {
    if root != 0 && super::cpu::read_cr3() & !0xFFF != root {
        // SAFETY: delegada al llamador.
        unsafe { super::cpu::write_cr3(root) };
        super::kpti::loaded_plain(root);
    }
}

/// Activa el espacio del kernel por primera vez: NX y protección de
/// escritura en anillo 0 (CR0.WP).
///
/// # Safety
/// El espacio debe mapear el código, los datos y la pila en uso.
pub unsafe fn install(space: &AddressSpace) {
    use super::cpu;
    // SAFETY: EFER.NXE y CR0.WP solo endurecen permisos; el espacio mapea
    // lo que está en uso (delegado al llamador).
    unsafe {
        cpu::wrmsr(
            cpu::msr::IA32_EFER,
            cpu::rdmsr(cpu::msr::IA32_EFER) | (1 << 11),
        );
        cpu::write_cr0(cpu::read_cr0() | (1 << 16));
        space.activate();
    }
}

static SMEP: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static SMAP: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// SMEP: el kernel no puede ejecutar páginas de usuario. SMAP: no puede
/// leerlas ni escribirlas (salvo con `RFLAGS.AC`, que el kernel nunca pone).
/// El kernel ya no las toca por diseño (`usercopy` copia por el HHDM); con
/// SMAP la CPU lo garantiza. Se activan si la CPU los tiene.
pub fn harden() {
    use super::cpu;
    use core::sync::atomic::Ordering;
    let (_, ebx, _, _) = cpu::cpuid(7, 0);
    let smep = ebx & (1 << 7) != 0;
    let smap = ebx & (1 << 20) != 0;
    let mut cr4 = cpu::read_cr4();
    if smep {
        cr4 |= 1 << 20;
    }
    if smap {
        cr4 |= 1 << 21;
    }
    // TSD: `rdtsc` y `rdtscp` desde ring 3 dan #GP. Las cells miden el tiempo
    // con `clock_monotonic`, grueso sin la capacidad `Clock`
    // (`docs/amenazas.md`, punto 1); con el TSC lo tendrían fino igual.
    cr4 |= 1 << 2;
    // SAFETY: SMEP y SMAP solo si CPUID los reporta, y TSD existe en toda
    // CPU de 64 bits; ninguno afecta al kernel, que no ejecuta ni toca
    // páginas de usuario y lee el TSC en ring 0.
    unsafe { cpu::write_cr4(cr4) };
    SMEP.store(smep, Ordering::Relaxed);
    SMAP.store(smap, Ordering::Relaxed);
    // PCID para KPTI (con la raíz del kernel cargada sin identificador).
    super::kpti::enable_pcid();
}

/// Lo mismo que [`harden`] en un núcleo secundario: las mismas protecciones
/// que el BSP (los núcleos de un sistema son iguales).
pub fn harden_ap() {
    use super::cpu;
    use core::sync::atomic::Ordering;
    let mut cr4 = cpu::read_cr4() | (1 << 2);
    if SMEP.load(Ordering::Relaxed) {
        cr4 |= 1 << 20;
    }
    if SMAP.load(Ordering::Relaxed) {
        cr4 |= 1 << 21;
    }
    if super::kpti::pcid() {
        cr4 |= 1 << 17;
    }
    // SAFETY: las mismas que en `harden`, que ya las verificó con CPUID en el
    // BSP; PCID con la raíz del kernel cargada sin identificador
    // (`ap_entry`).
    unsafe { cpu::write_cr4(cr4) };
}

/// Protecciones de la CPU contra el kernel tocando páginas de cells:
/// (no ejecutar, no leer ni escribir) = (SMEP, SMAP).
pub fn protections() -> [(&'static str, bool); 2] {
    use core::sync::atomic::Ordering;
    [
        ("SMEP", SMEP.load(Ordering::Relaxed)),
        ("SMAP", SMAP.load(Ordering::Relaxed)),
    ]
}

/// KPTI: arma la mitad alta de las tablas de usuario de las cells (ver
/// `super::kpti`).
pub fn prepare_user_half(kernel: &AddressSpace, alloc: &mut dyn FnMut() -> Option<PhysAddr>) {
    super::kpti::init(kernel, alloc);
}
