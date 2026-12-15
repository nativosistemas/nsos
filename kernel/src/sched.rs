//! Scheduler round-robin apropiativo de hilos del kernel, con reservas de
//! CPU por cell.
//!
//! En cada cambio de contexto se le cobra a la cell del hilo que deja la CPU
//! el tiempo que corrió (medido, no por ticks: una cell no esquiva el cobro
//! cediendo justo antes del tick). Para elegir el siguiente, primero se
//! busca en la cola un hilo del kernel o de una cell a la que le quede
//! reserva en el período (`crate::quota`); si no hay, el primero de la cola.
//! Es la regla del modelo `verification/lean/Nsos/Cpu.lean`: con las
//! reservas sumando como mucho el período, cada cell recibe la suya, y la
//! CPU nunca queda ociosa si alguien quiere correr.
//!
//! *Handoff*: `channel_call` arma un handoff antes de mandar el pedido
//! ([`handoff_arm`]); el primer hilo que despierta ese envío (el servidor)
//! queda como destino, y cuando el cliente se bloquea esperando la respuesta
//! el scheduler se lo pasa directo, sin esperar su turno en la cola. La
//! elección la hace `nsos_kcore::sched::pick`, que respeta las reservas
//! (`pick`, `tick_pick` en `Cpu.lean`): un servidor sin reserva no se
//! adelanta a una cell que la tiene.
//!
//! Un cambio de contexto es simplemente devolver a la ruta de interrupción un
//! `TrapFrame` distinto del que se guardó (ver `arch::idt`). Cada hilo tiene
//! su pila de kernel; el hilo de arranque (`kmain`) se convierte en el hilo
//! *idle*, que solo corre cuando la cola está vacía.
//!
//! Con varios núcleos (`crate::smp`) la cola de listos es una sola y cada
//! núcleo tiene su hilo actual, su *idle*, su zombie y su reloj de cobro
//! ([`PerCpu`]). Todo corre con el lock grande del kernel, así que el
//! scheduler no tiene más exclusión que la que ya tenía. Un hilo despertado
//! lo toma el primer núcleo que pase por el scheduler: el suyo con el
//! *handoff*, o uno ocioso, al que se le avisa con una interrupción entre
//! núcleos ([`Scheduler::kick`]) para que no espere su próximo tick.
//!
//! Un hilo puede pertenecer a una cell: entonces corre en anillo 3 con el
//! espacio de direcciones de la cell, y al cambiar a él se cargan su CR3 y
//! su pila de kernel (TSS y `syscall`).

use crate::arch::TrapFrame;
use crate::cell::Cell;
use crate::smp::MAX_CPUS;
use crate::sync::IrqSpinLock;
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::mem::size_of;

/// Identificador de hilo.
pub type ThreadId = u64;

/// Pila de kernel de cada hilo.
pub const STACK_SIZE: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Ready,
    Running,
    /// Esperando un evento (`wake`).
    Blocked,
    Dead,
}

struct Thread {
    id: ThreadId,
    name: &'static str,
    /// `None` para el hilo de arranque (usa la pila de Limine).
    _stack: Option<Box<[u8]>>,
    frame: *mut TrapFrame,
    state: State,
    /// Cell dueña (None = hilo de kernel).
    cell: Option<Arc<Cell>>,
    /// Tope de la pila de kernel (para entradas desde anillo 3).
    kstack_top: u64,
    /// Hilo de servicio del kernel (la consola): no termina nunca y no
    /// cuenta en [`live_threads`].
    daemon: bool,
    /// Corre sin el lock grande de SMP (`smp::unlocked`). Se guarda acá
    /// cuando el hilo deja su núcleo y vuelve al núcleo que lo reanuda
    /// (`smp::take_free`, `smp::set_free`).
    free: bool,
}

// SAFETY: `frame` apunta dentro de la pila propia del hilo; solo el scheduler
// (bajo su lock) lo lee o escribe.
unsafe impl Send for Thread {}

/// Lo de cada núcleo.
struct PerCpu {
    /// ¿Ya se sumó al scheduler?
    online: bool,
    current: ThreadId,
    idle: ThreadId,
    /// Hilo muerto cuya pila aún no se puede liberar (podríamos estar en ella).
    zombie: Option<Thread>,
    /// Cuándo empezó a correr el hilo actual (para cobrarle su tiempo).
    since_ns: u64,
    /// ¿Corrió alguna vez un hilo de una cell en este núcleo?
    ran_cell: bool,
    /// ¿Se le avisó que hay hilos listos y todavía no pasó por el
    /// scheduler? (Ver [`Scheduler::kick`].)
    kicked: bool,
}

