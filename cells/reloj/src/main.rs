//! Cell `reloj`: el reloj fino es un derecho (`docs/amenazas.md`, punto 1).
//!
//! El kernel la arranca con una capacidad de arranque: 1. el reloj fino
//! (`Clock`). Comprueba que con ella `clock_monotonic` da nanosegundos sin
//! redondear y que no retrocede; que una copia sin `READ` no sirve; y que
//! sin capacidad el reloj es el grueso. Al final lee el contador de la CPU
//! directamente (`rdtsc` en x86_64, `cntvct_el0` en ARM64): el kernel lo
//! prohíbe desde las cells (CR4.TSD, `CNTKCTL_EL1`), así que la CPU da una
//! excepción y el kernel termina la cell (lo verifica ktest). Si la lectura
//! anduviera, cualquier cell tendría el reloj fino sin la capacidad.

#![no_std]
#![no_main]
#![deny(unsafe_code)]

use nsos_rt::abi::syscall::CLOCK_COARSE_NS;
use nsos_rt::abi::{Error, Rights};
use nsos_rt::{bootstrap, cap_dup, clock_fine_ns, clock_ns, println};

nsos_rt::entry!(main);

fn check(name: &str, ok: bool) -> bool {
    println!("reloj: {:<52} {}", name, if ok { "ok" } else { "¡FALLÓ!" });
    ok
}

fn run() -> Result<bool, Error> {
    let clock = bootstrap(1);
    let mut ok = true;
    // Fino: en 64 lecturas seguidas alguna cae fuera de un múltiplo del
    // grano (que todas cayeran justo en uno es imposible en la práctica).
    let mut last = clock_fine_ns(clock)?;
    let (mut monotone, mut fine) = (true, !last.is_multiple_of(CLOCK_COARSE_NS));
    for _ in 0..64 {
        let t = clock_fine_ns(clock)?;
        monotone &= t >= last;
        fine |= !t.is_multiple_of(CLOCK_COARSE_NS);
        last = t;
    }
    ok &= check("con la capacidad, el reloj no retrocede", monotone);
    ok &= check("con la capacidad, el reloj no se redondea", fine);
    // Grueso: múltiplos del grano, sin retroceder, y nunca adelante del fino.
    let a = clock_ns();
    let f = clock_fine_ns(clock)?;
    let b = clock_ns();
    ok &= check(
        "sin la capacidad, el reloj es grueso",
        a.is_multiple_of(CLOCK_COARSE_NS) && b.is_multiple_of(CLOCK_COARSE_NS) && a <= f && b >= a,
    );
    // Atenuada: sin `READ`, la capacidad no da el reloj.
    let blind = cap_dup(clock, Rights::DUPLICATE)?;
    ok &= check(
        "una copia sin READ no da el reloj",
        clock_fine_ns(blind) == Err(Error::AccessDenied),
    );
    Ok(ok)
}

/// Lee el contador de la CPU sin pasar por el kernel.
#[allow(unsafe_code)]
fn hardware_counter() -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        let (lo, hi): (u32, u32);
        // SAFETY: no lo es, a propósito: es la prueba negativa del reloj
        // fino. Con CR4.TSD la CPU no ejecuta `rdtsc` en ring 3: da #GP y el
        // kernel termina la cell.
        unsafe {
            core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack));
        }
        ((hi as u64) << 32) | lo as u64
    }
    #[cfg(target_arch = "aarch64")]
    {
        let v: u64;
        // SAFETY: no lo es, a propósito: es la prueba negativa del reloj
        // fino. Con CNTKCTL_EL1 = 0 la CPU no deja leer el contador en EL0:
        // da una excepción y el kernel termina la cell.
        unsafe {
            core::arch::asm!("mrs {}, cntvct_el0", out(reg) v, options(nomem, nostack));
        }
        v
    }
}

fn main() -> i32 {
    match run() {
        Ok(true) => {}
        Ok(false) => return 1,
        Err(e) => {
            println!("reloj: ¡error inesperado! {:?}", e);
            return 2;
        }
    }
    println!("reloj: ahora leo el contador de la CPU directamente...");
    let t = core::hint::black_box(hardware_counter());
    println!("reloj: ¡LEÍ EL CONTADOR DE LA CPU! ({})", t);
    3
}
