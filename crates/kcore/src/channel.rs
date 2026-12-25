//! Colas de un canal: la parte del IPC que no depende del scheduler.
//!
//! Un canal es un par de extremos. Cada extremo tiene la cola de los mensajes
//! que le llegan, si ya está cerrado, y dos listas de espera: quienes esperan
//! recibir en él y quienes esperan lugar para enviarle. El kernel guarda un
//! [`Channel`] bajo el lock del canal y hace con él cada syscall de canal; lo
//! que necesita el scheduler (dormir, despertar) queda del lado del kernel:
//! este módulo solo dice *a quién* despertar y *en qué lista* anotar.
//!
//! Cada método es un paso del modelo `Sys` de
//! `verification/lean/Nsos/System.lean` sobre las colas, después de
//! resolver el handle:
//!
//! | Modelo (`Sys.exec'`) | Aquí |
//! |---|---|
//! | `.send` (desde que tiene el extremo) | [`Channel::send`] |
//! | `.waitSend` | [`Channel::wait_send`] |
//! | `.recv` | [`Channel::recv_with`] |
//! | `.waitRecv` | [`Channel::wait_recv`] |
//! | `Sys.gc` sobre un extremo muerto | [`Channel::close`] (`Drop for Endpoint`) y [`Channel::take_queue`] (`ipc_gc`) |
//!
//! `crates/kcore/tests/ipc_model.rs` repite trazas del modelo (generadas por
//! `lake exe tracegen`) sobre este código, la `CSpace` y el recolector reales,
//! y exige los mismos resultados y el mismo estado después de cada paso.

use alloc::collections::VecDeque;
use nsos_abi::Error;

/// Uno de los dos extremos de un canal (`Obj.endpoint par lado` en el
/// modelo: `A` es `false`, `B` es `true`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Side {
    /// El primero que devuelve `channel_create`.
    A,
    /// El segundo.
    B,
}

impl Side {
    /// El otro extremo (`Obj.peer`).
    pub fn peer(self) -> Side {
        match self {
            Side::A => Side::B,
            Side::B => Side::A,
        }
    }

    fn index(self) -> usize {
        match self {
            Side::A => 0,
            Side::B => 1,
        }
    }
}

/// Lo que guarda un extremo.
struct Half<M, L> {
    /// Mensajes que le llegan, en orden.
    queue: VecDeque<M>,
    /// El extremo ya no tiene dueños.
    closed: bool,
    /// Quienes esperan recibir en este extremo (`recvWaiters`).
    recv_waiters: L,
    /// Quienes esperan lugar para enviar *hacia* este extremo
    /// (`sendWaiters`).
    send_waiters: L,
}

/// Las colas y listas de espera de un canal. `M` es el mensaje y `L` una
/// lista de espera (el kernel usa `WaitList`; las pruebas, una lista de
/// cells). Una lista que hay que despertar se devuelve entera, y en su lugar
/// queda una vacía (`L::default()`), como `wakeAll` en el modelo.
pub struct Channel<M, L> {
    halves: [Half<M, L>; 2],
    /// Mensajes que entran en cada cola (`QUEUE_LIMIT`).
    limit: usize,
}

/// Lo que queda de un extremo al cerrarlo: su cola (los mensajes se
/// descartan) y las cuatro listas de espera del canal, para despertarlas.
pub struct Closed<M, L> {
    /// Mensajes que nadie va a recibir.
    pub orphans: VecDeque<M>,
    /// Quienes esperaban en este extremo o en su peer.
    pub waiters: [L; 4],
}

impl<M, L: Default> Channel<M, L> {
    /// Un canal abierto con las colas vacías; en cada una entran `limit`
    /// mensajes.
    pub fn new(limit: usize) -> Self {
        Channel {
            halves: [Half::new(), Half::new()],
            limit,
        }
    }

    fn half(&self, s: Side) -> &Half<M, L> {
        &self.halves[s.index()]
    }

    fn half_mut(&mut self, s: Side) -> &mut Half<M, L> {
        &mut self.halves[s.index()]
    }

