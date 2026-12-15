//! Allocador de marcos físicos basado en bitmap.
//!
//! Un bit por marco de 4 KiB: `1` = ocupado, `0` = libre. Empieza con todo
//! ocupado y el kernel libera las regiones utilizables del mapa de memoria;
//! así, cualquier hueco que el mapa no mencione queda reservado por defecto.

/// Tamaño de un marco.
pub const FRAME_SIZE: u64 = 4096;

/// Errores del allocador.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameError {
    /// Marco fuera del rango gestionado.
    OutOfRange,
    /// Se liberó un marco que ya estaba libre.
    DoubleFree,
}

/// Marcos completamente contenidos en `[base, base+len)`: `[start, end)`.
fn inner_frames(base: u64, len: u64) -> (usize, usize) {
    let start = base.div_ceil(FRAME_SIZE) as usize;
    let end = (base.saturating_add(len) / FRAME_SIZE) as usize;
    (start, end)
}

/// Marcos que tocan `[base, base+len)`: `[start, end)`.
fn outer_frames(base: u64, len: u64) -> (usize, usize) {
    let start = (base / FRAME_SIZE) as usize;
    let end = base.saturating_add(len).div_ceil(FRAME_SIZE) as usize;
    (start, end)
}

/// Primer comienzo alineado a `align` después del marco ocupado `used`.
/// Todo comienzo entre `used + 1` y el resultado está desalineado.
fn next_start(used: usize, align: usize) -> usize {
    (used + 1).next_multiple_of(align)
}

/// Bits `[a, b)` de una palabra, con `a < b <= 64`.
fn bit_range(a: usize, b: usize) -> u64 {
    let below_b = if b >= 64 { u64::MAX } else { (1 << b) - 1 };
    below_b & (u64::MAX << a)
}

/// Resultado de un tramo de búsqueda de marcos contiguos
/// ([`FrameBitmap::alloc_contiguous_from`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Search {
    /// Reservados `n` marcos desde este.
    Found(usize),
    /// Sin presupuesto: seguir desde este marco (alineado).
    Continue(usize),
    /// No hay `n` marcos libres seguidos desde el comienzo pedido.
    NotFound,
}

/// Bitmap de marcos físicos sobre un almacenamiento prestado.
pub struct FrameBitmap<'a> {
    bits: &'a mut [u64],
    nframes: usize,
    free: usize,
    hint: usize,
}

impl<'a> FrameBitmap<'a> {
    /// Palabras de `u64` necesarias para `nframes` marcos.
    pub const fn words_for(nframes: usize) -> usize {
        nframes.div_ceil(64)
    }

    /// Crea el bitmap con todos los marcos ocupados. `bits` debe tener al
    /// menos `words_for(nframes)` palabras; si tiene menos, se recorta
    /// `nframes`.
    pub fn new(bits: &'a mut [u64], nframes: usize) -> Self {
        let nframes = nframes.min(bits.len() * 64);
        bits.fill(u64::MAX);
        Self {
            bits,
            nframes,
            free: 0,
            hint: 0,
        }
    }

    /// Marcos gestionados.
    pub fn total(&self) -> usize {
        self.nframes
    }

    /// Marcos libres.
    pub fn free_count(&self) -> usize {
        self.free
    }

    fn is_used(&self, f: usize) -> bool {
        self.bits[f / 64] & (1 << (f % 64)) != 0
    }

    fn set(&mut self, f: usize, used: bool) {
        let (w, b) = (f / 64, f % 64);
        if used {
            self.bits[w] |= 1 << b;
        } else {
            self.bits[w] &= !(1 << b);
        }
    }

    /// Marca como libres los marcos completamente contenidos en
    /// `[base, base+len)` (direcciones físicas en bytes).
    pub fn release_region(&mut self, base: u64, len: u64) {
        let (start, end) = inner_frames(base, len);
        self.mark(start, end, false);
    }

