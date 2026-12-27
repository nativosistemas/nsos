//! Núcleo lógico del kernel de nsos.
//!
//! Aquí va toda la lógica del kernel que no necesita tocar hardware:
//! estructuras de datos de memoria, colas, tablas de capacidades... Se compila
//! sin `unsafe` y se prueba en el host (y con Miri). El kernel la usa pasándole
//! memoria ya validada.

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]

extern crate alloc;

pub mod acpi;
pub mod asid;
pub mod channel;
pub mod clock;
pub mod cspace;
pub mod dmaguard;
pub mod drbg;
pub mod elf;
pub mod fdt;
pub mod frame_bitmap;
pub mod ipc_gc;
pub mod irq;
pub mod nospec;
pub mod paging;
pub mod paging_arm64;
pub mod platform;
pub mod quota;
pub mod ring;
pub mod sched;
pub mod smmu;
pub mod vtd;
pub mod wait;

pub use cspace::CSpace;
pub use frame_bitmap::FrameBitmap;
