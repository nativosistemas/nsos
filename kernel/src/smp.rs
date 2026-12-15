//! Varios núcleos (SMP) con un lock grande del kernel.
//!
//! Limine deja los núcleos secundarios esperando (`limine::MP`); [`start`]
//! los arranca con una pila propia cada uno. Cada núcleo tiene su hilo
//! *idle*, su timer y su lugar en el scheduler (`sched`), y corre las cells
//! en paralelo con los demás.
//!
//! El kernel en sí corre en un núcleo a la vez: el **lock grande**
//! ([`enter`]) se toma al entrar al kernel (toda interrupción, excepción o
//! syscall) y se suelta solo en estos lugares, siempre sobre la pila del hilo
//! actual del núcleo:
//!
//! * al volver a una cell, en la ruta de salida de cada arquitectura,
//!   **después** de pasar a la pila del hilo elegido ([`nsos_smp_leave`]);
//! * en el hilo *idle*, justo antes de detener el núcleo ([`idle`]);
//! * al volver a un hilo del kernel, si otro núcleo lo espera: lo cede y lo
//!   vuelve a pedir ([`nsos_smp_yield`]). Sin esto, un núcleo que corre
//!   hilos del kernel uno tras otro no lo soltaba nunca, y el otro quedaba
//!   esperando con su hilo (en la CI, hasta 261 ms). Si el núcleo que lo
//!   recibe así tiene un tick pendiente, no lo cede otra vez antes de que su
//!   hilo corra ([`keep_once`]);
//! * en un hilo (del kernel o en una syscall), durante un trabajo lento que
//!   solo toca datos con lock propio ([`unlocked`]; hoy, el hilo de la
//!   consola mientras escribe en el UART, y `mem_create` mientras busca y
//!   pone a cero los marcos), y al volver a ese hilo después de una
//!   interrupción que lo tomó en el medio (también en [`nsos_smp_yield`]).
//!
//! Así, con el lock, el kernel es monoprocesador: las invariantes de un solo
//! núcleo (las estructuras sin lock propio, las interrupciones apagadas como
//! exclusión) siguen valiendo. Y un hilo que el scheduler deja en la cola no
//! lo puede tomar otro núcleo mientras este todavía corre sobre su pila.
//! Modelo y demostración: `verification/lean/Nsos/Smp.lean`
//! (`stacks_exclusive`).
//!
//! Los hilos del kernel no corren en paralelo entre sí (tienen el lock
//! mientras corren); las cells sí.
//!
//! **Avisos entre núcleos.** Un núcleo ocioso está detenido en su hilo
//! *idle* (`hlt`/`wfi`) hasta la próxima interrupción. Cuando quedan hilos
//! listos, el scheduler le manda a uno una interrupción entre núcleos
//! (`arch::wake_cpu`: una IPI fija del APIC local en x86_64, una SGI del GIC
//! en ARM64); al atenderla, entra al kernel como con cualquier
//! interrupción (toma el lock) y pasa por el scheduler. Así el hilo corre
//! enseguida y no en el próximo tick de ese núcleo. Qué núcleos avisar lo
//! decide `nsos_kcore::sched::kicks` (Kani: `kicks_are_sound`).
//!
//! **Interrupciones de dispositivos.** Cada línea va a un solo núcleo,
//! elegido al entregársela a un driver (`crate::irq::claim`: el núcleo en
//! marcha que menos líneas atiende). El que la recibe entra al kernel como
//! con cualquier otra interrupción.
//!
//! # Invariantes
//! - El lock es del núcleo, no del hilo: un hilo del kernel que cambia de
//!   núcleo lo encuentra tomado por el nuevo.
//! - Nada que corre sin el lock toca estructuras compartidas sin lock
//!   propio: los stubs de entrada solo usan las del propio núcleo y la pila
//!   del hilo actual, el arranque de un secundario solo las de su núcleo
//!   hasta tomar el lock, y lo que corre en [`unlocked`] solo datos con su
//!   propio lock.

