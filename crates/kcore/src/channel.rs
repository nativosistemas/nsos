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

/// Cola FIFO de a lo sumo `N` mensajes, con el lugar fijo: encolar nunca
/// pide memoria (la del canal se reserva y se cobra al crearlo).
pub struct Ring<M, const N: usize> {
    slots: [Option<M>; N],
    /// Posición del primero.
    head: usize,
    /// Cuántos hay.
    len: usize,
}

impl<M, const N: usize> Ring<M, N> {
    /// Una cola vacía.
    pub fn new() -> Self {
        Ring {
            slots: [const { None }; N],
            head: 0,
            len: 0,
        }
    }

    /// Cuántos mensajes hay.
    pub fn len(&self) -> usize {
        self.len
    }

    /// ¿Está vacía?
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// El mensaje `i` (0 es el primero).
    pub fn get(&self, i: usize) -> Option<&M> {
        if i >= self.len {
            return None;
        }
        self.slots[(self.head + i) % N].as_ref()
    }

    /// Los mensajes, en orden.
    pub fn iter(&self) -> impl Iterator<Item = &M> {
        (0..self.len).filter_map(move |i| self.get(i))
    }

    /// Agrega al final; si no hay lugar, lo devuelve.
    fn push_back(&mut self, m: M) -> Result<(), M> {
        if self.len >= N {
            return Err(m);
        }
        self.slots[(self.head + self.len) % N] = Some(m);
        self.len += 1;
        Ok(())
    }

    fn front_mut(&mut self) -> Option<&mut M> {
        if self.len == 0 {
            return None;
        }
        self.slots[self.head].as_mut()
    }

    fn pop_front(&mut self) -> Option<M> {
        if self.len == 0 {
            return None;
        }
        let m = self.slots[self.head].take();
        self.head = (self.head + 1) % N;
        self.len -= 1;
        m
    }
}

impl<M, const N: usize> Default for Ring<M, N> {
    fn default() -> Self {
        Ring::new()
    }
}

/// Lo que guarda un extremo.
struct Half<M, L, const N: usize> {
    /// Mensajes que le llegan, en orden.
    queue: Ring<M, N>,
    /// El extremo ya no tiene dueños.
    closed: bool,
    /// Quienes esperan recibir en este extremo (`recvWaiters`).
    recv_waiters: L,
    /// Quienes esperan lugar para enviar *hacia* este extremo
    /// (`sendWaiters`).
    send_waiters: L,
}

/// Las colas y listas de espera de un canal. `M` es el mensaje, `L` una
/// lista de espera (el kernel usa `WaitList`; las pruebas, una lista de
/// cells) y `N` los mensajes que entran en cada cola (`QUEUE_LIMIT`). Una
/// lista que hay que despertar se devuelve entera, y en su lugar queda una
/// vacía (`L::default()`), como `wakeAll` en el modelo.
pub struct Channel<M, L, const N: usize> {
    halves: [Half<M, L, N>; 2],
}

/// Lo que queda de un extremo al cerrarlo: su cola (los mensajes se
/// descartan) y las cuatro listas de espera del canal, para despertarlas.
pub struct Closed<M, L, const N: usize> {
    /// Mensajes que nadie va a recibir.
    pub orphans: Ring<M, N>,
    /// Quienes esperaban en este extremo o en su peer.
    pub waiters: [L; 4],
}

impl<M, L: Default, const N: usize> Channel<M, L, N> {
    /// Un canal abierto con las colas vacías.
    pub fn new() -> Self {
        Channel {
            halves: [Half::new(), Half::new()],
        }
    }

    fn half(&self, s: Side) -> &Half<M, L, N> {
        &self.halves[s.index()]
    }

    fn half_mut(&mut self, s: Side) -> &mut Half<M, L, N> {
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
        let dst = self.half_mut(from.peer());
        if dst.closed {
            return Err(Error::PeerClosed);
        }
        if dst.queue.len() >= N {
            return Err(Error::WouldBlock);
        }
        let m = build()?;
        if dst.queue.push_back(m).is_err() {
            // Acaba de ver que hay lugar.
            return Err(Error::WouldBlock);
        }
        Ok(core::mem::take(&mut dst.recv_waiters))
    }

