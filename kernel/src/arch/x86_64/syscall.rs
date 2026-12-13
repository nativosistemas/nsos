//! Entrada de syscalls (`syscall`) desde anillo 3.
//!
//! El stub cambia a la pila de kernel del hilo actual y construye un
//! `TrapFrame` con el mismo layout que una interrupción (vector
//! [`SYSCALL_VECTOR`]), así toda la lógica pasa por `trap::dispatch` y una
//! syscall que bloquea es un cambio de contexto normal. Se vuelve siempre con
//! `iretq`: más lento que `sysret` pero uniforme, y evita la trampa de
//! `sysret` con direcciones no canónicas.
//!
//! Las syscalls corren con interrupciones deshabilitadas (SFMASK limpia IF):
//! el kernel no es apropiable dentro de una syscall.
//!
//! Varios núcleos: `syscall` no cambia de pila, así que el stub no puede
//! encontrar la página de su núcleo (`kpti::CpuPage`) por la pila. Hay un
//! stub por núcleo, que usa la página de ese núcleo por dirección fija, y
//! cada núcleo apunta `LSTAR` al suyo. Así no hace falta `swapgs`.
//!
//! # Invariantes (`unsafe`)
//! - El tope de la pila de kernel de la página de un núcleo siempre vale el
//!   de su hilo actual cuando ese hilo está en anillo 3 (lo fija el
//!   scheduler).
//! - El núcleo `i` usa el stub `i` (`init`).

use super::cpu;
use super::gdt;
use super::kpti;
use crate::smp::MAX_CPUS;
use core::arch::global_asm;

/// Valor de `vector` en el `TrapFrame` de una syscall.
pub const SYSCALL_VECTOR: u64 = 0x80;

const MSR_STAR: u32 = 0xC000_0081;
const MSR_LSTAR: u32 = 0xC000_0082;
const MSR_SFMASK: u32 = 0xC000_0084;

const _: () = assert!(MAX_CPUS == 8, "ajustar la lista de stubs");

global_asm!(
    r#"
.section .kpti_text, "ax"
.irp c, 0, 1, 2, 3, 4, 5, 6, 7
.global nsos_syscall_entry_\c
nsos_syscall_entry_\c:
    // KPTI: con las tablas de usuario. `rsp` sirve de registro temporal
    // (las interrupciones están apagadas por SFMASK).
    mov [rip + NSOS_PERCPU + \c * {size} + {user_rsp}], rsp
    mov rsp, cr3
    mov [rip + NSOS_PERCPU + \c * {size} + {entry_cr3}], rsp
    mov rsp, [rip + NSOS_PERCPU + \c * {size} + {kernel_cr3}]
    mov cr3, rsp
    mov rsp, [rip + NSOS_PERCPU + \c * {size} + {kstack_top}]
    push {user_ds}
    push [rip + NSOS_PERCPU + \c * {size} + {user_rsp}]
    push r11
    push {user_cs}
    push rcx
    push 0
    push {vector}
    jmp nsos_trap_save
.endr

.section .rodata
.global nsos_syscall_entries
.align 8
nsos_syscall_entries:
.irp c, 0, 1, 2, 3, 4, 5, 6, 7
    .quad nsos_syscall_entry_\c
.endr
.section .text
"#,
    user_ds = const gdt::USER_DS as u64,
    user_cs = const gdt::USER_CS as u64,
    vector = const SYSCALL_VECTOR,
    size = const kpti::PERCPU_SIZE,
    user_rsp = const kpti::PERCPU_USER_RSP,
    entry_cr3 = const kpti::PERCPU_ENTRY_CR3,
    kernel_cr3 = const kpti::PERCPU_KERNEL_CR3,
    kstack_top = const kpti::PERCPU_KSTACK_TOP,
);

extern "C" {
    static nsos_syscall_entries: [u64; MAX_CPUS];
}

/// Habilita `syscall` en el núcleo `index` y configura sus MSR.
pub fn init(index: usize) {
    // SAFETY: MSRs arquitecturales de x86_64; STAR usa los selectores de la
    // GDT (kernel 0x08/0x10, base de usuario 0x10 → SS 0x18, CS 0x20); la
    // tabla de stubs tiene uno por núcleo.
    unsafe {
        let efer = cpu::rdmsr(cpu::msr::IA32_EFER);
        cpu::wrmsr(cpu::msr::IA32_EFER, efer | 1); // SCE
        cpu::wrmsr(
            MSR_STAR,
            ((0x10u64) << 48) | ((gdt::KERNEL_CS as u64) << 32),
        );
        cpu::wrmsr(MSR_LSTAR, nsos_syscall_entries[index]);
        // Limpiar TF, IF, DF y AC: con AC=1 heredado de la cell, SMAP no
        // protegería las páginas de usuario durante la syscall.
        cpu::wrmsr(MSR_SFMASK, 0x4_0700);
    }
}

/// Fija la pila de kernel del hilo que va a correr: ahí copian el marco
/// los stubs al entrar desde anillo 3 (la CPU lo deja en la pila de entrada
/// de KPTI, `TSS.RSP0`).
pub fn set_kernel_stack(top: u64) {
    kpti::set_kernel_stack(top);
}