use crate::boot::limine;
use crate::kprintln;
use crate::sync::SpinLock;
use alloc::vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

/// Núcleos que maneja el kernel como máximo (los demás quedan detenidos).
pub const MAX_CPUS: usize = 8;

/// Pila de cada hilo *idle* de un núcleo secundario.
const IDLE_STACK: usize = 64 * 1024;

const NONE: usize = usize::MAX;

/// Lock grande: un ticket lock (los núcleos lo reciben en orden) con dueño
/// (para saber si el núcleo que entra ya lo tiene).
struct Bkl {
    next: AtomicUsize,
    serving: AtomicUsize,
    owner: AtomicUsize,
}

/// Al arrancar lo tiene el núcleo 0, el único que corre.
static BKL: Bkl = Bkl {
    next: AtomicUsize::new(1),
    serving: AtomicUsize::new(0),
    owner: AtomicUsize::new(0),
};

/// Núcleos en marcha.
static ONLINE: AtomicUsize = AtomicUsize::new(1);

/// Medición del lock grande por núcleo (para ktest y para ver dónde se
/// nota): ticks del timer, tiempo esperado para tomarlo y espera más larga
/// (en ns), desde [`reset_stats`]. Y la tenencia más larga de cualquiera.
static TICKS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static WAIT_NS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static MAX_WAIT_NS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static MAX_HOLD_NS: AtomicU64 = AtomicU64::new(0);
/// Cuándo tomó el lock cada núcleo (0: no se mide, como el arranque).
static HELD_SINCE: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// Dónde se soltó el lock al terminar la tenencia más larga (un [`Site`]) y
/// el nombre del hilo que corría.
static MAX_HOLD_SITE: AtomicUsize = AtomicUsize::new(0);
static MAX_HOLD_NAME: SpinLock<&'static str> = SpinLock::new("?");
/// Tenencias de más de [`LONG_HOLD_NS`], por lugar donde se soltó.
static LONG_HOLDS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
const LONG_HOLD_NS: u64 = 10_000_000;
/// El nombre del hilo que corre en cada núcleo, para la medición.
static RUNNING: [SpinLock<&'static str>; MAX_CPUS] = [const { SpinLock::new("?") }; MAX_CPUS];

/// Lugar donde se suelta el lock grande.
#[derive(Clone, Copy)]
#[repr(usize)]
enum Site {
    /// Al volver a una cell.
    Cell = 0,
    /// Al volver a un hilo del kernel, porque otro núcleo esperaba.
    Yield = 1,
    /// En el hilo *idle*.
    Idle = 2,
    /// En [`unlocked`].
    Unlocked = 3,
}

/// Nombres de los lugares, en el orden de [`Site`].
pub const SITES: [&str; 4] = ["salida a una cell", "cesión", "idle", "unlocked"];

/// El scheduler avisa qué hilo corre ahora en este núcleo.
pub fn set_running(name: &'static str) {
    *RUNNING[cpu()].lock() = name;
}

/// La tenencia más larga: dónde se soltó y qué hilo corría.
pub fn max_hold_where() -> (&'static str, &'static str) {
    (
        SITES[MAX_HOLD_SITE.load(Ordering::Relaxed) % 4],
        *MAX_HOLD_NAME.lock(),
    )
}

/// Lo más que tardaron, desde [`reset_stats`], la atención de una
/// interrupción (sin el scheduler) y el scheduler, en ns.
static MAX_IRQ_NS: AtomicU64 = AtomicU64::new(0);
static MAX_SCHED_NS: AtomicU64 = AtomicU64::new(0);

/// Anota cuánto tardó la atención de una interrupción (sin el scheduler).
/// Por ahora la mide solo ARM64.
#[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]
pub fn note_irq(ns: u64) {
    MAX_IRQ_NS.fetch_max(ns, Ordering::Relaxed);
}

/// Anota cuánto tardó una pasada del scheduler.
pub fn note_sched(ns: u64) {
    MAX_SCHED_NS.fetch_max(ns, Ordering::Relaxed);
}

/// La syscall más lenta sin cambio de contexto (número y ns) y cuántas
/// pasaron de 10 ms.
static MAX_SYSCALL: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static LONG_SYSCALLS: AtomicU64 = AtomicU64::new(0);

/// Anota cuánto tardó la syscall `nr` (sin ceder la CPU en el medio).
pub fn note_syscall(nr: u64, ns: u64) {
    if ns > LONG_HOLD_NS {
        LONG_SYSCALLS.fetch_add(1, Ordering::Relaxed);
    }
    // Con el lock grande tomado: nadie más escribe el par.
    if ns > MAX_SYSCALL[1].load(Ordering::Relaxed) {
        MAX_SYSCALL[0].store(nr, Ordering::Relaxed);
        MAX_SYSCALL[1].store(ns, Ordering::Relaxed);
    }
}

/// `(número de la syscall más lenta, sus ns, syscalls de más de 10 ms)`.
pub fn max_syscall() -> (u64, u64, u64) {
    (
        MAX_SYSCALL[0].load(Ordering::Relaxed),
        MAX_SYSCALL[1].load(Ordering::Relaxed),
        LONG_SYSCALLS.load(Ordering::Relaxed),
    )
}

/// `(interrupción más lenta, scheduler más lento)`, en ns.
pub fn max_irq_sched() -> (u64, u64) {
    (
        MAX_IRQ_NS.load(Ordering::Relaxed),
        MAX_SCHED_NS.load(Ordering::Relaxed),
    )
}

/// Tenencias de más de 10 ms, en el orden de [`SITES`].
pub fn long_holds() -> [u64; 4] {
    core::array::from_fn(|i| LONG_HOLDS[i].load(Ordering::Relaxed))
}

/// Un tick del timer en este núcleo (lo cuentan las arquitecturas).
pub fn count_tick() {
    TICKS[cpu()].fetch_add(1, Ordering::Relaxed);
}

/// Avisos entre núcleos recibidos por cada núcleo, desde el arranque.
static WAKES: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// Llegó un aviso de otro núcleo a este (lo cuentan las arquitecturas).
pub fn count_wake() {
    WAKES[cpu()].fetch_add(1, Ordering::Relaxed);
}

/// Avisos entre núcleos que recibió el núcleo `c` desde el arranque.
pub fn wakes(c: usize) -> u64 {
    WAKES[c].load(Ordering::Relaxed)
}

/// Pone en cero lo medido.
pub fn reset_stats() {
    for c in 0..MAX_CPUS {
        TICKS[c].store(0, Ordering::Relaxed);
        WAIT_NS[c].store(0, Ordering::Relaxed);
        MAX_WAIT_NS[c].store(0, Ordering::Relaxed);
    }
    MAX_HOLD_NS.store(0, Ordering::Relaxed);
    MAX_IRQ_NS.store(0, Ordering::Relaxed);
    MAX_SYSCALL[0].store(0, Ordering::Relaxed);
    MAX_SYSCALL[1].store(0, Ordering::Relaxed);
    LONG_SYSCALLS.store(0, Ordering::Relaxed);
    MAX_SCHED_NS.store(0, Ordering::Relaxed);
    for l in &LONG_HOLDS {
        l.store(0, Ordering::Relaxed);
    }
}

/// Lo medido en el núcleo `c`: `(ticks, espera total, espera más larga)`.
pub fn cpu_stats(c: usize) -> (u64, u64, u64) {
    (
        TICKS[c].load(Ordering::Relaxed),
        WAIT_NS[c].load(Ordering::Relaxed),
        MAX_WAIT_NS[c].load(Ordering::Relaxed),
    )
}

/// La tenencia más larga del lock (ns).
pub fn max_hold() -> u64 {
    MAX_HOLD_NS.load(Ordering::Relaxed)
}

/// Índice del núcleo actual (0 = el de arranque).
pub fn cpu() -> usize {
    crate::arch::cpu_index()
}

/// Núcleos en marcha.
pub fn online() -> usize {
    ONLINE.load(Ordering::Acquire)
}

/// Toma el lock grande si este núcleo no lo tiene. Se llama al entrar al
/// kernel, con interrupciones apagadas.
pub fn enter() {
    let me = cpu();
    if BKL.owner.load(Ordering::Relaxed) == me {
        return;
    }
    let ticket = BKL.next.fetch_add(1, Ordering::Relaxed);
    if BKL.serving.load(Ordering::Acquire) != ticket {
        let t0 = crate::arch::time::now_ns();
        while BKL.serving.load(Ordering::Acquire) != ticket {
            core::hint::spin_loop();
        }
        let w = crate::arch::time::now_ns().saturating_sub(t0);
        WAIT_NS[me].fetch_add(w, Ordering::Relaxed);
        MAX_WAIT_NS[me].fetch_max(w, Ordering::Relaxed);
    }
    BKL.owner.store(me, Ordering::Relaxed);
    HELD_SINCE[me].store(crate::arch::time::now_ns(), Ordering::Relaxed);
}

/// Suelta el lock grande (lo tiene este núcleo).
fn release(site: Site) {
    let me = cpu();
    debug_assert_eq!(BKL.owner.load(Ordering::Relaxed), me);
    let since = HELD_SINCE[me].load(Ordering::Relaxed);
    if since != 0 {
        let h = crate::arch::time::now_ns().saturating_sub(since);
        if h > LONG_HOLD_NS {
            LONG_HOLDS[site as usize].fetch_add(1, Ordering::Relaxed);
        }
        // Con el lock tomado: nadie más escribe la tenencia más larga.
        if h > MAX_HOLD_NS.load(Ordering::Relaxed) {
            MAX_HOLD_NS.store(h, Ordering::Relaxed);
            MAX_HOLD_SITE.store(site as usize, Ordering::Relaxed);
            *MAX_HOLD_NAME.lock() = *RUNNING[me].lock();
        }
    }
    BKL.owner.store(NONE, Ordering::Relaxed);
    BKL.serving.fetch_add(1, Ordering::Release);
}

/// El hilo actual de cada núcleo corre sin el lock grande ([`unlocked`]).
/// El scheduler lo guarda en el hilo al dejarlo ([`take_free`]) y lo
/// devuelve al núcleo que lo reanuda ([`set_free`]).
static FREE: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];

