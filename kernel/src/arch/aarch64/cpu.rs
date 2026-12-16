//! Registros e instrucciones de la CPU ARM64 (EL1).

use core::arch::asm;

/// Lee un registro de sistema.
macro_rules! read_sysreg {
    ($r:literal) => {{
        let v: u64;
        // SAFETY: leer este registro de sistema en EL1 no tiene efectos.
        unsafe { core::arch::asm!(concat!("mrs {}, ", $r), out(reg) v, options(nomem, nostack, preserves_flags)) };
        v
    }};
}
pub(crate) use read_sysreg;

/// ¿Están habilitadas las interrupciones (`DAIF.I` = 0)?
pub fn interrupts_enabled() -> bool {
    read_sysreg!("daif") & (1 << 7) == 0
}

/// Habilita las interrupciones (IRQ).
pub fn enable_interrupts() {
    // SAFETY: solo cambia `DAIF.I`; los handlers ya están instalados.
    unsafe { asm!("msr daifclr, #2", options(nomem, nostack)) };
}

/// Deshabilita las interrupciones (IRQ).
pub fn disable_interrupts() {
    // SAFETY: solo cambia `DAIF.I`.
    unsafe { asm!("msr daifset, #2", options(nomem, nostack)) };
}

/// Ejecuta `f` con interrupciones deshabilitadas y restaura el estado.
pub fn without_interrupts<R>(f: impl FnOnce() -> R) -> R {
    let was = interrupts_enabled();
    disable_interrupts();
    let r = f();
    if was {
        enable_interrupts();
    }
    r
}

/// Espera a la próxima interrupción.
pub fn wait_for_interrupt() {
    // SAFETY: `wfi` solo detiene el núcleo hasta una interrupción.
    unsafe { asm!("wfi", options(nomem, nostack)) };
}

/// Barrera de especulación (Spectre v1): `dsb nsh; isb` espera a que
/// terminen las instrucciones anteriores y descarta lo que se haya
/// especulado después. (La instrucción `SB` de ARMv8.5 haría lo mismo, pero
/// el Cortex-A72 no la tiene.) También es barrera del compilador.
pub fn speculation_barrier() {
    // SAFETY: `dsb nsh` e `isb` solo ordenan la ejecución; no cambian estado.
    unsafe { asm!("dsb nsh", "isb", options(nostack, preserves_flags)) };
}

/// Barrera para hablar con un dispositivo que hace DMA sin coherencia de
/// caché (la GENET de la Raspberry Pi 4): `dsb sy` espera a que terminen
/// todos los accesos anteriores (a RAM y a registros), vistos por cualquier
/// observador, el dispositivo incluido. Va antes de escribir un registro
/// (los buffers ya están en memoria cuando el dispositivo los busca) y
/// después de leer uno (nada se lee de los buffers antes que el índice que
/// dice que están llenos).
pub fn dma_barrier() {
    // SAFETY: `dsb sy` solo ordena accesos; no cambia estado.
    unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
}

/// Limpia e invalida hasta el punto de coherencia las líneas de la caché de
/// datos de `[addr, addr + len)` (por el HHDM) y espera a que termine. Así
/// un marco que se va a usar sin caché (DMA no coherente) no tiene líneas
/// sucias que, al desalojarse, pisen lo que escribió el dispositivo.
pub fn dcache_clean_invalidate(addr: u64, len: u64) {
    let ctr: u64;
    // SAFETY: lectura de un registro de identificación, sin efectos.
    unsafe { asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack, preserves_flags)) };
    let line = 4u64 << ((ctr >> 16) & 0xf);
    let mut a = addr & !(line - 1);
    while a < addr + len {
        // SAFETY: `dc civac` escribe a memoria lo que la línea tenga sucio
        // (los mismos bytes que ya ve el kernel) y la descarta; `a` está
        // mapeada (HHDM de un marco del llamador).
        unsafe { asm!("dc civac, {}", in(reg) a, options(nostack, preserves_flags)) };
        a += line;
    }
    dma_barrier();
}

/// Contador virtual del generic timer.
pub fn counter() -> u64 {
    // SAFETY: `isb` ordena la lectura del contador; no toca memoria.
    unsafe { asm!("isb", options(nomem, nostack)) };
    read_sysreg!("cntvct_el0")
}

/// ¿La CPU tiene `RNDR` (`ID_AA64ISAR0_EL1` bits [63:60] ≥ 1)?
pub fn has_rndr() -> bool {
    read_sysreg!("id_aa64isar0_el1") >> 60 != 0
}

/// 64 bits de `RNDR`, o `None` si la CPU no entregó en varios intentos
/// (`RNDR` avisa con `NZCV = 0b0100` que no tiene un número ahora). Solo
/// llamar si [`has_rndr`]: si no, es una instrucción indefinida.
pub fn rndr() -> Option<u64> {
    for _ in 0..16 {
        let (v, ok): (u64, u64);
        // SAFETY: solo lee el registro `RNDR` (`s3_3_c2_c4_0`) y las
        // banderas; quien llama comprobó con `has_rndr` que existe.
        unsafe {
            asm!(
                "mrs {v}, s3_3_c2_c4_0",
                "cset {ok}, ne",
                v = out(reg) v,
                ok = out(reg) ok,
                options(nomem, nostack)
            )
        };
        if ok == 1 {
            return Some(v);
        }
    }
    None
}

/// Frecuencia del contador en Hz.
pub fn counter_hz() -> u64 {
    read_sysreg!("cntfrq_el0")
}

/// Después de escribir código en `[addr, addr + len)` (por el HHDM): lleva
/// las líneas de datos hasta el punto de unificación y vacía la caché de
/// instrucciones, para que la CPU ejecute lo escrito y no lo que tenía
/// guardado de ese marco. En ARM64 las dos cachés no son coherentes.
pub fn sync_icache(addr: u64, len: u64) {
    // Tamaño mínimo de línea de la caché de datos (`CTR_EL0.DminLine`).
    let ctr: u64;
    // SAFETY: lectura de un registro de identificación, sin efectos.
    unsafe { asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack, preserves_flags)) };
    let line = 4u64 << ((ctr >> 16) & 0xf);
    let mut a = addr & !(line - 1);
    while a < addr + len {
        // SAFETY: limpiar una línea de caché no cambia memoria; `a` está
        // mapeada (la acaba de escribir el llamador).
        unsafe { asm!("dc cvau, {}", in(reg) a, options(nostack, preserves_flags)) };
        a += line;
    }
    // SAFETY: barreras e invalidar la caché de instrucciones entera (de este
    // núcleo) no cambian memoria.
    unsafe {
        asm!(
            "dsb ish",
            "ic iallu",
            "dsb ish",
            "isb",
            options(nostack, preserves_flags)
        )
    };
}
