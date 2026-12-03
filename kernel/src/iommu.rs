//! IOMMU: cada dispositivo solo hace DMA a los objetos `Memory` que el
//! kernel creó para él (`verification/lean/Nsos/Iommu.lean`).
//!
//! En x86_64, Intel VT-d, con remapeo de interrupciones; en ARM64, SMMUv3
//! (las MSI pasan por las mismas tablas). Los dos con la misma interfaz
//! (`arch::iommu`).

pub use crate::arch::iommu::{active, attach, init, reclaim, take_faults};