/// El scheduler deja el hilo actual de este núcleo: ¿corría sin el lock
/// grande? Lo borra del núcleo.
pub fn take_free() -> bool {
    FREE[cpu()].swap(false, Ordering::Relaxed)
}

/// El scheduler eligió en este núcleo un hilo que corre sin el lock grande
/// (`free`) o con él.
pub fn set_free(free: bool) {
    FREE[cpu()].store(free, Ordering::Relaxed);
}

/// Corre `f` sin el lock grande, desde un hilo del kernel o desde una
/// syscall, sin otros locks tomados (si no, otro núcleo con el lock grande
/// podría esperar uno de ellos mientras este espera el grande). Es para trabajo
/// lento que solo toca datos con lock propio (un `SpinLock` o
/// `IrqSpinLock`, nunca las interrupciones apagadas como exclusión): sin
/// esto, el núcleo que lo hace frena toda entrada al kernel de los demás
/// (una cell que hace syscalls en otro núcleo espera a que termine). Se
/// suelta sobre la pila del hilo actual, como pide el modelo (`release` en
/// `Smp.lean`).
///
/// Si llega una interrupción, la ruta de entrada lo vuelve a tomar como
/// siempre, y la de salida lo suelta otra vez al volver a este hilo (en su
/// pila, [`nsos_smp_yield`]): el hilo marca que corre sin el lock
/// ([`FREE`]), y la marca viaja con él si el scheduler lo cambia de núcleo.
/// Antes, el hilo seguía con el lock hasta terminar `f`: el hilo de la
/// consola, interrumpido mientras escribía, lo tenía hasta 22 ms (x86_64) y
/// `mem_create` hasta 86 ms (ARM64 emulado). Al terminar, `f` lo toma.
pub fn unlocked<R>(f: impl FnOnce() -> R) -> R {
    crate::arch::cpu::without_interrupts(|| {
        FREE[cpu()].store(true, Ordering::Relaxed);
        if BKL.owner.load(Ordering::Relaxed) == cpu() {
            release(Site::Unlocked);
        }
    });
    let r = f();
    crate::arch::cpu::without_interrupts(|| {
        FREE[cpu()].store(false, Ordering::Relaxed);
        enter();
    });
    r
}

