//! Reloj de grano grueso para las cells sin la capacidad `Clock`.
//!
//! Medir tiempos con precisión de nanosegundos es la base de los canales
//! laterales de tiempo (`docs/amenazas.md`, punto 1): una cell que cronometra
//! sus propios accesos a memoria puede ver qué líneas de caché tocó otra.
//! Por eso `clock_monotonic` sin la capacidad devuelve el tiempo redondeado
//! hacia abajo a un múltiplo de [`CLOCK_COARSE_NS`]. El valor sigue siendo
//! monótono, así que los plazos y las esperas siguen andando; lo que se pierde
//! es la resolución que hace falta para medir un acierto o un fallo de caché.
//!
//! El modelo de Lean (`verification/lean/Nsos/Clock.lean`) y las pruebas de
//! Kani de este archivo demuestran las mismas propiedades sobre `coarse`.

use nsos_abi::syscall::CLOCK_COARSE_NS;

/// `ns` redondeado hacia abajo a un múltiplo de [`CLOCK_COARSE_NS`].
pub const fn coarse(ns: u64) -> u64 {
    ns - ns % CLOCK_COARSE_NS
}

#[cfg(test)]
mod tests {
    use super::*;

    const G: u64 = CLOCK_COARSE_NS;

    #[test]
    fn floors_to_granule() {
        assert_eq!(coarse(0), 0);
        assert_eq!(coarse(G - 1), 0);
        assert_eq!(coarse(G), G);
        assert_eq!(coarse(3 * G + 17), 3 * G);
        assert_eq!(coarse(u64::MAX) % G, 0);
        assert!(u64::MAX - coarse(u64::MAX) < G);
    }

    #[test]
    fn whole_granules_are_seen() {
        // 20 ms después, aunque `a` esté casi al final de su grano.
        let a = 5 * G + G - 1;
        assert!(coarse(a + 20 * G) - coarse(a) >= 20 * G);
        assert_eq!(coarse(a + 1) - coarse(a), G);
    }

    #[test]
    fn monotone_on_a_walk() {
        let mut last = 0;
        let mut t = 0u64;
        for step in [1, 999, 999_000, 1, 5_000_000, 3] {
            t += step;
            let c = coarse(t);
            assert!(c >= last && c <= t);
            last = c;
        }
    }
}

/// Pruebas de Kani (ver `verification/kani.md`).
#[cfg(kani)]
mod proofs {
    use super::*;

    const G: u64 = CLOCK_COARSE_NS;

    /// Con cualquier instante: el valor grueso no pasa del verdadero, está a
    /// menos de un grano de él y es múltiplo del grano.
    #[kani::proof]
    fn coarse_any() {
        let t: u64 = kani::any();
        let c = coarse(t);
        assert!(c <= t);
        assert!(t - c < G);
        assert!(c % G == 0);
    }

    /// Monótono: si el reloj verdadero no retrocede, el grueso tampoco; y dos
    /// instantes del mismo grano dan lo mismo (no se ve nada adentro del
    /// grano).
    #[kani::proof]
    fn coarse_monotone() {
        let a: u64 = kani::any();
        let b: u64 = kani::any();
        kani::assume(a <= b);
        assert!(coarse(a) <= coarse(b));
        if b - coarse(a) < G {
            assert!(coarse(a) == coarse(b));
        }
    }

    /// Un intervalo de granos enteros se ve entero: si pasaron al menos `d`
    /// nanosegundos, con `d` múltiplo del grano, el reloj grueso avanzó al
    /// menos `d`. Por eso un plazo de `wait` de 20 ms medido con el reloj
    /// grueso (la cell `espera`) no parece vencido antes de tiempo.
    #[kani::proof]
    fn coarse_keeps_whole_granules() {
        let a: u64 = kani::any();
        let k: u64 = kani::any();
        let b: u64 = kani::any();
        kani::assume(k <= u64::MAX / G);
        let d = k * G;
        kani::assume(a.checked_add(d).is_some_and(|e| e <= b));
        assert!(coarse(b) >= coarse(a) + d);
    }
}