    /// Envía desde `from` hacia su peer (`Sys.exec' .send`, desde que la
    /// cell tiene el extremo con `SEND`). `PeerClosed` si el peer cerró y
    /// `WouldBlock` si su cola está llena; si no, arma el mensaje con
    /// `build` (que puede fallar: así quien llama saca las capacidades del
    /// emisor solo si el envío va a tener éxito) y lo encola al final.
    /// Devuelve a quienes esperaban recibir en el peer, para despertarlos.
    pub fn send(
        &mut self,
        from: Side,
        build: impl FnOnce() -> Result<M, Error>,
    ) -> Result<L, Error> {
        let limit = self.limit;
        let dst = self.half_mut(from.peer());
        if dst.closed {
            return Err(Error::PeerClosed);
        }
        if dst.queue.len() >= limit {
            return Err(Error::WouldBlock);
        }
        let m = build()?;
        dst.queue.push_back(m);
        Ok(core::mem::take(&mut dst.recv_waiters))
    }

    /// Después de un [`send`](Self::send) con `WouldBlock`, bajo el mismo
    /// lock (`Sys.exec' .waitSend`): la lista donde anotarse para esperar
    /// lugar en la cola del peer. `InvalidArgs` si ya no hay que esperar
    /// (el peer cerró o hay lugar): quien llama reintenta.
    pub fn wait_send(&mut self, from: Side) -> Result<&mut L, Error> {
        let limit = self.limit;
        let dst = self.half_mut(from.peer());
        if dst.closed || dst.queue.len() < limit {
            return Err(Error::InvalidArgs);
        }
        Ok(&mut dst.send_waiters)
    }

    /// Recibe en `at` (`Sys.exec' .recv`). Con un mensaje en la cola, se lo
    /// pasa a `accept` (que, por ejemplo, mueve sus capacidades a la CSpace
    /// del receptor) y solo si `accept` acepta lo saca: si `accept` falla,
    /// la cola y las listas quedan exactamente como estaban y vuelve su
    /// error (en el modelo, un paso que falla no cambia nada). Devuelve el
    /// mensaje, lo que devolvió `accept` y a quienes esperaban lugar para
    /// enviar a `at`. Sin mensajes: `PeerClosed` si el peer cerró y
    /// `WouldBlock` si no.
    pub fn recv_with<R>(
        &mut self,
        at: Side,
        accept: impl FnOnce(&mut M) -> Result<R, Error>,
    ) -> Result<(M, R, L), Error> {
        let peer_closed = self.half(at.peer()).closed;
        let me = self.half_mut(at);
        let Some(front) = me.queue.front_mut() else {
            return Err(if peer_closed {
                Error::PeerClosed
            } else {
                Error::WouldBlock
            });
        };
        let r = accept(front)?;
        let Some(m) = me.queue.pop_front() else {
            // `front_mut` acaba de encontrar un mensaje.
            return Err(Error::WouldBlock);
        };
        Ok((m, r, core::mem::take(&mut me.send_waiters)))
    }

    /// Después de un [`recv_with`](Self::recv_with) con `WouldBlock`, bajo
    /// el mismo lock (`Sys.exec' .waitRecv`): la lista donde anotarse para
    /// esperar un mensaje en `at`. `InvalidArgs` si ya no hay que esperar
    /// (hay un mensaje o el peer cerró): quien llama reintenta.
    pub fn wait_recv(&mut self, at: Side) -> Result<&mut L, Error> {
        let peer_closed = self.half(at.peer()).closed;
        let me = self.half_mut(at);
        if !me.queue.is_empty() || peer_closed {
            return Err(Error::InvalidArgs);
        }
        Ok(&mut me.recv_waiters)
    }

    /// Cierra `at` porque ya nadie lo tiene (`Sys.gc` sobre un extremo
    /// muerto): descarta su cola y saca a todos los que esperaban en él o en
    /// su peer, porque ninguno puede seguir esperando.
    pub fn close(&mut self, at: Side) -> Closed<M, L> {
        let me = self.half_mut(at);
        me.closed = true;
        let orphans = core::mem::take(&mut me.queue);
        let w0 = core::mem::take(&mut me.recv_waiters);
        let w1 = core::mem::take(&mut me.send_waiters);
        let peer = self.half_mut(at.peer());
        let w2 = core::mem::take(&mut peer.recv_waiters);
        let w3 = core::mem::take(&mut peer.send_waiters);
        Closed {
            orphans,
            waiters: [w0, w1, w2, w3],
        }
    }

    /// Vacía la cola de `at` sin cerrarlo (lo usa el recolector con los
    /// extremos que marcó como basura: al soltar la cola caen sus últimas
    /// referencias y se cierran con [`close`](Self::close)).
    pub fn take_queue(&mut self, at: Side) -> VecDeque<M> {
        core::mem::take(&mut self.half_mut(at).queue)
    }