    /// Marca como ocupados los marcos que tocan `[base, base+len)`.
    pub fn reserve_region(&mut self, base: u64, len: u64) {
        let (start, end) = outer_frames(base, len);
        self.mark(start, end, true);
    }

    /// Deja los marcos de `[start, end)` que gestiona el bitmap ocupados
    /// (`used`) o libres, y lleva la cuenta de libres.
    fn mark(&mut self, start: usize, end: usize, used: bool) {
        for f in start..end.min(self.nframes) {
            if self.is_used(f) != used {
                self.set(f, used);
                if used {
                    self.free -= 1;
                } else {
                    self.free += 1;
                }
            }
        }
    }

    /// Reserva un marco y devuelve su número.
    pub fn alloc(&mut self) -> Option<usize> {
        if self.free == 0 {
            return None;
        }
        let words = Self::words_for(self.nframes);
        for i in 0..words {
            let w = (self.hint / 64 + i) % words;
            if self.bits[w] != u64::MAX {
                let b = (!self.bits[w]).trailing_zeros() as usize;
                let f = w * 64 + b;
                if f >= self.nframes {
                    continue;
                }
                self.set(f, true);
                self.free -= 1;
                self.hint = f + 1;
                return Some(f);
            }
        }
        None
    }

    /// Reserva `n` marcos contiguos alineados a `align` marcos (potencia de 2).
    pub fn alloc_contiguous(&mut self, n: usize, align: usize) -> Option<usize> {
        match self.alloc_contiguous_from(0, n, align, usize::MAX) {
            Search::Found(f) => Some(f),
            Search::Continue(_) | Search::NotFound => None,
        }
    }

    /// Un tramo de [`alloc_contiguous`](Self::alloc_contiguous): busca desde
    /// el marco `from` (redondeado hacia arriba a `align`) y prueba a lo
    /// sumo `budget` comienzos. Si encuentra los `n` marcos los reserva
    /// ([`Search::Found`]); si se le acaba el presupuesto, no cambia nada y
    /// dice desde dónde seguir ([`Search::Continue`], siempre más adelante
    /// que `from`). Así el kernel puede soltar el lock del allocador entre
    /// tramos: una búsqueda larga (mucha memoria fragmentada) no tiene las
    /// interrupciones apagadas todo el tiempo. Lo que se libera entre tramos
    /// antes de `from` no se ve en esta búsqueda.
    pub fn alloc_contiguous_from(
        &mut self,
        from: usize,
        n: usize,
        align: usize,
        budget: usize,
    ) -> Search {
        if n == 0 || !align.is_power_of_two() || n > self.free {
            return Search::NotFound;
        }
        let Some(mut f) = from.checked_next_multiple_of(align) else {
            return Search::NotFound;
        };
        let mut tries = 0;
        while f.checked_add(n).is_some_and(|end| end <= self.nframes) {
            if tries == budget {
                return Search::Continue(f);
            }
            tries += 1;
            match self.last_used(f, n) {
                Some(used) => f = next_start(used, align),
                None => {
                    self.mark(f, f + n, true);
                    return Search::Found(f);
                }
            }
        }
        Search::NotFound
    }

    /// El último marco ocupado de `[f, f+n)`, si hay alguno. Recorre de a
    /// palabras: marco a marco, con mucha memoria fragmentada, la búsqueda
    /// de `alloc_contiguous` llegó a tener las interrupciones apagadas
    /// (dentro del lock del allocador) 140 ms en QEMU sin KVM.
    fn last_used(&self, f: usize, n: usize) -> Option<usize> {
        let mut hi = f + n; // falta mirar `[f, hi)`
        while hi > f {
            let w = (hi - 1) / 64;
            let lo = (w * 64).max(f);
            let m = self.bits[w] & bit_range(lo - w * 64, hi - w * 64);
            if m != 0 {
                return Some(w * 64 + 63 - m.leading_zeros() as usize);
            }
            hi = lo;
        }
        None
    }