/// Vueltas a un hilo en [`unlocked`] después de una interrupción (con el
/// lock suelto otra vez), desde el arranque.
static FREE_RESUMES: AtomicU64 = AtomicU64::new(0);

/// Vueltas a un hilo en [`unlocked`] después de una interrupción, desde el
/// arranque.
pub fn free_resumes() -> u64 {
    FREE_RESUMES.load(Ordering::Relaxed)
}

/// ¿Tiene este núcleo el lock grande? (Para las pruebas.)
pub fn holds_lock() -> bool {
    BKL.owner.load(Ordering::Relaxed) == cpu()
}

/// Ruta de salida hacia un hilo del kernel: ya sobre la pila del hilo
/// elegido y con las interrupciones apagadas, si otro núcleo espera el lock
/// se lo cede (el ticket lock lo atiende primero) y lo vuelve a pedir. Así
/// la espera de otro núcleo dura a lo sumo lo que corre el kernel entre dos
/// salidas (un tick), no todo lo que corren los hilos del kernel. La llaman
/// los stubs de cada arquitectura.
///
/// La excepción es [`keep_once`]: el hilo elegido había esperado el lock
/// aquí mismo y todavía no corrió.
#[no_mangle]
extern "C" fn nsos_smp_yield() {
    let me = cpu();
    if FREE[me].load(Ordering::Relaxed) {
        // El hilo estaba en `unlocked`: sigue sin el lock.
        FREE_RESUMES.fetch_add(1, Ordering::Relaxed);
        KEEP[me].store(false, Ordering::Relaxed);
        release(Site::Unlocked);
        return;
    }
    let keep = KEEP[me].swap(false, Ordering::Relaxed);
    if keep
        || BKL.next.load(Ordering::Relaxed) == BKL.serving.load(Ordering::Relaxed).wrapping_add(1)
    {
        return;
    }
    release(Site::Yield);
    enter();
    RESUMED_NS[me].store(crate::arch::time::now_ns(), Ordering::Relaxed);
}

