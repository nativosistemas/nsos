//! Código dependiente de ARM64 (AArch64, EL1).
//!
//! Plataforma: la que describe el device tree (GICv2, PL011, generic
//! timer y, si hay, PCI con ECAM), arrancada por Limine sobre UEFI. Hoy se
//! prueba en QEMU `virt`. Ver `docs/arm64.md`.

pub mod cpu;
pub mod gic;
pub mod iommu;
pub mod paging;
pub mod platform;
pub mod rng200;
pub mod serial;
pub mod trap;

use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicBool, Ordering};

pub use trap::{initial_frame, TrapFrame, FAULT_EXEC, FAULT_PAGE, FAULT_TIMER};

// Punto de entrada (ver `ENTRY` en el linker script): el kernel corre con
// `SP_EL1` (`SPSel` = 1) sobre la pila que dejó Limine.
global_asm!(
    r#"
.section .text
.global nsos_entry
nsos_entry:
    mov x9, sp
    msr spsel, #1
    mov sp, x9
    b kmain
"#
);

/// Inicialización temprana de la CPU (el BSP, núcleo 0): vectores de
/// excepción, FP/SIMD deshabilitado (kernel y cells son `softfloat`) y timers fuera del
/// alcance de EL0. Las interrupciones siguen enmascaradas.
pub fn init_cpu() {
    set_cpu_index(0);
    init_cpu_regs();
}

/// Vectores de excepción, FP/SIMD y timers (de cada núcleo).
fn init_cpu_regs() {
    trap::init();
    // SAFETY: CPACR_EL1.FPEN = 0 hace que cualquier instrucción FP/SIMD
    // falle (nadie las usa); CNTKCTL_EL1 = 0 impide que EL0 lea o programe
    // los timers (una cell no puede frenar el del scheduler) y que lea el
    // contador: medir tiempos finos pide la capacidad `Clock`
    // (`docs/amenazas.md`, punto 1).
    unsafe {
        asm!(
            "msr cpacr_el1, xzr",
            "msr cntkctl_el1, xzr",
            "isb",
            options(nomem, nostack)
        )
    };
}

/// Anota el índice del núcleo en `TPIDR_EL1` (EL0 no lo ve).
fn set_cpu_index(index: usize) {
    // SAFETY: `TPIDR_EL1` es un registro libre para el sistema operativo.
    unsafe { asm!("msr tpidr_el1, {}", in(reg) index, options(nomem, nostack)) };
}