    /// Libera un marco.
    pub fn free_frame(&mut self, f: usize) -> Result<(), FrameError> {
        if f >= self.nframes {
            return Err(FrameError::OutOfRange);
        }
        if !self.is_used(f) {
            return Err(FrameError::DoubleFree);
        }
        self.set(f, false);
        self.free += 1;
        if f < self.hint {
            self.hint = f;
        }
        Ok(())
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Palabras del bitmap en las pruebas: hasta 128 marcos, así entran una
    /// palabra llena, una a medias y la vuelta del `hint` entre palabras.
    const W: usize = 2;

    /// Bits de la palabra `w` que corresponden a marcos `< n`.
    fn below(w: usize, n: usize) -> u64 {
        let lo = w * 64;
        if n >= lo + 64 {
            u64::MAX
        } else if n <= lo {
            0
        } else {
            (1u64 << (n - lo)) - 1
        }
    }

    /// Bits de la palabra `w` que corresponden a marcos en `[lo, hi)`.
    fn range(w: usize, lo: usize, hi: usize) -> u64 {
        below(w, hi) & !below(w, lo)
    }

    fn used_in(bits: &[u64], f: usize) -> bool {
        bits[f / 64] & (1 << (f % 64)) != 0
    }

    /// Marcos libres entre los primeros `nframes`, contados por palabra.
    fn free_in(bits: &[u64], nframes: usize) -> usize {
        (0..W)
            .map(|w| (!bits[w] & below(w, nframes)).count_ones() as usize)
            .sum()
    }

    /// Un bitmap cualquiera que cumpla el invariante: bits arbitrarios
    /// (también los que sobran después de `nframes`), `free` igual a la
    /// cantidad de marcos libres y `hint` cualquiera.
    fn any_state(bits: &mut [u64; W], max: usize) -> FrameBitmap<'_> {
        let nframes: usize = kani::any();
        kani::assume(nframes <= max);
        let free = free_in(bits, nframes);
        FrameBitmap {
            bits,
            nframes,
            free,
            hint: kani::any(),
        }
    }

    /// El invariante: `free` cuenta exactamente los marcos libres.
    fn invariant(b: &FrameBitmap<'_>) -> bool {
        b.nframes <= b.bits.len() * 64 && b.free == free_in(b.bits, b.nframes)
    }

    /// Ningún marco gestionado fuera de `[lo, hi)` cambió.
    fn same_outside(b: &FrameBitmap<'_>, before: &[u64; W], lo: usize, hi: usize) -> bool {
        (0..W).all(|w| (b.bits[w] ^ before[w]) & below(w, b.nframes) & !range(w, lo, hi) == 0)
    }

    /// Todos los marcos de `[lo, hi)` estaban libres antes y están ocupados
    /// ahora.
    fn taken(b: &FrameBitmap<'_>, before: &[u64; W], lo: usize, hi: usize) -> bool {
        (0..W).all(|w| {
            let r = range(w, lo, hi);
            before[w] & r == 0 && b.bits[w] & r == r
        })
    }

    /// `alloc` nunca entrega un marco ocupado: si devuelve `f`, `f` estaba
    /// libre, ahora está ocupado y ningún otro cambió. Si no devuelve nada,
    /// no había marcos libres. Así dos cells nunca reciben el mismo marco.
    #[kani::proof]
    #[kani::unwind(3)]
    fn alloc_any() {
        let before: [u64; W] = kani::any();
        let mut bits = before;
        let mut b = any_state(&mut bits, W * 64);
        let free0 = b.free;
        match b.alloc() {
            Some(f) => {
                assert!(f < b.nframes);
                assert!(taken(&b, &before, f, f + 1));
                assert!(same_outside(&b, &before, f, f + 1));
                assert!(b.free == free0 - 1);
            }
            None => {
                assert!(free0 == 0);
                assert!(same_outside(&b, &before, 0, 0));
            }
        }
        assert!(invariant(&b));
    }