    /// Los mensajes en la cola de `at`, en orden.
    pub fn queue(&self, at: Side) -> impl Iterator<Item = &M> {
        self.half(at).queue.iter()
    }

    /// Cuántos mensajes hay en la cola de `at`.
    pub fn queued(&self, at: Side) -> usize {
        self.half(at).queue.len()
    }

    /// ¿Está cerrado `at`?
    pub fn is_closed(&self, at: Side) -> bool {
        self.half(at).closed
    }

    /// Mensajes que entran en cada cola.
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Lo que mira `wait` sobre el extremo `at` (ver [`crate::wait`]).
    pub fn state(&self, at: Side) -> crate::wait::ChannelState {
        crate::wait::ChannelState {
            queued: self.queued(at),
            peer_closed: self.is_closed(at.peer()),
            peer_queued: self.queued(at.peer()),
            limit: self.limit,
        }
    }

    /// La lista de quienes esperan recibir en `at` (la que despiertan un
    /// envío hacia `at` y el cierre). Para `wait`, que se anota sin haber
    /// fallado antes.
    pub fn recv_waiters(&mut self, at: Side) -> &mut L {
        &mut self.half_mut(at).recv_waiters
    }

    /// La lista de quienes esperan lugar para enviar *desde* `from` (la que
    /// despiertan un `recv` del peer y el cierre). Para `wait`.
    pub fn send_waiters(&mut self, from: Side) -> &mut L {
        &mut self.half_mut(from.peer()).send_waiters
    }
}

