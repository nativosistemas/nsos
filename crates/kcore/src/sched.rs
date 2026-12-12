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

#[cfg(test)]
mod tests {
    use super::*;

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