    /// `free_frame` solo libera un marco ocupado y dentro del rango. Un
    /// marco libre o fuera de rango se rechaza sin cambiar nada.
    #[kani::proof]
    #[kani::unwind(3)]
    fn free_any() {
        let before: [u64; W] = kani::any();
        let mut bits = before;
        let mut b = any_state(&mut bits, W * 64);
        let free0 = b.free;
        let f: usize = kani::any();
        match b.free_frame(f) {
            Ok(()) => {
                assert!(f < b.nframes);
                assert!(used_in(&before, f));
                assert!(!b.is_used(f));
                assert!(same_outside(&b, &before, f, f + 1));
                assert!(b.free == free0 + 1);
            }
            Err(e) => {
                if f >= b.nframes {
                    assert!(e == FrameError::OutOfRange);
                } else {
                    assert!(e == FrameError::DoubleFree && !used_in(&before, f));
                }
                assert!(same_outside(&b, &before, 0, 0));
            }
        }
        assert!(invariant(&b));
    }

    /// `n == 0` o una alineación que no es potencia de 2 nunca entregan
    /// nada.
    #[kani::proof]
    #[kani::unwind(3)]
    fn alloc_contiguous_0() {
        let mut bits: [u64; W] = kani::any();
        let mut b = any_state(&mut bits, W * 64);
        let (n, align): (usize, usize) = (kani::any(), kani::any());
        kani::assume(n == 0 || !align.is_power_of_two());
        assert!(b.alloc_contiguous(n, align).is_none());
    }

    // `alloc_contiguous` entero con 128 marcos es demasiado para CBMC:
    // desenrolla el bucle interno en cada vuelta del externo y se queda sin
    // memoria (también con `n` y `align` concretos). Se prueba por piezas;
    // juntas dan la propiedad del bucle (ver `verification/kani.md`).

    /// `last_used`: si no hay marco ocupado, toda la ventana está libre; si
    /// lo hay, está en la ventana, está ocupado y después de él (dentro de
    /// la ventana) todo está libre. Saltar a `next_start` desde ahí no
    /// saltea ningún comienzo posible: todo comienzo hasta `used` contiene
    /// a `used`.
    /// Con cualquier ventana de hasta 128 marcos: recorre de a palabras.
    #[kani::proof]
    #[kani::unwind(5)]
    fn last_used_any() {
        let mut bits: [u64; W] = kani::any();
        let b = any_state(&mut bits, W * 64);
        let (f, n): (usize, usize) = (kani::any(), kani::any());
        kani::assume(f <= b.nframes && n <= b.nframes - f);
        match b.last_used(f, n) {
            None => assert!((0..W).all(|w| b.bits[w] & range(w, f, f + n) == 0)),
            Some(u) => {
                assert!(f <= u && u < f + n && b.is_used(u));
                assert!((0..W).all(|w| b.bits[w] & range(w, u + 1, f + n) == 0));
            }
        }
    }

    /// `next_start`: el resultado está alineado, es mayor que `used`, y
    /// entre `used` y el resultado no hay ningún comienzo alineado. Así el
    /// bucle solo prueba comienzos alineados y no se saltea ninguno.
    #[kani::proof]
    fn next_start_any() {
        let used: usize = kani::any();
        let k: u32 = kani::any();
        kani::assume(used < W * 64 && k < 8);
        let align = 1usize << k;
        let s = next_start(used, align);
        assert!(s % align == 0 && s > used && s - used <= align);
    }

