//! Líneas de interrupción entregadas a drivers en user-space (objeto `Irq`).
//!
//! Sigue el modelo `verification/lean/Nsos/Irq.lean`:
//!
//! * `claim` reclama la línea (a lo sumo un dueño, `claim_exclusive`), le
//!   elige un núcleo y la programa habilitada en el controlador (IOAPIC o
//!   GIC) hacia ese núcleo.
//! * `on_irq` (paso `deliver`), desde la ruta de interrupción: enmascara la
//!   línea, marca `IRQ_PENDING` y despierta a quienes esperan con `wait`. El
//!   kernel no toca el dispositivo.
//! * `IrqLine::ack` (`irq_ack`, paso `ack`): borra `IRQ_PENDING` y
//!   desenmascara, en un solo paso bajo el lock del objeto.
//! * `Drop` (paso `release`): enmascara y suelta la línea.
//!
//! Invariante (`IrqModel.Inv`): con dueño, la línea está enmascarada
//! exactamente cuando hay `IRQ_PENDING`; sin dueño, enmascarada.
//!
//! **Reparto entre núcleos.** Cada línea va a un solo núcleo, que se elige
//! al reclamarla: entre los núcleos en marcha, el que menos líneas atiende
//! (`nsos_kcore::irq::IrqSpread`, Kani: `spread_picks_least`). El núcleo
//! que la recibe entra al kernel como con cualquier interrupción (toma el
//! lock grande, `crate::smp`), así que el protocolo no cambia: `on_irq`,
//! `ack` y `watch` siguen serializados aunque corran en núcleos distintos.
//! La línea queda en su núcleo hasta que se suelta (no se mueve después).

use crate::smp::MAX_CPUS;
use crate::sync::IrqSpinLock;
use crate::waitlist::{self, WaitList};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use nsos_kcore::irq::{IrqClaims, IrqSpread, SPREAD_CPUS};

// `IrqSpread::assign` devuelve un índice menor que los núcleos en marcha.
const _: () = assert!(MAX_CPUS <= SPREAD_CPUS);

/// Interrupciones entregadas a líneas con dueño (lo consultan los tests).
static DELIVERED: AtomicU64 = AtomicU64::new(0);
/// Entregadas por cada núcleo.
static DELIVERED_ON: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// Entregadas en un núcleo que no es el de su línea.
static ELSEWHERE: AtomicU64 = AtomicU64::new(0);

/// Interrupciones entregadas a drivers desde el arranque.
pub fn delivered() -> u64 {
    DELIVERED.load(Ordering::Relaxed)
}

/// Interrupciones entregadas a drivers por el núcleo `c` desde el arranque.
pub fn delivered_on(c: usize) -> u64 {
    DELIVERED_ON.get(c).map_or(0, |d| d.load(Ordering::Relaxed))
}

/// Interrupciones que llegaron a otro núcleo que el de su línea (tendría
/// que ser 0).
pub fn delivered_elsewhere() -> u64 {
    ELSEWHERE.load(Ordering::Relaxed)
}

struct State {
    /// `IRQ_PENDING`.
    pending: bool,
    /// Hilos esperando `IRQ_PENDING` con `wait`.
    waiters: WaitList,
}

/// Una línea de interrupción con dueño.
pub struct IrqLine {
    /// GSI (pin del IOAPIC) en x86_64, INTID del GIC en ARM64.
    pub line: u32,
    /// Núcleo que la recibe.
    pub cpu: usize,
    state: IrqSpinLock<State>,
}

static CLAIMS: IrqSpinLock<IrqClaims> = IrqSpinLock::new(IrqClaims::new());
/// Cuántas líneas atiende cada núcleo.
static SPREAD: IrqSpinLock<IrqSpread> = IrqSpinLock::new(IrqSpread::new());
/// Objetos vivos, para encontrarlos desde la interrupción.
static LINES: IrqSpinLock<Vec<(u32, Weak<IrqLine>)>> = IrqSpinLock::new(Vec::new());

/// Reclama `line` para un driver. `None` si el controlador no la entrega o
/// si ya tiene dueño (por ejemplo, dos dispositivos que comparten línea: el
/// segundo driver sigue sin interrupciones). La línea va al núcleo en
/// marcha que menos líneas atiende.
pub fn claim(line: u32) -> Option<Arc<IrqLine>> {
    if !crate::arch::irq::valid(line) || !CLAIMS.lock().claim(line) {
        return None;
    }
    let cpu = SPREAD.lock().assign(crate::smp::online().min(MAX_CPUS));
    let obj = Arc::new(IrqLine {
        line,
        cpu,
        state: IrqSpinLock::new(State {
            pending: false,
            waiters: WaitList::new(),
        }),
    });
    LINES.lock().push((line, Arc::downgrade(&obj)));
    crate::arch::irq::route(line, cpu);
    Some(obj)
}

/// Llegó la interrupción de `line` (con las interrupciones apagadas).
pub fn on_irq(line: u32) {
    crate::arch::irq::mask(line);
    let obj = LINES
        .lock()
        .iter()
        .find(|(l, _)| *l == line)
        .and_then(|(_, w)| w.upgrade());
    let Some(obj) = obj else {
        // Sin dueño: queda enmascarada (`unowned_silent`).
        return;
    };
    let waiters = {
        let mut st = obj.state.lock();
        st.pending = true;
        DELIVERED.fetch_add(1, Ordering::Relaxed);
        let me = crate::smp::cpu();
        DELIVERED_ON[me].fetch_add(1, Ordering::Relaxed);
        if me != obj.cpu {
            ELSEWHERE.fetch_add(1, Ordering::Relaxed);
        }
        st.waiters.take()
    };
    waitlist::wake(waiters);
}

impl IrqLine {
    /// `irq_ack`: borra `IRQ_PENDING` y desenmascara. Si el dispositivo
    /// sigue con la línea activa, la interrupción vuelve a llegar.
    pub fn ack(&self) {
        let mut st = self.state.lock();
        st.pending = false;
        crate::arch::irq::unmask(self.line);
    }

    /// Paso `scan` de `wait`: ¿hay `IRQ_PENDING`? Si no y `register`, deja
    /// anotado al hilo actual (lo despierta `on_irq`).
    pub fn watch(&self, register: bool) -> Result<bool, nsos_abi::Error> {
        let mut st = self.state.lock();
        if !st.pending && register {
            st.waiters.add_current()?;
        }
        Ok(st.pending)
    }
}

impl Drop for IrqLine {
    fn drop(&mut self) {
        crate::arch::irq::mask(self.line);
        LINES
            .lock()
            .retain(|(l, w)| *l != self.line && w.strong_count() > 0);
        SPREAD.lock().release(self.cpu);
        CLAIMS.lock().release(self.line);
    }
}