    /// Después de un [`send`](Self::send) con `WouldBlock`, bajo el mismo
    /// lock (`Sys.exec' .waitSend`): la lista donde anotarse para esperar
    /// lugar en la cola del peer. `InvalidArgs` si ya no hay que esperar
    /// (el peer cerró o hay lugar): quien llama reintenta.
    pub fn wait_send(&mut self, from: Side) -> Result<&mut L, Error> {
        let dst = self.half_mut(from.peer());
        if dst.closed || dst.queue.len() < N {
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
    pub fn close(&mut self, at: Side) -> Closed<M, L, N> {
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
    pub fn take_queue(&mut self, at: Side) -> Ring<M, N> {
        core::mem::take(&mut self.half_mut(at).queue)
    }

    /// Los mensajes en la cola de `at`, en orden.
    pub fn queue(&self, at: Side) -> impl Iterator<Item = &M> {
        self.half(at).queue.iter()
    }

    /// La cola de `at`.
    pub fn ring(&self, at: Side) -> &Ring<M, N> {
        &self.half(at).queue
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
        N
    }

    /// Lo que mira `wait` sobre el extremo `at` (ver [`crate::wait`]).
    pub fn state(&self, at: Side) -> crate::wait::ChannelState {
        crate::wait::ChannelState {
            queued: self.queued(at),
            peer_closed: self.is_closed(at.peer()),
            peer_queued: self.queued(at.peer()),
            limit: N,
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

impl<M, L: Default, const N: usize> Default for Channel<M, L, N> {
    fn default() -> Self {
        Channel::new()
    }
}

impl<M, L: Default, const N: usize> Half<M, L, N> {
    fn new() -> Self {
        Half {
            queue: Ring::new(),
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

    type Ch<const N: usize> = Channel<u32, Vec<u32>, N>;

    #[test]
    fn fifo_and_limit() {
        let mut c = Ch::<2>::new();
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
        let mut c = Ch::<2>::new();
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
        let mut c = Ch::<1>::new();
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
        let mut c = Ch::<4>::new();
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
    fn ring_wraps_in_order() {
        let mut c = Ch::<3>::new();
        let mut next = 0;
        let mut want = 0;
        for round in 0..20 {
            while c.send(Side::A, || Ok(next)).is_ok() {
                next += 1;
            }
            assert_eq!(c.queued(Side::B), 3);
            for _ in 0..(1 + round % 3) {
                let (m, (), _) = c.recv_with(Side::B, |_| Ok(())).unwrap();
                assert_eq!(m, want);
                want += 1;
            }
            let q: Vec<u32> = c.queue(Side::B).copied().collect();
            assert_eq!(q, (want..next).collect::<Vec<_>>());
        }
    }

    #[test]
    fn peer_closed_still_delivers_queue() {
        let mut c = Ch::<4>::new();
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
/// (colas de hasta el límite, que es 1 o 2, extremos cerrados o no, listas
/// de espera cualesquiera), cada paso hace exactamente lo que dice su paso
/// del modelo.
#[cfg(kani)]
mod proofs {
    use super::*;

    /// Las listas de espera son una marca: alcanza para ver cuál se
    /// devuelve, cuál queda vacía (0) y cuál no se toca.
    type Ch<const N: usize> = Channel<u8, u8, N>;

    fn any_side() -> Side {
        if kani::any() {
            Side::A
        } else {
            Side::B
        }
    }

    /// Lo que dejaron en la cola de `s` hasta cuatro envíos con quizás un
    /// `recv` en el medio (que corre el comienzo del anillo). Sin `for`
    /// sobre arreglos: Kani lee mal el `IntoIter` de un arreglo.
    fn fill<const N: usize>(c: &mut Ch<N>, s: Side) {
        if kani::any() {
            let m: u8 = kani::any();
            let _ = c.send(s.peer(), || Ok(m));
        }
        if kani::any() {
            let m: u8 = kani::any();
            let _ = c.send(s.peer(), || Ok(m));
        }
        if kani::any() {
            let _ = c.recv_with(s, |_| Ok(()));
        }
        if kani::any() {
            let m: u8 = kani::any();
            let _ = c.send(s.peer(), || Ok(m));
        }
        if kani::any() {
            let m: u8 = kani::any();
            let _ = c.send(s.peer(), || Ok(m));
        }
    }

    /// Un canal cualquiera: colas llenadas con `fill`, cada extremo cerrado
    /// o no, listas cualesquiera.
    fn any_channel<const N: usize>() -> Ch<N> {
        let mut c = Ch::<N>::new();
        fill(&mut c, Side::A);
        fill(&mut c, Side::B);
        if kani::any() {
            let _ = c.close(Side::A);
        }
        if kani::any() {
            let _ = c.close(Side::B);
        }
        *c.recv_waiters(Side::A) = kani::any();
        *c.recv_waiters(Side::B) = kani::any();
        *c.send_waiters(Side::A) = kani::any();
        *c.send_waiters(Side::B) = kani::any();
        c
    }

    /// Un mensaje de la cola, o `NONE` si no hay (sin `Option` ni arreglos:
    /// comparar esos le hace hacer a Kani un `memcmp` con bytes sin
    /// inicializar).
    const NONE: u16 = 256;

    fn msg(m: Option<&u8>) -> u16 {
        match m {
            Some(&x) => x as u16,
            None => NONE,
        }
    }

    /// Lo que hay en un extremo: largo de la cola y sus tres mensajes, si está cerrado, quienes reciben en él y quienes envían
    /// hacia él.
    #[derive(Clone, Copy, PartialEq, Eq)]
    struct End {
        len: usize,
        q0: u16,
        q1: u16,
        q2: u16,
        closed: bool,
        recv_w: u8,
        send_w: u8,
    }

    fn end<const N: usize>(c: &mut Ch<N>, s: Side) -> End {
        let r = c.ring(s);
        let (q0, q1, q2) = (msg(r.get(0)), msg(r.get(1)), msg(r.get(2)));
        End {
            len: c.queued(s),
            q0,
            q1,
            q2,
            closed: c.is_closed(s),
            recv_w: *c.recv_waiters(s),
            // `send_waiters(from)` es la lista del peer de `from`.
            send_w: *c.send_waiters(s.peer()),
        }
    }

    fn snap<const N: usize>(c: &mut Ch<N>, s: Side) -> (End, End) {
        (end(c, s), end(c, s.peer()))
    }

    fn send_check<const N: usize>() {
        let mut c = any_channel::<N>();
        let from = any_side();
        let m: u8 = kani::any();
        let fail: bool = kani::any();
        // `d`: el destino (el peer); `o`: el que envía.
        let (d, o) = snap(&mut c, from.peer());
        let r = c.send(from, || if fail { Err(Error::NoMemory) } else { Ok(m) });
        let (d2, o2) = snap(&mut c, from.peer());
        assert!(o2 == o);
        if d.closed {
            assert!(r == Err(Error::PeerClosed) && d2 == d);
        } else if d.len >= N {
            assert!(r == Err(Error::WouldBlock) && d2 == d);
        } else if fail {
            assert!(r == Err(Error::NoMemory) && d2 == d);
        } else {
            assert!(r == Ok(d.recv_w));
            assert!(d2.len == d.len + 1);
            if d.len == 0 {
                assert!(d2.q0 == m as u16);
            } else if d.len == 1 {
                assert!(d2.q0 == d.q0 && d2.q1 == m as u16);
            } else {
                assert!(d2.q0 == d.q0 && d2.q1 == d.q1 && d2.q2 == m as u16);
            }
            assert!(d2.recv_w == 0 && d2.send_w == d.send_w && d2.closed == d.closed);
        }
        assert!(d2.len <= N);
    }

    /// `send`: falla sin cambiar nada si el peer cerró, si su cola está
    /// llena o si `build` falla; si no, encola al final y devuelve (y vacía)
    /// la lista de quienes reciben en el peer. Nunca pasa del límite.
    #[kani::proof]
    #[kani::unwind(5)]
    fn send_any() {
        if kani::any() {
            send_check::<3>()
        } else {
            send_check::<2>()
        }
    }

    fn recv_check<const N: usize>() {
        let mut c = any_channel::<N>();
        let at = any_side();
        let reject: bool = kani::any();
        let (me, p) = snap(&mut c, at);
        let r = c.recv_with(at, |m| if reject { Err(Error::NoMemory) } else { Ok(*m) });
        let (me2, p2) = snap(&mut c, at);
        assert!(p2 == p);
        match me.q0 {
            NONE => {
                let e = if p.closed {
                    Error::PeerClosed
                } else {
                    Error::WouldBlock
                };
                assert!(r.err() == Some(e) && me2 == me);
            }
            _ if reject => {
                assert!(r.err() == Some(Error::NoMemory) && me2 == me);
            }
            first => {
                assert!(r.is_ok());
                if let Ok((m, got, w)) = r {
                    assert!(m as u16 == first && got == m && w == me.send_w);
                }
                assert!(me2.len + 1 == me.len && me2.q0 == me.q1 && me2.q1 == me.q2);
                // Con límite 3, quedan a lo sumo dos.
                assert!(me2.q2 == NONE);
                assert!(me2.send_w == 0 && me2.recv_w == me.recv_w && me2.closed == me.closed);
            }
        }
    }

    /// `recv_with`: sin mensajes, `PeerClosed` o `WouldBlock` sin cambiar
    /// nada; si `accept` rechaza, nada cambia (el mensaje sigue primero);
    /// si acepta, entrega el primero (FIFO) y devuelve (y vacía) la lista de
    /// quienes envían hacia este extremo.
    #[kani::proof]
    #[kani::unwind(5)]
    fn recv_any() {
        if kani::any() {
            recv_check::<3>()
        } else {
            recv_check::<2>()
        }
    }

    fn wait_check<const N: usize>() {
        let mut c = any_channel::<N>();
        let s = any_side();
        let (me, p) = snap(&mut c, s);
        let recv: bool = kani::any();
        let (should, got) = if recv {
            let should = me.len == 0 && !p.closed;
            (should, c.wait_recv(s).map(|l| *l = 77))
        } else {
            let should = !p.closed && p.len >= N;
            (should, c.wait_send(s).map(|l| *l = 77))
        };
        let (me2, p2) = snap(&mut c, s);
        assert!(got.is_ok() == should);
        if !should {
            assert!(got == Err(Error::InvalidArgs) && me2 == me && p2 == p);
        } else if recv {
            // La lista que dio es la de quienes reciben en `s`.
            assert!(me2 == End { recv_w: 77, ..me } && p2 == p);
        } else {
            // La de quienes envían hacia el peer de `s`.
            assert!(p2 == End { send_w: 77, ..p } && me2 == me);
        }
    }

    /// `wait_recv` y `wait_send`: dan la lista justa exactamente cuando la
    /// condición de espera del modelo vale (`waitRecv`, `waitSend`), y no
    /// cambian nada más.
    #[kani::proof]
    #[kani::unwind(5)]
    fn wait_any() {
        if kani::any() {
            wait_check::<3>()
        } else {
            wait_check::<2>()
        }
    }

    fn close_check<const N: usize>() {
        let mut c = any_channel::<N>();
        let s = any_side();
        let (me, p) = snap(&mut c, s);
        let closed = c.close(s);
        let (me2, p2) = snap(&mut c, s);
        assert!(closed.orphans.len() == me.len);
        let o = &closed.orphans;
        assert!(msg(o.get(0)) == me.q0 && msg(o.get(1)) == me.q1 && msg(o.get(2)) == me.q2);
        let w = &closed.waiters;
        assert!(w[0] == me.recv_w && w[1] == me.send_w && w[2] == p.recv_w && w[3] == p.send_w);
        assert!(me2.closed && me2.len == 0 && me2.recv_w == 0 && me2.send_w == 0);
        assert!(p2.len == p.len && p2.q0 == p.q0 && p2.q1 == p.q1 && p2.q2 == p.q2);
        assert!(p2.closed == p.closed);
        assert!(p2.recv_w == 0 && p2.send_w == 0);
    }

    /// `close`: el extremo queda cerrado y con la cola vacía (sus mensajes
    /// salen como huérfanos, en orden), las cuatro listas salen y quedan
    /// vacías, y la cola del peer no cambia.
    #[kani::proof]
    #[kani::unwind(5)]
    fn close_any() {
        if kani::any() {
            close_check::<3>()
        } else {
            close_check::<2>()
        }
    }
}