    /// `mark` deja exactamente los marcos de `[start, end)` (dentro del
    /// rango) con el estado pedido, no toca ningún otro y mantiene la cuenta
    /// de libres. Con hasta 128 marcos, `start` cualquiera y cualquier `end`
    /// tal que la ventana recorrida tenga hasta 4 marcos (puede cruzar el
    /// borde entre palabras): con ventanas de 128, CBMC no termina en 25
    /// minutos. Sin pánicos ni desbordes.
    #[kani::proof]
    #[kani::unwind(6)]
    fn mark_any() {
        let before: [u64; W] = kani::any();
        let mut bits = before;
        let mut b = any_state(&mut bits, W * 64);
        let (start, end, used): (usize, usize, bool) = (kani::any(), kani::any(), kani::any());
        let hi = end.min(b.nframes);
        kani::assume(hi <= start.saturating_add(4));
        b.mark(start, end, used);
        assert!(same_outside(&b, &before, start, hi));
        let full = if used { u64::MAX } else { 0 };
        assert!((0..W).all(|w| b.bits[w] & range(w, start, hi) == full & range(w, start, hi)));
        assert!(invariant(&b));
    }

    /// Los marcos que toman las regiones del mapa de memoria, con cualquier
    /// dirección y largo de 64 bits: `inner_frames` da exactamente los
    /// marcos enteros dentro de la región y `outer_frames` los que la
    /// tocan. El final de la región satura en `u64::MAX`.
    #[kani::proof]
    fn frames_any() {
        let (base, len, g): (u64, u64, u64) = (kani::any(), kani::any(), kani::any());
        let (lo, hi) = (g as u128 * 4096, (g as u128 + 1) * 4096);
        let (rb, re) = (base as u128, base.saturating_add(len) as u128);
        let (s, e) = inner_frames(base, len);
        assert!((s as u64 <= g && g < e as u64) == (rb <= lo && hi <= re));
        let (s, e) = outer_frames(base, len);
        assert!((s as u64 <= g && g < e as u64) == (lo < re && rb < hi));
    }

    /// `alloc_contiguous` entero, con hasta 8 marcos y cualquier `n` y
    /// alineación: los marcos que entrega estaban libres, están alineados y
    /// dentro del rango, y no toca ningún otro.
    #[kani::proof]
    #[kani::unwind(10)]
    fn alloc_contiguous_small() {
        let before: [u64; W] = kani::any();
        let mut bits = before;
        let mut b = any_state(&mut bits, 8);
        let free0 = b.free;
        let (n, align): (usize, usize) = (kani::any(), kani::any());
        kani::assume(n <= 8 && align <= 8);
        match b.alloc_contiguous(n, align) {
            Some(f) => {
                assert!(f % align == 0 && f + n <= b.nframes);
                assert!(taken(&b, &before, f, f + n));
                assert!(same_outside(&b, &before, f, f + n));
                assert!(b.free == free0 - n);
            }
            None => assert!(same_outside(&b, &before, 0, 0)),
        }
        assert!(invariant(&b));
    }

    /// Un tramo de la búsqueda (`alloc_contiguous_from`), con hasta 8
    /// marcos, cualquier comienzo, `n`, alineación y presupuesto: si
    /// encuentra, los marcos estaban libres, están alineados, dentro del
    /// rango y después de `from`, y no toca ningún otro; si se le acaba el
    /// presupuesto, no cambia nada y sigue alineado y más adelante que
    /// `from` (la búsqueda por tramos avanza y termina); si no encuentra, no
    /// cambia nada.
    #[kani::proof]
    #[kani::unwind(10)]
    fn alloc_contiguous_from_small() {
        let before: [u64; W] = kani::any();
        let mut bits = before;
        let mut b = any_state(&mut bits, 8);
        let free0 = b.free;
        let (from, n, align, budget): (usize, usize, usize, usize) =
            (kani::any(), kani::any(), kani::any(), kani::any());
        kani::assume(from <= 8 && n <= 8 && align <= 8 && budget <= 9);
        match b.alloc_contiguous_from(from, n, align, budget) {
            Search::Found(f) => {
                assert!(f % align == 0 && f >= from && f + n <= b.nframes);
                assert!(taken(&b, &before, f, f + n));
                assert!(same_outside(&b, &before, f, f + n));
                assert!(b.free == free0 - n);
            }
            Search::Continue(g) => {
                assert!(budget == 0 || g > from);
                assert!(g >= from && g % align == 0);
                assert!(same_outside(&b, &before, 0, 0));
            }
            Search::NotFound => assert!(same_outside(&b, &before, 0, 0)),
        }
        assert!(invariant(&b));
    }