/// Índice del núcleo actual (`crate::smp`), de `TPIDR_EL1`.
#[inline]
pub fn cpu_index() -> usize {
    let v: usize;
    // SAFETY: lectura de un registro sin efectos.
    unsafe { asm!("mrs {}, tpidr_el1", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

// Entrada de un núcleo secundario (Limine: `x0` = su `limine_mp_info`, en
// el HHDM, con las tablas y los registros del MMU de Limine). Lee el
// argumento (`smp::ApStart`), carga el MMU como el BSP
// (`paging::NSOS_AP_MMU`), pasa a su pila y sigue en `smp::ap_main`.
global_asm!(
    r#"
.section .text
.global nsos_ap_entry
nsos_ap_entry:
    msr daifset, #0xf
    ldr x0, [x0, #{extra}]
    adrp x9, NSOS_AP_MMU
    add x9, x9, :lo12:NSOS_AP_MMU
    ldp x10, x11, [x9]
    msr mair_el1, x10
    msr tcr_el1, x11
    isb
    ldp x10, x11, [x9, #16]
    dsb ish
    msr ttbr0_el1, x10
    msr ttbr1_el1, x11
    isb
    tlbi vmalle1
    dsb nsh
    isb
    ldr x10, [x9, #32]
    msr sctlr_el1, x10
    isb
    tlbi vmalle1
    dsb nsh
    isb
    msr spsel, #1
    ldr x10, [x0, #8]
    mov sp, x10
    mov x29, xzr
    mov x30, xzr
    bl {main}
1:
    wfe
    b 1b
"#,
    extra = const crate::boot::limine::MP_EXTRA_ARGUMENT,
    main = sym crate::smp::ap_main,
);

extern "C" {
    fn nsos_ap_entry();
}

/// Dirección donde arranca un núcleo secundario (se le pasa a Limine).
pub fn ap_entry() -> u64 {
    nsos_ap_entry as *const () as u64
}

/// Prepara un núcleo secundario, ya en las tablas del kernel y en su pila:
/// su índice, vectores, FP/SIMD y timers fuera de EL0, PAN y su interfaz
/// del GIC (el timer arranca en [`time::init_ap`]). No toma el lock grande
/// ni toca estructuras compartidas.
pub fn init_ap(index: usize) {
    set_cpu_index(index);
    init_cpu_regs();
    paging::harden_ap();
    gic::init_cpu();
}

/// Avisa al núcleo `index` que hay hilos listos (`crate::sched`): le manda
/// una interrupción entre núcleos (una SGI) y, al atenderla, pasa por el
/// scheduler.
pub fn wake_cpu(index: usize) {
    if core::hint::black_box(false) {
        gic::send_wake(index)
    } // prueba negativa: sin aviso
}

/// Lee el device tree (antes de `mm::init`: el blob está en el HHDM de
/// Limine).
pub fn discover(memmap: &crate::boot::limine::Memmap) {
    platform::discover(memmap);
}

/// Mapea los dispositivos que el HHDM no cubre (UART, GIC), con las
/// direcciones del device tree. Va después de `mm::init`; hasta acá la
/// consola guardaba el texto en un búfer.
pub fn init_devices() {
    let p = platform::get();
    if let Some(uart) = p.uart {
        serial::set_base(crate::mm::map_mmio(uart.base, uart.len));
    }
    platform::report();
    let (Some(d), Some(c)) = (p.gicd, p.gicc) else {
        panic!("el device tree no describe un GICv2 utilizable");
    };
    gic::init(d, c);
}

/// Líneas de interrupción para drivers: SPI del GIC.
pub mod irq {
    use super::gic;

    /// ¿Se puede entregar a un driver?
    pub fn valid(id: u32) -> bool {
        gic::valid_spi(id)
    }

    /// Por nivel, hacia el núcleo 0, habilitada.
    pub fn route(id: u32) {
        gic::route_spi(id)
    }

    /// Enmascarar.
    pub fn mask(id: u32) {
        gic::disable(id)
    }

    /// Desenmascarar.
    pub fn unmask(id: u32) {
        gic::enable(id)
    }
}

/// Entropía para el generador del kernel (`random`), de lo que haya:
/// - `RNDR`, si la CPU lo tiene (`ID_AA64ISAR0_EL1.RNDR`; la Cortex-A76 de
///   QEMU y la A72 de la Pi 4 no lo tienen): 64 bits por valor;
/// - la semilla del firmware en el device tree (`/chosen/rng-seed`, nueva en
///   cada arranque; QEMU deja 32 bytes): 8 bits por byte;
/// - el RNG200 de la Raspberry Pi 4: 32 bits por palabra.
///
/// `name` recibe el nombre de cada fuente que aportó.
pub fn entropy(e: &mut nsos_kcore::drbg::Entropy, name: &mut dyn FnMut(&'static str)) {
    if cpu::has_rndr() {
        let mut got = false;
        for _ in 0..8 {
            if let Some(v) = cpu::rndr() {
                e.add(&v.to_le_bytes(), 64);
                got = true;
            }
        }
        if got {
            name("RNDR");
        }
    }
    let p = platform::get();
    if p.rng_seed_len > 0 {
        let seed = &p.rng_seed[..p.rng_seed_len];
        e.add(seed, 8 * seed.len() as u32);
        name("rng-seed del firmware");
    }
    if !e.ready() {
        let mut w = [0u32; 16];
        let n = rng200::read(&mut w, 100_000_000);
        for v in &w[..n] {
            e.add(&v.to_le_bytes(), 32);
        }
        if n > 0 {
            name("RNG200");
        }
    }
}

/// Cede la CPU al scheduler con una excepción síncrona (`svc` desde EL1).
pub fn yield_now() {
    // SAFETY: la excepción guarda y restaura el contexto completo.
    unsafe { asm!("svc #1", options(nomem)) };
}

/// Breakpoint de software (`brk`); el kernel lo cuenta y sigue.
pub fn breakpoint() {
    // SAFETY: `brk` genera una excepción que el handler atiende y retorna.
    unsafe { asm!("brk #0", options(nomem)) };
}

/// En ARM64 no hay TSS: la pila de kernel de un hilo de cell es la que
/// tiene `SP_EL1` al volver a EL0 (ver `trap`).
pub fn set_kernel_stack(_top: u64) {}

/// Pasa a las tablas de la cell que va a correr. En ARM64 no hay KPTI (los
/// núcleos que usamos no son vulnerables a Meltdown): una sola raíz.
///
/// # Safety
/// `kernel` es la raíz de una cell viva.
pub unsafe fn enter_cell(kernel: u64, _user: u64) {
    // SAFETY: delegada al llamador.
    unsafe { paging::switch_to(kernel) };
}

/// Deshabilita interrupciones y detiene la CPU para siempre.
pub fn halt_forever() -> ! {
    loop {
        cpu::disable_interrupts();
        cpu::wait_for_interrupt();
    }
}

static SEMIHOSTING: AtomicBool = AtomicBool::new(false);

/// Ajustes de la línea de comandos: `semihosting` habilita la salida de
/// QEMU por semihosting (en hardware real la instrucción no existe).
pub fn configure(has_flag: &dyn Fn(&str) -> bool) {
    SEMIHOSTING.store(has_flag("semihosting"), Ordering::Relaxed);
}

/// Código de salida de QEMU (los mismos estados que en x86_64).
#[derive(Clone, Copy)]
#[repr(u32)]
pub enum QemuExit {
    /// QEMU termina con estado 33.
    Success = 33,
    /// QEMU termina con estado 35.
    Failure = 35,
}

/// Termina QEMU por semihosting (`SYS_EXIT`) si se arrancó con la bandera
/// `semihosting`; si no, detiene la CPU.
pub fn qemu_exit(code: QemuExit) -> ! {
    // Lo que quedó en el búfer de la consola sale antes de apagar.
    crate::console::flush();
    if SEMIHOSTING.load(Ordering::Relaxed) {
        // Si el kernel termina antes de mapear el UART (por ejemplo, un
        // device tree inválido), el texto guardado sale por semihosting.
        crate::console::with_early_text(|t| {
            for c in t {
                // SAFETY: con semihosting habilitado, `SYS_WRITEC` (`x0` =
                // 3) escribe el byte al que apunta `x1` en la consola del
                // host; no toca otra memoria.
                unsafe {
                    asm!("hlt #0xf000", in("x0") 0x03u64, in("x1") c as *const u8, options(nostack))
                };
            }
        });
        // ADP_Stopped_ApplicationExit y el estado.
        let block: [u64; 2] = [0x20026, code as u64];
        // SAFETY: con semihosting habilitado en QEMU, `hlt #0xf000` con
        // `x0` = SYS_EXIT termina la máquina virtual; `x1` apunta a un
        // bloque de dos palabras válido.
        unsafe {
            asm!(
                "hlt #0xf000",
                in("x0") 0x18u64,
                in("x1") block.as_ptr(),
                options(nostack)
            )
        };
    }
    halt_forever()
}

/// Timer del scheduler (generic timer virtual) y reloj.
pub mod time {
    use super::{cpu, gic};
    use core::sync::atomic::{AtomicU64, Ordering};

    /// INTID del timer virtual (PPI 11).
    pub const TIMER_INTID: u32 = 27;

    static TICKS: AtomicU64 = AtomicU64::new(0);
    static INTERVAL: AtomicU64 = AtomicU64::new(0);

    fn arm(interval: u64) {
        // SAFETY: programar el timer virtual de EL1 solo genera la próxima
        // interrupción `TIMER_INTID`.
        unsafe {
            core::arch::asm!(
                "msr cntv_tval_el0, {}",
                "msr cntv_ctl_el0, {}",
                "isb",
                in(reg) interval,
                in(reg) 1u64,
                options(nomem, nostack),
            )
        };
    }

    /// Arranca el timer del scheduler a `hz` interrupciones por segundo.
    pub fn init(hz: u32) {
        let interval = (cpu::counter_hz() / hz as u64).max(1);
        INTERVAL.store(interval, Ordering::Relaxed);
        gic::enable(TIMER_INTID);
        arm(interval);
        crate::kprintln!(
            "timer: generic timer a {} Hz, contador de {} MHz",
            hz,
            cpu::counter_hz() / 1_000_000
        );
    }

    /// Arranca el timer de un núcleo secundario (cada núcleo tiene el suyo,
    /// en la misma PPI).
    pub fn init_ap() {
        gic::enable(TIMER_INTID);
        arm(INTERVAL.load(Ordering::Relaxed));
    }

    /// Llamado por el handler del timer: cuenta el tick (solo los del
    /// núcleo 0: los ticks miden el tiempo) y lo vuelve a armar.
    pub fn on_tick() {
        crate::smp::count_tick();
        if super::cpu_index() == 0 {
            TICKS.fetch_add(1, Ordering::Relaxed);
        }
        arm(INTERVAL.load(Ordering::Relaxed));
    }

    /// Interrupciones de timer desde el arranque.
    pub fn ticks() -> u64 {
        TICKS.load(Ordering::Relaxed)
    }

    /// Contador libre (virtual) del generic timer.
    pub fn counter() -> u64 {
        cpu::counter()
    }

    /// Convierte una diferencia de [`counter`] a nanosegundos.
    pub fn counter_ns(c: u64) -> u64 {
        ((c as u128 * 1_000_000_000) / cpu::counter_hz().max(1) as u128) as u64
    }

    /// Reloj monótono en nanosegundos.
    pub fn now_ns() -> u64 {
        counter_ns(counter())
    }
}
