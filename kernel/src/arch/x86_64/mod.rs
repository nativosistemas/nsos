//! Código dependiente de x86_64.

pub mod apic;
pub mod cpu;
pub mod gdt;
pub mod idt;
pub mod ioapic;
pub mod iommu;
pub mod kpti;
pub mod paging;
pub mod port;
pub mod serial;
pub mod syscall;
pub mod trap;

use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicU64, Ordering};
use port::Port;

pub use idt::{initial_frame, TrapFrame};
pub use syscall::set_kernel_stack;

/// Pasa a las tablas del kernel de la cell que va a correr y deja lista la
/// de usuario para el stub de salida (KPTI, con PCID si hay).
///
/// # Safety
/// `kernel` y `user` son las raíces de una cell viva.
pub unsafe fn enter_cell(kernel: u64, user: u64) {
    // SAFETY: delegada al llamador.
    unsafe { kpti::enter_cell(kernel, user) };
}

/// Código de excepción de un fallo de página (`ExitStatus::Faulted`).
pub const FAULT_PAGE: u64 = 14;
/// Código de excepción de ejecutar una página sin permiso (NX): también #PF.
pub const FAULT_EXEC: u64 = 14;
/// Código de excepción de leer el contador de la CPU (`rdtsc`) desde una
/// cell: #GP, por CR4.TSD.
pub const FAULT_TIMER: u64 = 13;

/// Dispositivos que hay que mapear después de `mm::init`: el IOAPIC (COM1
/// es un puerto de E/S y el APIC local lo mapea `time::init`).
pub fn init_devices() {
    ioapic::init();
}

/// Líneas de interrupción para drivers: pines del IOAPIC.
pub mod irq {
    pub use super::ioapic::{mask, route, unmask, valid};
}

