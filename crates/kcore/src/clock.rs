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
//! El modelo de Lean (`verification/lean/Nsos/Clock.lean`) demuestra las
//! propiedades de `coarse` para cualquier natural. No hay prueba de Kani:
//! con el resto de una división de 64 bits por una constante que no es
//! potencia de 2, el razonador no termina (ver `verification/kani.md`,
//! "Límites"). Los tests de abajo comprueban las mismas propiedades sobre
//! `u64`, también cerca de `u64::MAX`.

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

    /// Generador lineal congruente: muchos valores de 64 bits repartidos, con
    /// los bits altos también.
    fn values() -> impl Iterator<Item = u64> {
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        core::iter::repeat_with(move || {
            x = x
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            x
        })
        .take(200_000)
        .chain([0, 1, G - 1, G, G + 1, u64::MAX - 1, u64::MAX])
    }

    /// Las propiedades del modelo de Lean (`coarse_le`, `lt_coarse_add`,
    /// `coarse_mod`, `coarse_mono`, `coarse_same_granule`,
    /// `coarse_whole_granules`) sobre `u64`.
    #[test]
    fn lean_properties_on_u64() {
        let mut prev = 0u64;
        for t in values() {
            let c = coarse(t);
            assert!(c <= t && t - c < G && c.is_multiple_of(G));
            // Otro instante más adelante: alguno en el mismo grano, otro a
            // `k` granos enteros.
            let small = t % 997;
            let k = (prev % 50) + 1;
            for b in [t.saturating_add(small), t.saturating_add(k * G)] {
                assert!(coarse(t) <= coarse(b));
                if b - c < G {
                    assert_eq!(coarse(t), coarse(b));
                }
                if b - t >= k * G {
                    assert!(coarse(b) - coarse(t) >= k * G);
                }
            }
            prev = t;
        }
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