impl<M, L: Default> Half<M, L> {
    fn new() -> Self {
        Half {
            queue: VecDeque::new(),
            closed: false,
            recv_waiters: L::default(),
            send_waiters: L::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;

    type Ch = Channel<u32, Vec<u32>>;

    #[test]
    fn fifo_and_limit() {
        let mut c = Ch::new(2);
        c.recv_waiters(Side::B).push(7);
        assert_eq!(c.send(Side::A, || Ok(1)).unwrap(), vec![7]);
        assert_eq!(c.send(Side::A, || Ok(2)).unwrap(), Vec::<u32>::new());
        assert_eq!(c.send(Side::A, || Ok(3)), Err(Error::WouldBlock));
        c.wait_send(Side::A).unwrap().push(9);
        assert_eq!(c.queued(Side::B), 2);
        let (m, (), w) = c.recv_with(Side::B, |_| Ok(())).unwrap();
        assert_eq!((m, w), (1, vec![9]));
        assert_eq!(c.wait_send(Side::A).err(), Some(Error::InvalidArgs));
        let (m, (), _) = c.recv_with(Side::B, |_| Ok(())).unwrap();
        assert_eq!(m, 2);
        assert_eq!(
            c.recv_with(Side::B, |_| Ok(())).err(),
            Some(Error::WouldBlock)
        );
        assert!(c.wait_recv(Side::B).is_ok());
    }

    #[test]
    fn build_error_changes_nothing() {
        let mut c = Ch::new(2);
        c.recv_waiters(Side::B).push(7);
        assert_eq!(
            c.send(Side::A, || Err(Error::BadHandle)),
            Err(Error::BadHandle)
        );
        assert_eq!(c.queued(Side::B), 0);
        assert_eq!(*c.recv_waiters(Side::B), vec![7]);
    }

    #[test]
    fn rejected_recv_keeps_message_and_waiters() {
        let mut c = Ch::new(1);
        c.send(Side::A, || Ok(1)).unwrap();
        c.send_waiters(Side::A).push(9);
        assert_eq!(
            c.recv_with(Side::B, |m| {
                *m = 5; // lo que toque `accept` queda (el kernel devuelve las capacidades)
                Err::<(), _>(Error::NoMemory)
            })
            .err(),
            Some(Error::NoMemory)
        );
        assert_eq!(c.queue(Side::B).copied().collect::<Vec<_>>(), [5]);
        assert_eq!(*c.send_waiters(Side::A), vec![9]);
    }

    #[test]
    fn close_wakes_everyone_and_drops_queue() {
        let mut c = Ch::new(4);
        c.send(Side::B, || Ok(1)).unwrap();
        c.recv_waiters(Side::A).push(1);
        c.send_waiters(Side::B).push(2);
        c.recv_waiters(Side::B).push(3);
        c.send_waiters(Side::A).push(4);
        let closed = c.close(Side::A);
        assert_eq!(closed.orphans.len(), 1);
        let mut all: Vec<u32> = closed.waiters.into_iter().flatten().collect();
        all.sort();
        assert_eq!(all, [1, 2, 3, 4]);
        assert_eq!(c.send(Side::B, || Ok(2)), Err(Error::PeerClosed));
        assert_eq!(
            c.recv_with(Side::B, |_| Ok(())).err(),
            Some(Error::PeerClosed)
        );
        assert_eq!(c.wait_recv(Side::B).err(), Some(Error::InvalidArgs));
        assert_eq!(c.wait_send(Side::B).err(), Some(Error::InvalidArgs));
    }

    #[test]
    fn peer_closed_still_delivers_queue() {
        let mut c = Ch::new(4);
        c.send(Side::A, || Ok(1)).unwrap();
        c.close(Side::A);
        let (m, (), _) = c.recv_with(Side::B, |_| Ok(())).unwrap();
        assert_eq!(m, 1);
        assert_eq!(
            c.recv_with(Side::B, |_| Ok(())).err(),
            Some(Error::PeerClosed)
        );
    }
}

/// Pruebas de Kani (ver `verification/kani.md`): desde un canal cualquiera
/// (colas de hasta el límite, extremos cerrados o no, listas de espera
/// cualesquiera), cada paso hace exactamente lo que dice su paso del modelo.
#[cfg(kani)]
mod proofs {
    use super::*;
    use alloc::vec::Vec;

    /// Las listas de espera son una marca: alcanza para ver cuál se
    /// devuelve, cuál queda vacía (0) y cuál no se toca.
    type Ch = Channel<u8, u8>;

    fn any_side() -> Side {
        if kani::any() {
            Side::A
        } else {
            Side::B
        }
    }

    fn idx(s: Side) -> usize {
        s.index()
    }

    /// Un canal cualquiera con límite 1 o 2.
    fn any_channel() -> Ch {
        let limit: usize = if kani::any() { 1 } else { 2 };
        let mut c = Ch::new(limit);
        for s in [Side::A, Side::B] {
            let n: usize = kani::any();
            kani::assume(n <= limit);
            for _ in 0..n {
                let m: u8 = kani::any();
                let _ = c.send(s.peer(), || Ok(m));
            }
        }
        for s in [Side::A, Side::B] {
            if kani::any() {
                let _ = c.close(s);
            }
        }
        for s in [Side::A, Side::B] {
            *c.recv_waiters(s) = kani::any();
            *c.send_waiters(s) = kani::any();
        }
        c
    }

    /// Todo el estado: colas, cerrados y las cuatro listas (por lado:
    /// quienes reciben en él y quienes envían hacia él).
    #[derive(PartialEq, Eq)]
    struct Snap {
        queue: [Vec<u8>; 2],
        closed: [bool; 2],
        recv_w: [u8; 2],
        send_w: [u8; 2],
    }

    fn snap(c: &mut Ch) -> Snap {
        Snap {
            queue: [
                c.queue(Side::A).copied().collect(),
                c.queue(Side::B).copied().collect(),
            ],
            closed: [c.is_closed(Side::A), c.is_closed(Side::B)],
            recv_w: [*c.recv_waiters(Side::A), *c.recv_waiters(Side::B)],
            // `send_waiters(from)` es la lista del peer de `from`.
            send_w: [*c.send_waiters(Side::B), *c.send_waiters(Side::A)],
        }
    }

    /// `send`: falla sin cambiar nada si el peer cerró, si su cola está
    /// llena o si `build` falla; si no, encola al final y devuelve (y vacía)
    /// la lista de quienes reciben en el peer. Nunca pasa del límite.
    #[kani::proof]
    #[kani::unwind(4)]
    fn send_any() {
        let mut c = any_channel();
        let from = any_side();
        let dst = idx(from.peer());
        let m: u8 = kani::any();
        let fail: bool = kani::any();
        let before = snap(&mut c);
        let r = c.send(from, || if fail { Err(Error::NoMemory) } else { Ok(m) });
        let after = snap(&mut c);
        if before.closed[dst] {
            assert!(r == Err(Error::PeerClosed) && after == before);
        } else if before.queue[dst].len() >= c.limit() {
            assert!(r == Err(Error::WouldBlock) && after == before);
        } else if fail {
            assert!(r == Err(Error::NoMemory) && after == before);
        } else {
            assert!(r == Ok(before.recv_w[dst]));
            let mut q = before.queue[dst].clone();
            q.push(m);
            assert!(after.queue[dst] == q);
            assert!(after.recv_w[dst] == 0);
            assert!(after.queue[1 - dst] == before.queue[1 - dst]);
            assert!(after.closed == before.closed && after.send_w == before.send_w);
            assert!(after.recv_w[1 - dst] == before.recv_w[1 - dst]);
        }
        assert!(after.queue[dst].len() <= c.limit());
    }

    /// `recv_with`: sin mensajes, `PeerClosed` o `WouldBlock` sin cambiar
    /// nada; si `accept` rechaza, nada cambia (el mensaje sigue primero);
    /// si acepta, entrega el primero (FIFO) y devuelve (y vacía) la lista de
    /// quienes envían hacia este extremo.
    #[kani::proof]
    #[kani::unwind(4)]
    fn recv_any() {
        let mut c = any_channel();
        let at = any_side();
        let me = idx(at);
        let reject: bool = kani::any();
        let before = snap(&mut c);
        let r = c.recv_with(at, |m| if reject { Err(Error::NoMemory) } else { Ok(*m) });
        let after = snap(&mut c);
        match before.queue[me].first() {
            None => {
                let e = if before.closed[1 - me] {
                    Error::PeerClosed
                } else {
                    Error::WouldBlock
                };
                assert!(r.err() == Some(e) && after == before);
            }
            Some(_) if reject => {
                assert!(r.err() == Some(Error::NoMemory) && after == before);
            }
            Some(&first) => {
                assert!(r.ok() == Some((first, first, before.send_w[me])));
                assert!(after.queue[me][..] == before.queue[me][1..]);
                assert!(after.send_w[me] == 0);
                assert!(after.queue[1 - me] == before.queue[1 - me]);
                assert!(after.closed == before.closed && after.recv_w == before.recv_w);
                assert!(after.send_w[1 - me] == before.send_w[1 - me]);
            }
        }
    }

    /// `wait_recv` y `wait_send`: dan la lista justa exactamente cuando la
    /// condición de espera del modelo vale (`waitRecv`, `waitSend`), y no
    /// cambian nada más.
    #[kani::proof]
    #[kani::unwind(4)]
    fn wait_any() {
        let mut c = any_channel();
        let s = any_side();
        let me = idx(s);
        let peer = idx(s.peer());
        let before = snap(&mut c);
        let limit = c.limit();
        let recv: bool = kani::any();
        let (should, got) = if recv {
            let should = before.queue[me].is_empty() && !before.closed[peer];
            (should, c.wait_recv(s).map(|l| *l = 77))
        } else {
            let should = !before.closed[peer] && before.queue[peer].len() >= limit;
            (should, c.wait_send(s).map(|l| *l = 77))
        };
        let after = snap(&mut c);
        assert!(got.is_ok() == should);
        if !should {
            assert!(got == Err(Error::InvalidArgs) && after == before);
        } else if recv {
            // La lista que dio es la de quienes reciben en `s`.
            assert!(after.recv_w[me] == 77 && after.recv_w[peer] == before.recv_w[peer]);
            assert!(after.queue == before.queue && after.closed == before.closed);
            assert!(after.send_w == before.send_w);
        } else {
            // La de quienes envían hacia el peer de `s`.
            assert!(after.send_w[peer] == 77 && after.send_w[me] == before.send_w[me]);
            assert!(after.queue == before.queue && after.closed == before.closed);
            assert!(after.recv_w == before.recv_w);
        }
    }

    /// `close`: el extremo queda cerrado y con la cola vacía (sus mensajes
    /// salen como huérfanos), las cuatro listas salen y quedan vacías, y la
    /// cola del peer no cambia.
    #[kani::proof]
    #[kani::unwind(4)]
    fn close_any() {
        let mut c = any_channel();
        let s = any_side();
        let me = idx(s);
        let peer = idx(s.peer());
        let before = snap(&mut c);
        let closed = c.close(s);
        let after = snap(&mut c);
        assert!(closed.orphans.iter().copied().collect::<Vec<u8>>() == before.queue[me]);
        assert!(
            closed.waiters
                == [
                    before.recv_w[me],
                    before.send_w[me],
                    before.recv_w[peer],
                    before.send_w[peer]
                ]
        );
        assert!(after.closed[me] && after.closed[peer] == before.closed[peer]);
        assert!(after.queue[me].is_empty() && after.queue[peer] == before.queue[peer]);
        assert!(after.recv_w == [0, 0] && after.send_w == [0, 0]);
    }
}