/// Entropía de la CPU para el generador del kernel (`random`): `rdseed`
/// (entropía directa de la fuente) y, si no alcanza, `rdrand` (la salida del
/// DRBG de la CPU, resembrado por la misma fuente). Cada valor de 64 bits que
/// la CPU entrega acredita 64 bits: se confía en el generador de la CPU
/// (ver docs/amenazas.md). `name` recibe el nombre de cada fuente usada.
pub fn entropy(e: &mut nsos_kcore::drbg::Entropy, name: &mut dyn FnMut(&'static str)) {
    let (_, ebx7, _, _) = cpu::cpuid(7, 0);
    let (_, _, ecx1, _) = cpu::cpuid(1, 0);
    type Read = fn() -> Option<u64>;
    let sources: [(&str, bool, Read); 2] = [
        ("rdseed", ebx7 & (1 << 18) != 0, || {
            // SAFETY: CPUID.7.0:EBX[18] dice que la CPU tiene `rdseed`.
            unsafe { cpu::rdseed() }
        }),
        ("rdrand", ecx1 & (1 << 30) != 0, || {
            // SAFETY: CPUID.1:ECX[30] dice que la CPU tiene `rdrand`.
            unsafe { cpu::rdrand() }
        }),
    ];
    for (n, present, read) in sources {
        if !present || e.ready() {
            continue;
        }
        let mut got = false;
        for _ in 0..8 {
            if let Some(v) = read() {
                e.add(&v.to_le_bytes(), 64);
                got = true;
            }
        }
        if got {
            name(n);
        }
    }
}

/// En x86_64 no hay device tree: los dispositivos están en direcciones
/// fijas o en PCI.
pub fn discover(_memmap: &crate::boot::limine::Memmap) {}

/// Ajustes que dependen de la línea de comandos: `nopcid` apaga PCID (KPTI
/// vacía entonces la TLB en cada cambio de tablas; ver `kpti`).
pub fn configure(has_flag: &dyn Fn(&str) -> bool) {
    kpti::want_pcid(!has_flag("nopcid"));
}

/// Breakpoint de software (`int3`); el kernel lo cuenta y sigue.
pub fn breakpoint() {
    // SAFETY: int3 genera #BP, que el handler atiende y retorna.
    unsafe { asm!("int3") };
}

/// Interrupciones y reloj.
pub mod time {
    use super::{apic, cpu};

    /// Arranca el timer del scheduler a `hz` interrupciones por segundo.
    pub fn init(hz: u32) {
        apic::init(hz);
        crate::kprintln!(
            "apic: timer a {} Hz, TSC ~{} MHz",
            hz,
            apic::tsc_hz() / 1_000_000
        );
    }

    /// Arranca el timer de un núcleo secundario.
    pub fn init_ap() {
        apic::init_ap();
    }

    /// Interrupciones de timer desde el arranque.
    pub fn ticks() -> u64 {
        apic::ticks()
    }

    /// Contador libre de la CPU (TSC); utilizable antes de `init`.
    pub fn counter() -> u64 {
        cpu::rdtsc()
    }

    /// Convierte una diferencia de [`counter`] a nanosegundos (después de
    /// `init`, que calibra el TSC).
    pub fn counter_ns(c: u64) -> u64 {
        let hz = apic::tsc_hz().max(1);
        ((c as u128 * 1_000_000_000) / hz as u128) as u64
    }

    /// Reloj monótono en nanosegundos.
    pub fn now_ns() -> u64 {
        counter_ns(counter())
    }
}

/// Inicialización temprana de la CPU: GDT/TSS e IDT. Las interrupciones
/// siguen deshabilitadas.
pub fn init_cpu() {
    gdt::init();
    idt::init();
    syscall::init(0);
}

/// Índice del núcleo actual (`crate::smp`): sale del selector de su TSS.
#[inline]
pub fn cpu_index() -> usize {
    gdt::cpu_index()
}

/// Raíz del kernel que carga un núcleo secundario al arrancar
/// ([`ap_entry`]): las tablas de Limine no mapean el heap, donde está su
/// pila.
#[no_mangle]
static NSOS_AP_CR3: AtomicU64 = AtomicU64::new(0);

// Entrada de un núcleo secundario (Limine: `rdi` = su `limine_mp_info`, en
// el HHDM, con las tablas de Limine; NX y CR0.WP ya activos). Lee el
// argumento (`smp::ApStart`), pasa a las tablas del kernel y a su pila, y
// sigue en `smp::ap_main`.
global_asm!(
    r#"
.section .text
.global nsos_ap_entry
nsos_ap_entry:
    cli
    mov rdi, [rdi + {extra}]
    mov rax, [rip + NSOS_AP_CR3]
    mov cr3, rax
    mov rsp, [rdi + 8]
    xor ebp, ebp
    call {main}
    ud2
"#,
    extra = const crate::boot::limine::MP_EXTRA_ARGUMENT,
    main = sym crate::smp::ap_main,
);

extern "C" {
    fn nsos_ap_entry();
}

/// Dirección donde arranca un núcleo secundario (se le pasa a Limine).
/// Antes deja anotado lo que necesita la entrada.
pub fn ap_entry() -> u64 {
    NSOS_AP_CR3.store(crate::mm::kernel_root(), Ordering::Relaxed);
    nsos_ap_entry as *const () as u64
}

/// Prepara un núcleo secundario, ya en las tablas del kernel y en su pila:
/// GDT, TSS (el suyo), IDT, `syscall`, las protecciones de la CPU y su APIC
/// local (el timer arranca en [`time::init_ap`]; acá solo se anota su ID
/// para los avisos entre núcleos). No toma el lock grande ni
/// toca estructuras compartidas salvo las propias del núcleo.
pub fn init_ap(index: usize) {
    gdt::load(index);
    idt::load();
    syscall::init(index);
    kpti::loaded_plain(crate::mm::kernel_root());
    paging::harden_ap();
    apic::register_cpu(index);
}

/// Avisa al núcleo `index` que hay hilos listos (`crate::sched`): le manda
/// una interrupción entre núcleos y, al atenderla, pasa por el scheduler.
pub fn wake_cpu(index: usize) {
    if core::hint::black_box(false) {
        apic::send_wake(index)
    } // prueba negativa: sin aviso
}

/// Cede la CPU al scheduler mediante una interrupción de software.
pub fn yield_now() {
    // SAFETY: el vector YIELD tiene stub e entrada en la IDT; el handler
    // guarda y restaura el contexto completo.
    unsafe { asm!("int {v}", v = const idt::YIELD_VECTOR, options(nomem)) };
}

/// Deshabilita interrupciones y detiene la CPU para siempre.
pub fn halt_forever() -> ! {
    loop {
        // SAFETY: `cli; hlt` no accede a memoria; solo detiene este núcleo.
        unsafe { asm!("cli", "hlt", options(nomem, nostack)) };
    }
}

/// Código de salida para el dispositivo `isa-debug-exit` de QEMU.
#[derive(Clone, Copy)]
#[repr(u32)]
pub enum QemuExit {
    /// QEMU termina con estado `(0x10 << 1) | 1 = 33`.
    Success = 0x10,
    /// QEMU termina con estado `(0x11 << 1) | 1 = 35`.
    Failure = 0x11,
}

/// Termina QEMU si se lanzó con `-device isa-debug-exit,iobase=0xf4`.
/// En hardware real (o sin el dispositivo) no hace nada y se detiene.
pub fn qemu_exit(code: QemuExit) -> ! {
    // Lo que quedó en el búfer de la consola sale antes de apagar.
    crate::console::flush();
    // SAFETY: 0xF4 es el puerto que configuramos para isa-debug-exit en los
    // scripts de QEMU; en un PC sin ese dispositivo el puerto no está mapeado
    // y la escritura se ignora.
    let p: Port<u32> = unsafe { Port::new(0xF4) };
    p.write(code as u32);
    halt_forever()
}
