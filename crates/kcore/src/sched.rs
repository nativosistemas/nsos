//! Elección del próximo hilo del scheduler, con *handoff*.
//!
//! El kernel (`kernel/src/sched.rs`) arma la cola de listos y para cada hilo
//! dice si es *elegible*: un hilo del kernel o uno de una cell a la que le
//! queda reserva de CPU en el período. [`pick`] elige entre ellos con la
//! regla del modelo `verification/lean/Nsos/Cpu.lean` (`pick`, `tick_pick`):
//!
//! * si el destino del *handoff* (el servidor que `channel_call` acaba de
//!   despertar) está en la cola y es elegible, corre él, aunque no sea el
//!   primero;
//! * si no, el primer elegible de la cola, como sin handoff;
//! * si no hay ningún elegible, nadie tiene derecho a la CPU: corre el
//!   destino del handoff si está en la cola, y si no el primero.
//!
//! Así el handoff nunca le da la CPU a una cell sin reserva cuando otra con
//! reserva la quiere (`pick_respects_reserves`).
//!
//! Con varios núcleos, [`kicks`] elige a qué núcleos ociosos avisar (con una
//! interrupción entre núcleos, IPI) cuando quedan hilos listos, para que los
//! tomen enseguida y no en su próximo tick (`kicks_are_sound`).

/// Índice (en una cola de `n` hilos) del que corre ahora. `eligible(i)`
/// dice si el `i`-ésimo tiene derecho a la CPU en este período; `hint`, el
/// índice del destino del handoff, si está en la cola. `None` solo con la
/// cola vacía.
pub fn pick(n: usize, eligible: impl Fn(usize) -> bool, hint: Option<usize>) -> Option<usize> {
    if n == 0 {
        return None;
    }
    let first = (0..n).find(|&i| eligible(i));
    if let Some(h) = hint.filter(|&h| h < n) {
        if eligible(h) || first.is_none() {
            return Some(h);
        }
    }
    Some(first.unwrap_or(0))
}

/// Núcleos a los que avisar que hay hilos listos, como máscara de bits
/// (núcleos `0..32`). `idle`: los núcleos en marcha que corren su hilo
/// *idle*; `kicked`: los que ya recibieron un aviso y todavía no pasaron por
/// el scheduler; `me`: el núcleo que avisa; `ready`: los hilos en la cola.
///
/// Se avisa a núcleos ociosos, ni al propio ni a uno ya avisado (cada uno
/// toma un hilo de la cola al recibirlo), y a lo sumo a tantos como hilos
/// listos que todavía no tienen un núcleo avisado esperándolos, los de
/// número más bajo primero. Si hay un núcleo ocioso sin avisar y un hilo
/// sin núcleo avisado, alguno recibe el aviso: ningún hilo listo espera el
/// próximo tick mientras un núcleo está libre.
pub fn kicks(idle: u32, kicked: u32, me: usize, ready: usize) -> u32 {
    let mine = if me < 32 { 1u32 << me } else { 0 };
    let mut candidates = idle & !kicked & !mine;
    let mut want = ready.saturating_sub(kicked.count_ones() as usize);
    let mut out = 0;
    while want > 0 && candidates != 0 {
        let low = 1u32 << candidates.trailing_zeros();
        out |= low;
        candidates &= !low;
        want -= 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kicks_idle_others() {
        // Sin hilos listos, nadie.
        assert_eq!(kicks(0b1110, 0, 0, 0), 0);
        // Uno listo: el ocioso más bajo que no es el propio.
        assert_eq!(kicks(0b0111, 0, 0, 1), 0b0010);
        // Dos listos y dos ociosos ajenos.
        assert_eq!(kicks(0b1110, 0, 0, 2), 0b0110);
        // Un núcleo ya avisado cuenta por un hilo.
        assert_eq!(kicks(0b1110, 0b0010, 0, 1), 0);
        assert_eq!(kicks(0b1110, 0b0010, 0, 2), 0b0100);
        // Nunca un núcleo ocupado.
        assert_eq!(kicks(0b0001, 0, 1, 3), 0b0001);
        assert_eq!(kicks(0, 0, 1, 3), 0);
    }

    fn run(el: &[bool], hint: Option<usize>) -> Option<usize> {
        pick(el.len(), |i| el[i], hint)
    }

    #[test]
    fn without_hint_is_first_eligible() {
        assert_eq!(run(&[], None), None);
        assert_eq!(run(&[false, true, true], None), Some(1));
        assert_eq!(run(&[false, false], None), Some(0));
    }

    #[test]
    fn hint_runs_if_eligible() {
        assert_eq!(run(&[true, false, true], Some(2)), Some(2));
        // Sin reserva no se adelanta a quien la tiene.
        assert_eq!(run(&[true, false, true], Some(1)), Some(0));
        // Sin nadie con reserva, corre el destino.
        assert_eq!(run(&[false, false, false], Some(2)), Some(2));
        // Un índice fuera de la cola se ignora.
        assert_eq!(run(&[false, true], Some(7)), Some(1));
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Con cualquier conjunto de núcleos ociosos y avisados (8 núcleos, como
    /// `smp::MAX_CPUS`), cualquier núcleo que avisa y cualquier cantidad de
    /// hilos listos: solo se avisa a núcleos ociosos, ni al propio ni a uno
    /// ya avisado; nunca a más que los hilos listos sin núcleo avisado; y si
    /// queda un núcleo ocioso sin avisar y un hilo sin núcleo avisado, se
    /// avisa a alguno (ningún hilo espera el tick con un núcleo libre).
    #[kani::proof]
    #[kani::unwind(10)]
    fn kicks_are_sound() {
        let idle: u8 = kani::any();
        let kicked: u8 = kani::any();
        let me: usize = kani::any();
        kani::assume(me < 8);
        let ready: usize = kani::any();
        kani::assume(ready <= 16);
        let (idle, kicked) = (idle as u32, kicked as u32);
        let out = kicks(idle, kicked, me, ready);
        assert!(out & !idle == 0);
        assert!(out & kicked == 0);
        assert!(out & (1 << me) == 0);
        let want = ready.saturating_sub(kicked.count_ones() as usize);
        let free = idle & !kicked & !(1u32 << me);
        assert!(out.count_ones() as usize <= want);
        assert!(out.count_ones() as usize == want.min(free.count_ones() as usize));
    }

    const N: usize = 5;

    /// Con cualquier cola de hasta `N` hilos, cualquier elegibilidad y
    /// cualquier destino de handoff: se elige un hilo de la cola (ninguno
    /// solo si está vacía); si alguno tiene derecho a la CPU, el elegido lo
    /// tiene (`tick_pick` del modelo); un destino elegible corre
    /// (`pick_hint`); y sin handoff la elección es la de antes: el primer
    /// elegible, o el primero de la cola.
    #[kani::proof]
    #[kani::unwind(7)]
    fn pick_respects_reserves() {
        let n: usize = kani::any();
        kani::assume(n <= N);
        let el: [bool; N] = kani::any();
        let hint: Option<usize> = kani::any();
        let r = pick(n, |i| el[i], hint);
        let any = (0..n).any(|i| el[i]);
        match r {
            None => assert!(n == 0),
            Some(i) => {
                assert!(i < n);
                if any {
                    assert!(el[i]);
                }
                if let Some(h) = hint {
                    if h < n && (el[h] || !any) {
                        assert!(i == h);
                    }
                }
                if hint.is_none_or(|h| h >= n) {
                    let first = (0..n).find(|&j| el[j]).unwrap_or(0);
                    assert!(i == first);
                }
            }
        }
    }
}