impl PerCpu {
    const OFF: PerCpu = PerCpu {
        online: false,
        current: 0,
        idle: 0,
        zombie: None,
        since_ns: 0,
        ran_cell: false,
        kicked: false,
    };
}

/// Nombres de hilos del kernel cuyo tiempo se cuenta (`kernel_times`).
const KERNEL_NAMES: usize = 32;

struct Scheduler {
    threads: Vec<Thread>,
    ready: VecDeque<ThreadId>,
    cpus: [PerCpu; MAX_CPUS],
    next_id: ThreadId,
    switches: u64,
    /// Plazos de `wait`: `(instante en ns, hilo)`. Se despierta al hilo al
    /// vencer (ver [`wake_at`]). Puede quedar alguno de un hilo que ya volvió:
    /// un despertar de más es inofensivo porque toda espera vuelve a mirar.
    timers: Vec<(u64, ThreadId)>,
    /// Handoff armado: `(quien lo armó, destino)`. El destino es el primer
    /// hilo que despierta quien lo armó (ver [`handoff_arm`]).
    handoff: Option<(ThreadId, Option<ThreadId>)>,
    /// Veces que corrió el destino de un handoff.
    handoffs: u64,
    /// Avisos mandados a núcleos ociosos ([`Scheduler::kick`]).
    kicks: u64,
    /// Tiempo de CPU de cada hilo del kernel (menos los *idle*), por nombre:
    /// con varios núcleos, lo corren con el lock grande.
    kernel_ns: Vec<(&'static str, u64)>,
}

impl Scheduler {
    fn find(&mut self, id: ThreadId) -> Option<&mut Thread> {
        self.threads.iter_mut().find(|t| t.id == id)
    }

    /// Lo del núcleo actual.
    fn here(&mut self) -> &mut PerCpu {
        &mut self.cpus[crate::smp::cpu()]
    }

    /// Hilo actual del núcleo actual.
    fn current(&self) -> ThreadId {
        self.cpus[crate::smp::cpu()].current
    }

    /// ¿Es `id` el hilo actual de algún núcleo?
    fn running(&self, id: ThreadId) -> bool {
        self.cpus.iter().any(|c| c.online && c.current == id)
    }

