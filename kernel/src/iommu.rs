//! IOMMU: cada dispositivo solo hace DMA a los objetos `Memory` que el
//! kernel creó para él (`verification/lean/Nsos/Iommu.lean`).
//!
//! En x86_64, Intel VT-d (`arch::iommu`). En ARM64 todavía no (el SMMU es
//! el paso siguiente): ahí el DMA de los dispositivos no está restringido.

#[cfg(target_arch = "x86_64")]
pub use crate::arch::iommu::{active, attach, init, reclaim, take_faults};

#[cfg(target_arch = "aarch64")]
mod none {
    use crate::cell::MemObj;
    use crate::pci::Device;
    use alloc::sync::Arc;

    /// Sin IOMMU en ARM64 (todavía).
    pub fn init() {
        crate::kprintln!(
            "iommu: no hay soporte de SMMU todavía; el DMA de los dispositivos no está restringido"
        );
    }

    /// ¿Hay algún IOMMU traduciendo? En ARM64, no.
    #[allow(dead_code)]
    pub fn active() -> bool {
        false
    }

    /// Sin IOMMU no hay dominios que limpiar.
    pub fn reclaim() {}

    /// Sin IOMMU no hay nada que mapear.
    pub fn attach(_dev: &Device, _obj: &Arc<MemObj>) -> bool {
        false
    }
}
#[cfg(target_arch = "aarch64")]
pub use none::*;
