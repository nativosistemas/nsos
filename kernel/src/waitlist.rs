//! Listas de espera de los objetos del kernel (canales, cells, líneas de
//! interrupción), cobradas a la memoria del kernel de quien espera.
//!
//! Cada registro es un hilo anotado en la lista de una señal: lo agregan
//! `wait` (paso `scan` de `verification/lean/Nsos/Wait.lean`) y las esperas
//! de `channel_send`, `channel_recv` y `cell_status`, y lo saca quien activa
//! la señal (`wake_all`) o el fin del objeto. Un registro puede quedar viejo
//! después de que el hilo volvió (el modelo lo permite: un despertar de más
//! es inofensivo), y vive en el objeto, que puede haber pagado otro.
//!
//! Antes no se cobraban (punto 4 de `docs/amenazas.md`). Ahora cada registro
//! le cobra [`WAITER_KMEM`] a la cuenta de la cell del hilo que se anota, y
//! se le devuelve cuando el registro se saca o muere con su objeto (`Drop`
//! de [`Waiter`]): lo que ocupa una lista en el heap nunca pasa de lo que
//! pagaron sus registros. Si la cuenta no alcanza, el hilo no queda anotado
//! y la syscall devuelve `NoMemory` sin dormir (dormir sin estar anotado
//! sería un despertar perdido: paso `fail` del modelo). Los hilos del kernel
//! no tienen cuenta y no pagan.

use crate::quota::Account;
use crate::sched::{self, ThreadId};
use alloc::sync::Arc;
use alloc::vec::Vec;
use nsos_abi::Error;

/// Un hilo anotado y quien pagó su registro.
pub struct Waiter {
    pub thread: ThreadId,
    payer: Option<Arc<Account>>,
}

impl Drop for Waiter {
    fn drop(&mut self) {
        if let Some(a) = self.payer.take() {
            a.refund_kmem(WAITER_KMEM);
        }
    }
}

/// Memoria del kernel que paga cada registro. Una lista con `n ≥ 1`
/// registros es un `Vec` con capacidad de a lo sumo `max(4, 2n) ≤ 4n`
/// elementos (crece duplicando, empieza en 4 y nunca se achica: solo se
/// vacía entera, y ahí se libera), más lo que agrega el allocador a su
/// única reserva.
pub const WAITER_KMEM: u64 = (4 * core::mem::size_of::<Waiter>() + 32) as u64;

/// Lista de espera de una señal. Cada hilo aparece a lo sumo una vez.
#[derive(Default)]
pub struct WaitList(Vec<Waiter>);

impl WaitList {
    /// Lista vacía (no reserva nada).
    pub const fn new() -> Self {
        WaitList(Vec::new())
    }

    /// ¿Está anotado `t`?
    pub fn contains(&self, t: ThreadId) -> bool {
        self.0.iter().any(|w| w.thread == t)
    }

    /// Registros en la lista.
    #[allow(dead_code)] // lo usan los tests del kernel
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Lugar reservado en el heap, en registros.
    #[allow(dead_code)] // lo usan los tests del kernel
    pub fn capacity(&self) -> usize {
        self.0.capacity()
    }

    /// Anota a `t`, cobrándole [`WAITER_KMEM`] a `payer`. Si ya estaba, no
    /// cobra nada. `NoMemory` si la cuenta no alcanza (y no lo anota).
    pub fn add(&mut self, t: ThreadId, payer: Option<Arc<Account>>) -> Result<(), Error> {
        if self.contains(t) {
            return Ok(());
        }
        if let Some(a) = &payer {
            a.charge_kmem(WAITER_KMEM)?;
        }
        // Desde acá, si algo falla, el `Drop` de `Waiter` devuelve el cobro.
        let w = Waiter { thread: t, payer };
        if self.0.try_reserve(1).is_err() {
            return Err(Error::NoMemory);
        }
        self.0.push(w);
        Ok(())
    }

    /// Anota al hilo actual, que paga con la cuenta de su cell.
    pub fn add_current(&mut self) -> Result<(), Error> {
        let (t, payer) = sched::current_and_account();
        self.add(t, payer)
    }

    /// Saca todos los registros (deja la lista vacía y sin reserva).
    pub fn take(&mut self) -> Vec<Waiter> {
        core::mem::take(&mut self.0)
    }

    /// Despierta a todos los hilos de la lista y la vacía; los registros se
    /// devuelven a quienes los pagaron.
    pub fn wake_all(&mut self) {
        wake(self.take());
    }
}

/// Despierta a los hilos de `ws` (sacados de una lista con
/// [`WaitList::take`]); al soltarlos se devuelve lo que pagaron.
pub fn wake(ws: Vec<Waiter>) {
    for w in ws {
        sched::wake(w.thread);
    }
}
