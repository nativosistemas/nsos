//! Tramas Ethernet enteras en pedazos que entran en un mensaje de IPC.
//!
//! El flujo `eth` (la cell `red` ↔ `virtnet`) lleva tramas de hasta
//! [`FRAME_MAX`] bytes, pero un mensaje tiene lugar para [`PIECE`] (más
//! tres bytes de marcas). Quien manda la parte con [`pieces`]: cada pedazo
//! lleva su número (0, 1, ...; el último además [`LAST`]) y la etiqueta de
//! su trama, que quien manda cambia en cada trama. Quien recibe la arma con
//! [`Reassembly`].
//!
//! Quien manda del lado del driver no espera (es un flujo): si la cola está
//! llena, un pedazo se pierde. Entonces la trama queda incompleta (falta un
//! número) y [`Reassembly`] la descarta entera, como una trama perdida en la
//! red (TCP la vuelve a pedir). La etiqueta evita mezclar el principio de
//! una trama con el final de la siguiente cuando se pierde lo del medio. Así
//! nunca entrega una trama con pedazos de más, de menos o de dos tramas
//! mezcladas: Kani lo demuestra contra un canal que pierde pedazos
//! cualesquiera (`lossy_any`, `roundtrip_any`). Lo único que no cubre es
//! perder 65 536 tramas seguidas justo entre dos pedazos (la etiqueta da la
//! vuelta); TCP descarta igual lo que no cierra con su suma de verificación.

/// Bytes de trama por pedazo (lo que queda en un mensaje después de las
/// marcas).
pub const PIECE: usize = 221;
/// Tamaño máximo de una trama Ethernet (sin el FCS).
pub const FRAME_MAX: usize = 1514;
/// Marca del último pedazo de una trama (los otros bits son su número).
pub const LAST: u8 = 0x80;
/// Bits del número de pedazo.
const INDEX: u8 = 0x7f;

/// Los pedazos de `frame`, con sus marcas (de a `P` bytes). La etiqueta va
/// aparte: es la misma para todos los pedazos de la trama.
pub fn pieces_of<const P: usize>(frame: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    let n = frame.len().div_ceil(P).max(1);
    (0..n).map(move |i| {
        let start = i * P;
        let end = (start + P).min(frame.len());
        let mut flags = i as u8 & INDEX;
        if i + 1 == n {
            flags |= LAST;
        }
        (flags, &frame[start.min(frame.len())..end])
    })
}

/// Los pedazos de `frame`, de a [`PIECE`] bytes.
pub fn pieces(frame: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    pieces_of::<PIECE>(frame)
}

/// Arma tramas a partir de sus pedazos.
pub struct Reassembly<const N: usize = FRAME_MAX> {
    buf: [u8; N],
    len: usize,
    /// Hay una trama empezada (llegó su primer pedazo y nada se perdió).
    open: bool,
    /// Número del próximo pedazo.
    next: u8,
    /// Etiqueta de la trama empezada.
    tag: u16,
}

impl<const N: usize> Default for Reassembly<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> Reassembly<N> {
    /// Sin nada empezado.
    pub const fn new() -> Self {
        Reassembly {
            buf: [0; N],
            len: 0,
            open: false,
            next: 0,
            tag: 0,
        }
    }

    /// Un pedazo de la trama con etiqueta `tag`. Si completa una trama, la
    /// devuelve. Un pedazo que no es el que seguía (porque se perdió alguno,
    /// o es de otra trama) descarta la trama empezada, y uno que la haría
    /// más grande que `N` también.
    pub fn push(&mut self, flags: u8, tag: u16, data: &[u8]) -> Option<&[u8]> {
        let i = flags & INDEX;
        if i == 0 {
            self.len = 0;
            self.next = 0;
            self.tag = tag;
            self.open = true;
        }
        if !self.open || i != self.next || tag != self.tag || data.len() > N - self.len {
            self.open = false;
            return None;
        }
        self.buf[self.len..self.len + data.len()].copy_from_slice(data);
        self.len += data.len();
        self.next += 1;
        if flags & LAST != 0 {
            self.open = false;
            return Some(&self.buf[..self.len]);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    #[test]
    fn split_and_join() {
        let f: Vec<u8> = (0..1000u32).map(|i| i as u8).collect();
        let ps: Vec<_> = pieces(&f).collect();
        assert_eq!(ps.len(), 5);
        assert_eq!(pieces(&[0u8; FRAME_MAX]).count(), 7);
        assert_eq!(ps[0].0, 0);
        assert_eq!(ps[4].0, 4 | LAST);
        let mut r = Reassembly::<FRAME_MAX>::new();
        let mut out = None;
        for (fl, d) in &ps {
            out = r.push(*fl, 7, d).map(|x| x.to_vec());
        }
        assert_eq!(out.unwrap(), f);
        // Se pierde el segundo pedazo: la trama no sale; la siguiente sí.
        for (i, (fl, d)) in ps.iter().enumerate() {
            if i != 1 {
                assert!(r.push(*fl, 7, d).is_none());
            }
        }
        assert_eq!(
            pieces(b"corta").collect::<Vec<_>>(),
            [(LAST, &b"corta"[..])]
        );
        assert_eq!(r.push(LAST, 8, b"corta"), Some(&b"corta"[..]));
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    const P: usize = 2;
    const N: usize = 6;

    /// Un canal que pierde pedazos cualesquiera (sin reordenar: es una cola):
    /// el emisor manda dos tramas cualesquiera de hasta `N` bytes partidas en
    /// pedazos de `P`, y cada pedazo llega o se pierde. Toda trama que sale
    /// es exactamente una de las dos que se mandaron; si no se perdió
    /// ningún pedazo de una trama, sale.
    #[kani::proof]
    #[kani::unwind(8)]
    fn lossy_any() {
        let f: [[u8; N]; 2] = kani::any();
        let n: [usize; 2] = kani::any();
        kani::assume(n[0] <= N && n[1] <= N);
        let tag0: u16 = kani::any();
        let mut r = Reassembly::<N>::new();
        for k in 0..2 {
            let frame = &f[k][..n[k]];
            let tag = tag0.wrapping_add(k as u16);
            let mut all = true;
            let mut out: Option<(usize, bool, bool)> = None;
            for (fl, d) in pieces_of::<P>(frame) {
                if kani::any() {
                    all = false; // este pedazo se pierde
                    continue;
                }
                if let Some(g) = r.push(fl, tag, d) {
                    let other = &f[1 - k][..n[1 - k]];
                    out = Some((g.len(), g == frame, g == other));
                }
            }
            if let Some((_, same, _)) = out {
                // Lo que salió es esta trama entera (no una mezcla).
                assert!(same);
            }
            if all {
                assert!(out == Some((n[k], true, frame == &f[1 - k][..n[1 - k]])));
            }
        }
    }

    /// Partir una trama cualquiera de hasta `N` bytes y armarla devuelve la
    /// misma trama, con la cantidad de pedazos justa.
    #[kani::proof]
    #[kani::unwind(8)]
    fn roundtrip_any() {
        let f: [u8; N] = kani::any();
        let n: usize = kani::any();
        kani::assume(n <= N);
        let mut r = Reassembly::<N>::new();
        let mut out = None;
        let mut count = 0;
        for (fl, d) in pieces_of::<P>(&f[..n]) {
            assert!(d.len() <= P);
            count += 1;
            if let Some(g) = r.push(fl, 0, d) {
                out = Some((g.len(), g == &f[..n]));
            }
        }
        assert!(count == n.div_ceil(P).max(1));
        assert!(out == Some((n, true)));
    }
}
