//! GDT y TSS.
//!
//! En modo largo la segmentación casi no se usa, pero hacen falta: un
//! descriptor de código de kernel, los de usuario (para `sysret`, hito 4) y
//! el TSS, que da pilas IST para excepciones críticas (doble fallo) y la
//! pila de anillo 0 al entrar desde una cell.
//!
//! Con varios núcleos (`crate::smp`) la GDT es una sola y cada núcleo tiene
//! su TSS (y su pila de doble fallo): el TSS del núcleo `i` está en el
//! selector `0x28 + 16 * i`, y de ahí sale [`cpu_index`].
//!
//! # Invariantes (`unsafe`)
//! `init` se llama una vez, en el BSP, con interrupciones deshabilitadas, y
//! arma los descriptores de todos los núcleos; [`load`] solo carga. La GDT
//! y los TSS son `static` y viven para siempre, como exige la CPU.

use crate::smp::MAX_CPUS;
use core::arch::asm;
use core::cell::UnsafeCell;
use core::mem::size_of;

/// Selector de código de kernel.
pub const KERNEL_CS: u16 = 0x08;
/// Selector de datos de kernel.
pub const KERNEL_DS: u16 = 0x10;
/// Selector de datos de usuario (RPL 3).
pub const USER_DS: u16 = 0x18 | 3;
/// Selector de código de usuario (RPL 3).
pub const USER_CS: u16 = 0x20 | 3;
/// Selector del TSS del núcleo 0 (el del núcleo `i` es `TSS_SEL + 16 * i`).
pub const TSS_SEL: u16 = 0x28;
/// Entradas de la GDT: 5 segmentos y dos por TSS.
const ENTRIES: usize = 5 + 2 * MAX_CPUS;

/// Índice IST (1-based) usado por el doble fallo.
pub const IST_DOUBLE_FAULT: u8 = 1;
const IST_STACK_SIZE: usize = 16 * 1024;

#[repr(C, packed(4))]
struct Tss {
    _r0: u32,
    rsp: [u64; 3],
    _r1: u64,
    ist: [u64; 7],
    _r2: u64,
    _r3: u16,
    iomap_base: u16,
}

#[repr(C, align(16))]
struct Stack([u8; IST_STACK_SIZE]);

struct Statics {
    gdt: UnsafeCell<[u64; ENTRIES]>,
    tss: UnsafeCell<[Tss; MAX_CPUS]>,
    df_stack: UnsafeCell<[Stack; MAX_CPUS]>,
}

// SAFETY: solo `init` (BSP, una vez, sin interrupciones ni otros núcleos)
// escribe; después la CPU es la única que lee estas estructuras.
unsafe impl Sync for Statics {}

// En `.kpti_data`: la CPU lee la GDT y la TSS (y usa la pila del doble
// fallo) también con las tablas de usuario de KPTI.
#[link_section = ".kpti_data"]
static S: Statics = Statics {
    gdt: UnsafeCell::new(gdt_template()),
    tss: UnsafeCell::new(
        [const {
            Tss {
                _r0: 0,
                rsp: [0; 3],
                _r1: 0,
                ist: [0; 7],
                _r2: 0,
                _r3: 0,
                iomap_base: size_of::<Tss>() as u16, // sin bitmap de E/S
            }
        }; MAX_CPUS],
    ),
    df_stack: UnsafeCell::new([const { Stack([0; IST_STACK_SIZE]) }; MAX_CPUS]),
};

/// Los segmentos; los TSS (dos entradas cada uno) se rellenan en `init`.
const fn gdt_template() -> [u64; ENTRIES] {
    let mut g = [0; ENTRIES];
    g[1] = 0x00af_9a00_0000_ffff; // código kernel 64 bits, DPL 0
    g[2] = 0x00cf_9200_0000_ffff; // datos kernel, DPL 0
    g[3] = 0x00cf_f200_0000_ffff; // datos usuario, DPL 3
    g[4] = 0x00af_fa00_0000_ffff; // código usuario 64 bits, DPL 3
    g
}

#[repr(C, packed)]
struct DescriptorPtr {
    limit: u16,
    base: u64,
}

/// Arma los TSS de todos los núcleos y carga la GDT en el BSP.
pub fn init() {
    // SAFETY: ver invariantes del módulo.
    unsafe {
        let tss = &mut *S.tss.get();
        let df = &*S.df_stack.get();
        let gdt = &mut *S.gdt.get();
        for cpu in 0..MAX_CPUS {
            let t = &mut tss[cpu];
            let df_top = df[cpu].0.as_ptr() as u64 + IST_STACK_SIZE as u64;
            t.ist[(IST_DOUBLE_FAULT - 1) as usize] = df_top;
            // KPTI: desde anillo 3, la CPU deja el marco en la pila de
            // entrada del núcleo (la única pila que ven las tablas de
            // usuario).
            core::ptr::addr_of_mut!(t.rsp).write_unaligned([
                super::kpti::entry_stack_top(cpu),
                0,
                0,
            ]);

            let base = t as *mut Tss as u64;
            let limit = (size_of::<Tss>() - 1) as u64;
            let low = (limit & 0xffff)
                | ((base & 0xff_ffff) << 16)
                | (0x89 << 40) // presente, TSS de 64 bits disponible
                | (((limit >> 16) & 0xf) << 48)
                | (((base >> 24) & 0xff) << 56);
            gdt[5 + 2 * cpu] = low;
            gdt[6 + 2 * cpu] = base >> 32;
        }
    }
    load(0);
}

/// Carga la GDT en el núcleo `cpu`, recarga los segmentos y el registro de
/// tarea (su TSS). Después de [`init`].
pub fn load(cpu: usize) {
    assert!(cpu < MAX_CPUS);
    // SAFETY: la GDT ya está armada (`init`) y es `static`; el selector es
    // el del TSS de este núcleo, que nadie más carga.
    unsafe {
        let gdt = &*S.gdt.get();
        let ptr = DescriptorPtr {
            limit: (size_of::<[u64; ENTRIES]>() - 1) as u16,
            base: gdt.as_ptr() as u64,
        };
        asm!(
            "lgdt [{ptr}]",
            // Recargar CS con un far return.
            "push {cs}",
            "lea {tmp}, [rip + 2f]",
            "push {tmp}",
            "retfq",
            "2:",
            "mov ds, {ds:x}",
            "mov es, {ds:x}",
            "mov ss, {ds:x}",
            "xor {tmp:e}, {tmp:e}",
            "mov fs, {tmp:x}",
            "mov gs, {tmp:x}",
            "ltr {tss:x}",
            ptr = in(reg) &ptr,
            cs = in(reg) KERNEL_CS as u64,
            ds = in(reg) KERNEL_DS as u64,
            tss = in(reg) (TSS_SEL as usize + 16 * cpu) as u64,
            tmp = out(reg) _,
        );
    }
}

/// Índice del núcleo actual, según su TSS (0 antes de cargar la GDT).
#[inline]
pub fn cpu_index() -> usize {
    let sel: u16;
    // SAFETY: `str` solo lee el registro de tarea.
    unsafe { asm!("str {:x}", out(reg) sel, options(nomem, nostack, preserves_flags)) };
    (sel as usize).saturating_sub(TSS_SEL as usize) / 16
}