/// Ruta de salida hacia una cell: ya sobre la pila del hilo elegido, suelta
/// el lock. La llaman los stubs de cada arquitectura.
#[no_mangle]
extern "C" fn nsos_smp_leave() {
    KEEP[cpu()].store(false, Ordering::Relaxed);
    release(Site::Cell);
}

/// Cuándo recibió cada núcleo el lock de vuelta en [`nsos_smp_yield`],
/// después de cederlo (0: nunca).
static RESUMED_NS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// La próxima salida de cada núcleo no cede el lock ([`keep_once`]).
static KEEP: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];

/// Cuándo recibió este núcleo el lock de vuelta después de cederlo, al
/// volver a un hilo del kernel (0: nunca). El hilo que había elegido antes
/// de cederlo estuvo esperando hasta ahí, no corriendo.
pub fn resumed_ns() -> u64 {
    RESUMED_NS[cpu()].load(Ordering::Relaxed)
}

/// La próxima salida de este núcleo a un hilo del kernel no cede el lock
/// aunque otro núcleo lo espere. La pide el scheduler cuando el timer llega
/// apenas después de [`resumed_ns`] (el tick quedó pendiente mientras el
/// núcleo esperaba) y vuelve a elegir al mismo hilo: si cediera otra vez, el
/// hilo volvería a esperar sin correr, y con cuatro hilos del kernel en dos
/// núcleos le tocaba siempre al mismo (la prueba de apropiación vio un hilo
/// sin correr en 5 s). Así corre hasta el próximo tick.
pub fn keep_once() {
    KEEP[cpu()].store(true, Ordering::Relaxed);
}