    /// Si quedan hilos listos y hay núcleos ociosos (en su hilo *idle*), les
    /// avisa con una interrupción entre núcleos (`arch::wake_cpu`) para que
    /// pasen por el scheduler ya, y no en su próximo tick. A cuáles lo
    /// decide `nsos_kcore::sched::kicks`: ni al propio ni a uno ya avisado,
    /// y no a más que los hilos listos. Se llama con un hilo nuevo en la
    /// cola y al terminar de elegir (quedó alguno sin núcleo).
    ///
    /// Con el lock grande (como todo el scheduler): un núcleo ocioso no
    /// puede tomar un hilo entre que se lo mira y se le avisa. Un aviso de
    /// más (el núcleo pasó por el scheduler antes por su timer) solo lo
    /// hace pasar otra vez.
    fn kick(&mut self) {
        let me = crate::smp::cpu();
        let (mut idle, mut kicked) = (0u32, 0u32);
        for (i, c) in self.cpus.iter().enumerate() {
            if c.online && c.current == c.idle {
                idle |= 1 << i;
            }
            if c.kicked {
                kicked |= 1 << i;
            }
        }
        let to = nsos_kcore::sched::kicks(idle, kicked, me, self.ready.len());
        for (i, c) in self.cpus.iter_mut().enumerate() {
            if to & (1 << i) != 0 {
                c.kicked = true;
                self.kicks += 1;
                crate::arch::wake_cpu(i);
            }
        }
    }
}

static SCHED: IrqSpinLock<Option<Scheduler>> = IrqSpinLock::new(None);

/// Inicializa el scheduler: el contexto actual pasa a ser el hilo idle.
pub fn init() {
    let idle = Thread {
        id: 0,
        name: "idle",
        _stack: None,
        frame: core::ptr::null_mut(),
        state: State::Running,
        cell: None,
        kstack_top: 0,
        daemon: true,
        free: false,
    };
    let mut cpus = [const { PerCpu::OFF }; MAX_CPUS];
    cpus[0] = PerCpu {
        online: true,
        since_ns: crate::arch::time::now_ns(),
        ..PerCpu::OFF
    };
    *SCHED.lock() = Some(Scheduler {
        threads: vec![idle],
        ready: VecDeque::new(),
        cpus,
        next_id: 1,
        switches: 0,
        timers: Vec::new(),
        handoff: None,
        handoffs: 0,
        kicks: 0,
        kernel_ns: Vec::with_capacity(KERNEL_NAMES),
    });
}

/// Suma el núcleo `cpu` al scheduler: el contexto actual (su arranque)
/// pasa a ser su hilo *idle*.
pub fn add_cpu(cpu: usize) {
    let mut g = SCHED.lock();
    let s = g.as_mut().expect("scheduler sin inicializar");
    let id = s.next_id;
    s.next_id += 1;
    s.threads.push(Thread {
        id,
        name: "idle",
        _stack: None,
        frame: core::ptr::null_mut(),
        state: State::Running,
        cell: None,
        kstack_top: 0,
        daemon: true,
        free: false,
    });
    s.cpus[cpu] = PerCpu {
        online: true,
        current: id,
        idle: id,
        zombie: None,
        since_ns: crate::arch::time::now_ns(),
        ran_cell: false,
        kicked: false,
    };
}

/// Núcleos en los que corrió alguna vez el hilo de una cell.
pub fn cpus_with_cells() -> usize {
    SCHED
        .lock()
        .as_ref()
        .map(|s| s.cpus.iter().filter(|c| c.ran_cell).count())
        .unwrap_or(0)
}

extern "C" fn thread_trampoline(closure: *mut Box<dyn FnOnce() + Send>) -> ! {
    // SAFETY: `spawn` pasó un `Box::into_raw` de exactamente este tipo y es
    // la única vez que se reconstruye.
    let f = unsafe { Box::from_raw(closure) };
    f();
    exit()
}

/// Crea un hilo de kernel que ejecuta `f`.
pub fn spawn(name: &'static str, f: impl FnOnce() + Send + 'static) -> ThreadId {
    let closure: Box<Box<dyn FnOnce() + Send>> = Box::new(Box::new(f));
    let init = TrapFrame::kernel_thread(
        thread_trampoline as *const () as u64,
        Box::into_raw(closure) as u64,
    );
    add_thread(name, init, None)
}

/// Crea el hilo principal de una cell: empieza en `entry` (modo usuario)
/// con la pila de usuario que termina en `user_stack_top`.
pub fn spawn_user(
    name: &'static str,
    cell: Arc<Cell>,
    entry: u64,
    user_stack_top: u64,
) -> ThreadId {
    let init = TrapFrame::user_thread(entry, user_stack_top);
    add_thread(name, init, Some(cell))
}

fn add_thread(name: &'static str, mut init: TrapFrame, cell: Option<Arc<Cell>>) -> ThreadId {
    let mut stack = vec![0u8; STACK_SIZE].into_boxed_slice();
    let top = (stack.as_mut_ptr() as u64 + STACK_SIZE as u64) & !0xF;
    let frame = crate::arch::initial_frame(top, &mut init);
    debug_assert!(
        frame as u64 >= stack.as_ptr() as u64
            && frame as u64 + size_of::<TrapFrame>() as u64 <= top
    );
    // SAFETY: `frame` está dentro de `stack`, alineado a 8 y sin alias.
    unsafe { frame.write(init) };
    let mut g = SCHED.lock();
    let s = g.as_mut().expect("scheduler sin inicializar");
    let id = s.next_id;
    s.next_id += 1;
    s.threads.push(Thread {
        id,
        name,
        _stack: Some(stack),
        frame,
        state: State::Ready,
        cell,
        kstack_top: top,
        daemon: false,
        free: false,
    });
    s.ready.push_back(id);
    s.kick();
    id
}

/// Termina el hilo actual.
pub fn exit() -> ! {
    {
        let mut g = SCHED.lock();
        let s = g.as_mut().expect("scheduler sin inicializar");
        let cur = s.current();
        assert_ne!(cur, s.here().idle, "el hilo idle no puede terminar");
        s.find(cur).unwrap().state = State::Dead;
    }
    crate::arch::yield_now();
    unreachable!("un hilo muerto volvió a ejecutarse");
}

/// Elige el próximo hilo. Se llama desde la ruta de interrupción con
/// interrupciones deshabilitadas.
pub fn schedule(frame: *mut TrapFrame) -> *mut TrapFrame {
    timed(frame, false)
}

/// Como [`schedule`], desde el timer: el hilo actual pierde la CPU, salvo
/// que todavía no haya corrido. Eso pasa cuando su núcleo lo eligió, cedió
/// el lock grande de SMP a otro núcleo y lo recibió de vuelta con este tick
/// pendiente (`smp::resumed_ns`): el hilo vuelve al frente de la cola y el
/// núcleo no cede el lock en esta salida (`smp::keep_once`). Si no, perdía
/// su turno sin correr, y con cuatro hilos del kernel en dos núcleos uno
/// podía no correr nunca.
pub fn tick(frame: *mut TrapFrame) -> *mut TrapFrame {
    timed(frame, true)
}

/// Medio tick, en ns: un hilo que recibió el lock hace menos que esto
/// todavía no corrió (el tick estaba pendiente).
const GRACE_NS: u64 = 1_000_000_000 / crate::TIMER_HZ as u64 / 2;

fn timed(frame: *mut TrapFrame, tick: bool) -> *mut TrapFrame {
    let t0 = crate::arch::time::now_ns();
    let next = schedule_inner(frame, tick);
    crate::smp::note_sched(crate::arch::time::now_ns().saturating_sub(t0));
    next
}

fn schedule_inner(frame: *mut TrapFrame, tick: bool) -> *mut TrapFrame {
    let mut g = SCHED.lock();
    let Some(s) = g.as_mut() else { return frame };

    // Ya estamos en la pila del hilo actual: la del zombie anterior de este
    // núcleo se puede liberar sin riesgo.
    s.here().zombie = None;
    // Si se le había avisado, ya pasó por acá.
    s.here().kicked = false;

    let cur_id = s.current();
    let idle = s.here().idle;
    let now = crate::arch::time::now_ns();
    let ran = now.saturating_sub(s.here().since_ns);
    {
        let cur = s.find(cur_id).expect("hilo actual inexistente");
        cur.frame = frame;
        cur.free = crate::smp::take_free();
        if cur.state == State::Running {
            cur.state = State::Ready;
        }
        // Lo que corrió se le cobra a la reserva de su cell.
        if let Some(c) = &cur.cell {
            c.account.cpu_charge(ran, now);
        }
    }
    if cur_id != idle {
        let cur = s.find(cur_id).expect("hilo actual inexistente");
        if cur.cell.is_none() {
            let name = cur.name;
            if let Some((_, t)) = s.kernel_ns.iter_mut().find(|(n, _)| *n == name) {
                *t += ran;
            } else if s.kernel_ns.len() < KERNEL_NAMES {
                // Sin reservar memoria acá (lo mide la prueba del heap): los
                // nombres de más no se cuentan.
                s.kernel_ns.push((name, ran));
            }
        }
    }
    // Plazos vencidos: esos hilos vuelven a la cola.
    if !s.timers.is_empty() {
        let now = crate::arch::time::now_ns();
        let mut i = 0;
        while i < s.timers.len() {
            if s.timers[i].0 <= now {
                let (_, id) = s.timers.swap_remove(i);
                let running = s.running(id);
                if let Some(t) = s.threads.iter_mut().find(|t| t.id == id) {
                    if t.state == State::Blocked {
                        t.state = State::Ready;
                        // El actual vuelve a la cola más abajo (y el de otro
                        // núcleo, cuando ese núcleo pase por acá).
                        if !running {
                            s.ready.push_back(id);
                        }
                    }
                }
            } else {
                i += 1;
            }
        }
    }
    let cur_state = s.find(cur_id).expect("hilo actual inexistente").state;
    // ¿El actual esperaba el lock y todavía no corrió? (ver [`tick`]).
    let mut waited = false;
    // Bloqueado o muerto: no vuelve a la cola.
    if cur_state == State::Ready && cur_id != idle {
        let resumed = crate::smp::resumed_ns();
        if tick && resumed > s.here().since_ns && now.saturating_sub(resumed) < GRACE_NS {
            s.ready.push_front(cur_id);
            waited = true;
        } else {
            s.ready.push_back(cur_id);
        }
    }

    // El destino de un handoff que armó el hilo que deja la CPU (se usa una
    // sola vez).
    let target = match s.handoff {
        Some((from, to)) if from == cur_id => {
            s.handoff = None;
            to
        }
        _ => None,
    };
    let hint = target.and_then(|t| s.ready.iter().position(|&id| id == t));
    // Primero, quien tiene derecho a la CPU en este período: un hilo del
    // kernel o uno de una cell que todavía tiene reserva
    // (`nsos_kcore::sched::pick`).
    let eligible = |i: usize| {
        s.threads
            .iter()
            .find(|t| t.id == s.ready[i])
            .is_some_and(|t| {
                t.cell
                    .as_ref()
                    .is_none_or(|c| c.account.cpu_in_reserve(now))
            })
    };
    let next_id = match nsos_kcore::sched::pick(s.ready.len(), eligible, hint) {
        Some(i) => {
            if hint == Some(i) {
                s.handoffs += 1;
            }
            s.ready.remove(i).expect("posición válida")
        }
        None => idle,
    };
    if cur_state == State::Dead {
        let pos = s.threads.iter().position(|t| t.id == cur_id).unwrap();
        s.here().zombie = Some(s.threads.swap_remove(pos));
    }
    if next_id != cur_id {
        s.switches += 1;
    } else if waited {
        crate::smp::keep_once();
    }
    let here = s.here();
    here.current = next_id;
    here.since_ns = now;
    // Lo que quedó en la cola (un plazo vencido, el hilo que este núcleo
    // dejó), para un núcleo ocioso.
    if !s.ready.is_empty() {
        s.kick();
    }
    let next = s
        .threads
        .iter_mut()
        .find(|t| t.id == next_id)
        .expect("hilo listo inexistente");
    next.state = State::Running;
    crate::smp::set_running(next.name);
    crate::smp::set_free(next.free);
    if next.cell.is_some() {
        s.cpus[crate::smp::cpu()].ran_cell = true;
    }
    let next = s
        .threads
        .iter_mut()
        .find(|t| t.id == next_id)
        .expect("hilo listo inexistente");
    match &next.cell {
        Some(c) => {
            crate::arch::set_kernel_stack(next.kstack_top);
            // SAFETY: raíces de una cell viva (una cell que termina pone las
            // suyas en 0 antes de liberarlas, y su hilo ya no vuelve).
            unsafe { crate::arch::enter_cell(c.root(), c.user_root()) };
        }
        // SAFETY: el espacio del kernel mapea todo lo que el kernel usa.
        None => unsafe { crate::arch::paging::switch_to(crate::mm::kernel_root()) },
    }
    next.frame
}

/// Marca el hilo actual como bloqueado. No cambia de contexto: el llamador
/// suelta sus locks y luego llama a `arch::yield_now()`. Si entre medio llega
/// un `wake`, el hilo simplemente sigue corriendo (no se pierde el aviso).
pub fn block_current() {
    let mut g = SCHED.lock();
    let s = g.as_mut().expect("scheduler sin inicializar");
    let cur = s.current();
    s.find(cur).unwrap().state = State::Blocked;
}

/// Despierta un hilo bloqueado (no hace nada si no lo está o ya no existe).
pub fn wake(id: ThreadId) {
    let mut g = SCHED.lock();
    let Some(s) = g.as_mut() else { return };
    let current = s.current();
    // El primer hilo que despierta quien armó un handoff es su destino.
    let mut target = false;
    if let Some((from, to @ None)) = &mut s.handoff {
        if *from == current && id != current {
            *to = Some(id);
            target = true;
        }
    }
    let running = s.running(id);
    if let Some(t) = s.find(id) {
        if t.state == State::Blocked {
            // Un hilo que se marcó bloqueado pero todavía no cedió su núcleo
            // sigue corriendo.
            if running {
                t.state = State::Running;
            } else {
                t.state = State::Ready;
                s.ready.push_back(id);
                // El destino de un handoff corre en este núcleo cuando quien
                // lo armó se bloquee: no hace falta otro.
                if !target {
                    s.kick();
                }
            }
        }
    }
}

/// Arma un handoff para el hilo actual: el primer hilo que despierte (el
/// servidor que recibe el pedido de `channel_call`) es el destino, y la
/// próxima vez que el actual deje la CPU corre él si tiene derecho a ella
/// (`nsos_kcore::sched::pick`). Se usa una sola vez; [`handoff_disarm`] lo
/// descarta si no hizo falta.
pub fn handoff_arm() {
    let mut g = SCHED.lock();
    let Some(s) = g.as_mut() else { return };
    s.handoff = Some((s.current(), None));
}

/// Descarta el handoff del hilo actual, si sigue armado.
pub fn handoff_disarm() {
    let mut g = SCHED.lock();
    let Some(s) = g.as_mut() else { return };
    if s.handoff.is_some_and(|(from, _)| from == s.current()) {
        s.handoff = None;
    }
}

/// Veces que corrió el destino de un handoff.
pub fn handoffs() -> u64 {
    SCHED.lock().as_ref().map(|s| s.handoffs).unwrap_or(0)
}

/// Avisos mandados a núcleos ociosos desde el arranque.
pub fn kicks() -> u64 {
    SCHED.lock().as_ref().map(|s| s.kicks).unwrap_or(0)
}

/// Despierta al hilo actual cuando el reloj llegue a `deadline_ns` (si
/// para entonces sigue bloqueado). Reemplaza un plazo anterior del mismo hilo.
pub fn wake_at(deadline_ns: u64) {
    let mut g = SCHED.lock();
    let s = g.as_mut().expect("scheduler sin inicializar");
    let cur = s.current();
    s.timers.retain(|&(_, t)| t != cur);
    s.timers.push((deadline_ns, cur));
}

/// Quita el plazo del hilo actual, si tenía.
pub fn cancel_wake_at() {
    let mut g = SCHED.lock();
    let Some(s) = g.as_mut() else { return };
    let cur = s.current();
    s.timers.retain(|&(_, t)| t != cur);
}

/// El hilo actual y la cuenta de su cell (`None` si es un hilo del kernel),
/// en una sola toma del lock: es lo que paga un registro en una lista de
/// espera (`waitlist`).
pub fn current_and_account() -> (ThreadId, Option<Arc<crate::quota::Account>>) {
    let mut g = SCHED.lock();
    let Some(s) = g.as_mut() else {
        return (0, None);
    };
    let cur = s.current();
    let account = s
        .find(cur)
        .and_then(|t| t.cell.as_ref())
        .map(|c| c.account.clone());
    (cur, account)
}

/// Cell del hilo actual.
pub fn current_cell() -> Option<Arc<Cell>> {
    let mut g = SCHED.lock();
    let s = g.as_mut()?;
    let cur = s.current();
    s.find(cur).and_then(|t| t.cell.clone())
}

/// Desde la ruta de interrupción: termina el hilo actual y elige otro.
pub fn exit_from_trap(frame: *mut TrapFrame) -> *mut TrapFrame {
    {
        let mut g = SCHED.lock();
        let s = g.as_mut().expect("scheduler sin inicializar");
        let cur = s.current();
        s.find(cur).unwrap().state = State::Dead;
    }
    schedule(frame)
}

/// Hilos vivos sin contar el idle ni los de servicio.
pub fn live_threads() -> usize {
    let g = SCHED.lock();
    g.as_ref()
        .map(|s| s.threads.iter().filter(|t| !t.daemon).count())
        .unwrap_or(0)
}

/// Crea un hilo de servicio del kernel: como [`spawn`], pero no termina y
/// no cuenta en [`live_threads`] (así `wait_all` no lo espera).
pub fn spawn_daemon(name: &'static str, f: impl FnOnce() + Send + 'static) -> ThreadId {
    let id = spawn(name, f);
    let mut g = SCHED.lock();
    if let Some(t) = g.as_mut().and_then(|s| s.find(id)) {
        t.daemon = true;
    }
    id
}

/// Tiempo de CPU de los hilos del kernel por nombre, de mayor a menor.
pub fn kernel_times() -> Vec<(&'static str, u64)> {
    let mut v = SCHED
        .lock()
        .as_ref()
        .map(|s| s.kernel_ns.clone())
        .unwrap_or_default();
    v.sort_by_key(|e| core::cmp::Reverse(e.1));
    v
}

/// Cambios de contexto realizados.
pub fn switches() -> u64 {
    SCHED.lock().as_ref().map(|s| s.switches).unwrap_or(0)
}

/// Id del hilo actual.
pub fn current() -> ThreadId {
    SCHED.lock().as_ref().map(|s| s.current()).unwrap_or(0)
}

/// Desde el hilo idle: espera (con `hlt`, soltando el lock grande) a que no
/// quede ningún otro hilo.
pub fn wait_all() {
    while live_threads() > 0 {
        crate::smp::idle();
    }
}