    /// `new` con cualquier tamaño: todo ocupado y sin marcos libres.
    #[kani::proof]
    #[kani::unwind(3)]
    fn new_any() {
        let mut bits: [u64; W] = kani::any();
        let b = FrameBitmap::new(&mut bits, kani::any());
        assert!(b.total() <= W * 64 && b.free_count() == 0);
        assert!(invariant(&b));
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec;
    use std::vec::Vec;

    fn make(nframes: usize) -> Vec<u64> {
        vec![0; FrameBitmap::words_for(nframes)]
    }

    /// `last_used` de a palabras da lo mismo que marco a marco, con
    /// ventanas de todo tamaño sobre bitmaps seudoaleatorios.
    #[test]
    fn last_used_matches_naive() {
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..200 {
            let nframes = 200;
            let mut bits = make(nframes);
            let mut b = FrameBitmap::new(&mut bits, nframes);
            b.release_region(0, nframes as u64 * FRAME_SIZE);
            for f in 0..nframes {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                if x.is_multiple_of(9) {
                    b.mark(f, f + 1, true);
                }
            }
            for f in 0..=nframes {
                for n in 0..=nframes - f {
                    let naive = (f..f + n).rev().find(|&g| b.is_used(g));
                    assert_eq!(b.last_used(f, n), naive, "f={f} n={n}");
                }
            }
        }
    }

    #[test]
    fn starts_full() {
        let mut s = make(100);
        let mut b = FrameBitmap::new(&mut s, 100);
        assert_eq!(b.free_count(), 0);
        assert_eq!(b.alloc(), None);
    }

    #[test]
    fn release_rounds_inwards() {
        let mut s = make(16);
        let mut b = FrameBitmap::new(&mut s, 16);
        // [100, 3*4096+100) solo contiene completos los marcos 1 y 2
        b.release_region(100, 3 * FRAME_SIZE);
        assert_eq!(b.free_count(), 2);
        let a = b.alloc().unwrap();
        let c = b.alloc().unwrap();
        assert_eq!((a, c), (1, 2));
        assert_eq!(b.alloc(), None);
    }

    #[test]
    fn reserve_rounds_outwards() {
        let mut s = make(16);
        let mut b = FrameBitmap::new(&mut s, 16);
        b.release_region(0, 16 * FRAME_SIZE);
        b.reserve_region(FRAME_SIZE + 1, 10); // toca solo el marco 1
        assert_eq!(b.free_count(), 15);
        b.reserve_region(FRAME_SIZE * 3 - 1, 2); // toca 2 y 3
        assert_eq!(b.free_count(), 13);
    }

    #[test]
    fn alloc_free_cycle_and_double_free() {
        let mut s = make(130);
        let mut b = FrameBitmap::new(&mut s, 130);
        b.release_region(0, 130 * FRAME_SIZE);
        let mut got = Vec::new();
        while let Some(f) = b.alloc() {
            got.push(f);
        }
        assert_eq!(got.len(), 130);
        got.sort();
        got.dedup();
        assert_eq!(got.len(), 130);
        assert!(got.iter().all(|&f| f < 130));
        b.free_frame(64).unwrap();
        assert_eq!(b.free_frame(64), Err(FrameError::DoubleFree));
        assert_eq!(b.free_frame(130), Err(FrameError::OutOfRange));
        assert_eq!(b.alloc(), Some(64));
    }

    #[test]
    fn contiguous_respects_alignment_and_holes() {
        let mut s = make(64);
        let mut b = FrameBitmap::new(&mut s, 64);
        b.release_region(0, 64 * FRAME_SIZE);
        b.reserve_region(5 * FRAME_SIZE, FRAME_SIZE); // hueco en 5
        let f = b.alloc_contiguous(8, 8).unwrap();
        assert_eq!(f, 8);
        let g = b.alloc_contiguous(4, 1).unwrap();
        assert_eq!(g, 0);
        assert_eq!(b.free_count(), 64 - 1 - 8 - 4);
        assert_eq!(b.alloc_contiguous(100, 1), None);
        assert_eq!(b.alloc_contiguous(2, 3), None); // alineación inválida
    }

    /// La búsqueda por tramos encuentra lo mismo que la entera, con
    /// cualquier presupuesto, sobre bitmaps seudoaleatorios.
    #[test]
    fn search_by_steps_matches_whole() {
        let mut x: u64 = 0x2545_f491_4f6c_dd1d;
        for _ in 0..300 {
            let nframes = 300;
            let mut bits = make(nframes);
            let mut b = FrameBitmap::new(&mut bits, nframes);
            b.release_region(0, nframes as u64 * FRAME_SIZE);
            for f in 0..nframes {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                if x.is_multiple_of(5) {
                    b.reserve_region(f as u64 * FRAME_SIZE, FRAME_SIZE);
                }
            }
            let n = 1 + (x % 12) as usize;
            let align = 1 << ((x >> 8) % 4);
            let budget = 1 + (x >> 16) as usize % 5;
            let mut copy = b.bits.to_vec();
            let mut whole = FrameBitmap {
                bits: &mut copy,
                nframes: b.nframes,
                free: b.free,
                hint: 0,
            };
            let want = whole.alloc_contiguous(n, align);
            let mut from = 0;
            let mut steps = 0;
            let got = loop {
                steps += 1;
                match b.alloc_contiguous_from(from, n, align, budget) {
                    Search::Found(f) => break Some(f),
                    Search::NotFound => break None,
                    Search::Continue(g) => {
                        assert!(g > from);
                        from = g;
                    }
                }
            };
            assert_eq!(got, want);
            assert_eq!(b.bits[..], whole.bits[..]);
            assert!(steps <= nframes + 1);
        }
    }

    #[test]
    fn storage_too_small_clamps() {
        let mut s = vec![0u64; 1];
        let b = FrameBitmap::new(&mut s, 1000);
        assert_eq!(b.total(), 64);
    }

    /// Modelo de referencia: secuencia pseudoaleatoria de operaciones
    /// comparada contra un `Vec<bool>`.
    #[test]
    fn matches_reference_model() {
        const N: usize = 300;
        let mut s = make(N);
        let mut b = FrameBitmap::new(&mut s, N);
        let mut model = vec![true; N];
        let mut seed = 12345u64;
        let mut rnd = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize
        };
        for _ in 0..5000 {
            match rnd() % 4 {
                0 => {
                    let base = (rnd() % N) as u64 * FRAME_SIZE;
                    let len = (rnd() % 8) as u64 * FRAME_SIZE;
                    b.release_region(base, len);
                    let lo = ((base / FRAME_SIZE) as usize).min(N);
                    let hi = (((base + len) / FRAME_SIZE) as usize).min(N);
                    model[lo..hi].fill(false);
                }
                1 => {
                    if let Some(f) = b.alloc() {
                        assert!(!model[f]);
                        model[f] = true;
                    } else {
                        assert!(model.iter().all(|&u| u));
                    }
                }
                2 => {
                    let f = rnd() % N;
                    let r = b.free_frame(f);
                    if model[f] {
                        assert_eq!(r, Ok(()));
                        model[f] = false;
                    } else {
                        assert_eq!(r, Err(FrameError::DoubleFree));
                    }
                }
                _ => {
                    let n = 1 + rnd() % 4;
                    if let Some(f) = b.alloc_contiguous(n, 1) {
                        assert!(model[f..f + n].iter().all(|&u| !u));
                        model[f..f + n].fill(true);
                    }
                }
            }
            assert_eq!(b.free_count(), model.iter().filter(|&&u| !u).count());
        }
    }
}