/// Detiene el núcleo hasta la próxima interrupción, soltando el lock
/// mientras tanto. Vuelve con el lock tomado (lo toma la ruta de la
/// interrupción que lo despertó). Solo desde el hilo *idle* o desde código
/// del kernel que espera algo (los tests): sobre la pila del hilo actual.
pub fn idle() {
    crate::arch::cpu::disable_interrupts();
    release(Site::Idle);
    // La interrupción que despierta al núcleo toma el lock.
    crate::arch::cpu::wait_for_interrupt();
    core::sync::atomic::compiler_fence(Ordering::SeqCst);
    // Si no llegó ninguna (un despertar espurio), tomarlo de nuevo.
    crate::arch::cpu::disable_interrupts();
    enter();
    crate::arch::cpu::enable_interrupts();
}

/// Lo que recibe un núcleo secundario al arrancar.
#[repr(C)]
pub struct ApStart {
    /// Índice del núcleo.
    pub index: usize,
    /// Tope de su pila (la del hilo *idle*).
    pub stack_top: u64,
}

/// Arranca los núcleos secundarios (con el lock tomado por el de arranque,
/// después de `sched::init`). Cada uno se prepara solo y espera el lock para
/// sumarse al scheduler.
pub fn start(enabled: bool) {
    let Some(mp) = limine::MP.response() else {
        kprintln!("smp: el bootloader no informa los núcleos; se usa uno");
        return;
    };
    let total = mp.secondaries().count() + 1;
    if !enabled {
        kprintln!("smp: {} núcleos, se usa uno (`nosmp`)", total);
        return;
    }
    // Desde acá se mide cuánto tiene el lock cada núcleo (el arranque, que
    // lo tuvo desde `kmain`, no cuenta).
    HELD_SINCE[0].store(crate::arch::time::now_ns(), Ordering::Relaxed);
    let mut started = 0;
    for info in mp.secondaries().take(MAX_CPUS - 1) {
        let index = started + 1;
        let stack = vec![0u8; IDLE_STACK].leak();
        let top = (stack.as_ptr() as u64 + IDLE_STACK as u64) & !0xF;
        let st = alloc::boxed::Box::leak(alloc::boxed::Box::new(ApStart {
            index,
            stack_top: top,
        }));
        // SAFETY: `ap_entry` es la entrada que espera Limine para un núcleo
        // secundario, y cada núcleo se arranca una vez.
        unsafe { info.start(crate::arch::ap_entry(), st as *const ApStart as u64) };
        started += 1;
    }
    // Esperar (hasta 1 s) que se preparen: no necesitan el lock para eso.
    let t0 = crate::arch::time::now_ns();
    while online() < started + 1 && crate::arch::time::now_ns() - t0 < 1_000_000_000 {
        core::hint::spin_loop();
    }
    kprintln!(
        "smp: {} de {} núcleos en marcha{}",
        online(),
        total,
        if total > MAX_CPUS {
            " (el resto queda detenido)"
        } else {
            ""
        }
    );
}

/// Sigue la entrada de un núcleo secundario (`arch::ap_entry`), ya en su
/// pila: prepara la CPU, toma el lock, se suma al scheduler y queda como
/// su hilo *idle*.
pub extern "C" fn ap_main(start: &'static ApStart) -> ! {
    crate::arch::init_ap(start.index);
    ONLINE.fetch_add(1, Ordering::AcqRel);
    enter();
    crate::sched::add_cpu(start.index);
    crate::arch::time::init_ap();
    crate::arch::cpu::enable_interrupts();
    loop {
        idle();
    }
}
