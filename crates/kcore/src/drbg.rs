//! Números al azar para las cells: HMAC_DRBG con SHA-256 (NIST SP 800-90A,
//! sección 10.1.2) y la cuenta de cuánta entropía juntó el kernel.
//!
//! El kernel junta entropía de fuentes de hardware ([`Entropy`]: el
//! generador de la CPU, la semilla del firmware, el de la placa) y con ella
//! instancia un [`Drbg`]. La syscall `random` sale de ahí. La regla que
//! importa: **sin 256 bits de fuentes confiables no hay números**
//! ([`Drbg::generate`] devuelve [`DrbgError::NotSeeded`]). Un número débil
//! sería peor que un error: una clave de SSH predecible no se nota.
//!
//! Las salidas se comparan con los 480 vectores del NIST para SHA-256 sin
//! resistencia a la predicción (`tests/data/hmac_drbg_sha256.txt`). Kani
//! demuestra la regla de arriba, la cuenta de resiembras y la de entropía.

#[cfg(not(kani))]
use nsos_link::sha256::hmac;

/// Para Kani, un HMAC de juguete: SHA-256 simbólico no termina, y lo que
/// Kani demuestra acá (las reglas del generador) no depende del HMAC. El
/// HMAC de verdad se prueba con los vectores del NIST.
#[cfg(kani)]
fn hmac(key: &[u8; 32], parts: &[&[u8]]) -> [u8; 32] {
    let mut k = *key;
    for p in parts {
        k[0] ^= p.len() as u8;
        if let Some(b) = p.first() {
            k[1] = k[1].wrapping_add(*b);
        }
    }
    k
}

/// Bits de entropía de fuentes confiables que hacen falta para instanciar
/// (la seguridad de HMAC_DRBG con SHA-256).
pub const SEED_BITS: u32 = 256;
/// Bytes como máximo por pedido (SP 800-90A: 2^19 bits).
pub const MAX_REQUEST: usize = 1 << 16;
/// Pedidos entre resiembras obligatorias (SP 800-90A permite 2^48; acá
/// mucho menos, y el kernel resiembra antes si tiene entropía nueva).
pub const RESEED_INTERVAL: u64 = 1 << 20;

/// Por qué no se generó nada.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrbgError {
    /// Todavía no se instanció con entropía suficiente.
    NotSeeded,
    /// Pasaron [`RESEED_INTERVAL`] pedidos sin resiembra.
    NeedReseed,
    /// El pedido pasa de [`MAX_REQUEST`].
    TooLong,
}

/// El generador.
#[derive(Clone)]
pub struct Drbg {
    k: [u8; 32],
    v: [u8; 32],
    count: u64,
    seeded: bool,
}

impl Default for Drbg {
    fn default() -> Self {
        Self::new()
    }
}

impl Drbg {
    /// Sin instanciar: no genera nada.
    pub const fn new() -> Drbg {
        Drbg {
            k: [0; 32],
            v: [1; 32],
            count: 0,
            seeded: false,
        }
    }

    /// ¿Ya se instanció?
    pub fn seeded(&self) -> bool {
        self.seeded
    }

    /// `HMAC_DRBG_Update` con los datos `parts` concatenados.
    fn update(&mut self, parts: &[&[u8]]) {
        let empty = parts.iter().all(|p| p.is_empty());
        for round in [0u8, 1] {
            if round == 1 && empty {
                break;
            }
            let mut msg: [&[u8]; 6] = [&self.v, &[round], &[], &[], &[], &[]];
            for (slot, p) in msg[2..].iter_mut().zip(parts) {
                *slot = p;
            }
            let k = hmac(&self.k, &msg[..2 + parts.len().min(4)]);
            self.k = k;
            self.v = hmac(&self.k, &[&self.v]);
        }
    }

    /// Instancia con `entropy` (que trae al menos [`SEED_BITS`] bits de
    /// fuentes confiables: lo decide quien llama, con [`Entropy`]), un
    /// `nonce` y una personalización.
    pub fn instantiate(&mut self, entropy: &[u8], nonce: &[u8], pers: &[u8]) {
        self.k = [0; 32];
        self.v = [1; 32];
        self.update(&[entropy, nonce, pers]);
        self.count = 1;
        self.seeded = true;
    }

    /// Agrega entropía nueva (y datos adicionales).
    pub fn reseed(&mut self, entropy: &[u8], add: &[u8]) {
        if !self.seeded {
            return;
        }
        self.update(&[entropy, add]);
        self.count = 1;
    }

    /// Llena `out`. Sin instanciar, no toca `out`.
    pub fn generate(&mut self, out: &mut [u8], add: &[u8]) -> Result<(), DrbgError> {
        if !self.seeded {
            return Err(DrbgError::NotSeeded);
        }
        if out.len() > MAX_REQUEST {
            return Err(DrbgError::TooLong);
        }
        if self.count > RESEED_INTERVAL {
            return Err(DrbgError::NeedReseed);
        }
        if !add.is_empty() {
            self.update(&[add]);
        }
        for chunk in out.chunks_mut(32) {
            self.v = hmac(&self.k, &[&self.v]);
            chunk.copy_from_slice(&self.v[..chunk.len()]);
        }
        self.update(&[add]);
        self.count += 1;
        Ok(())
    }
}

/// Entropía juntada para instanciar: los bytes y cuántos bits de fuentes
/// confiables trae. Las fuentes que no se sabe cuánto aportan (el reloj) se
/// mezclan pero no suman.
pub struct Entropy {
    buf: [u8; 256],
    len: usize,
    bits: u32,
}

impl Default for Entropy {
    fn default() -> Self {
        Self::new()
    }
}

impl Entropy {
    /// Vacía.
    pub const fn new() -> Entropy {
        Entropy {
            buf: [0; 256],
            len: 0,
            bits: 0,
        }
    }

    /// Agrega `data` de una fuente y le acredita `bits` (como mucho 8 por
    /// byte que entra). Lo que no entra se descarta y no suma.
    pub fn add(&mut self, data: &[u8], bits: u32) {
        let n = data.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&data[..n]);
        self.len += n;
        self.bits = self.bits.saturating_add(bits.min(8 * n as u32));
    }

    /// Bits acreditados.
    pub fn bits(&self) -> u32 {
        self.bits
    }

    /// ¿Alcanza para instanciar?
    pub fn ready(&self) -> bool {
        self.bits >= SEED_BITS
    }

    /// Los bytes juntados.
    pub fn bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    fn hex(s: &str) -> Vec<u8> {
        if s == "-" {
            return Vec::new();
        }
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// Los 480 vectores del NIST para SHA-256 sin resistencia a la
    /// predicción.
    #[test]
    fn nist_vectors() {
        let data = include_str!("../tests/data/hmac_drbg_sha256.txt");
        let mut n = 0;
        for line in data.lines().filter(|l| !l.starts_with('#')) {
            let f: Vec<Vec<u8>> = line.split(' ').map(hex).collect();
            let (ent, nonce, pers, a, b, want) = (&f[0], &f[1], &f[2], &f[3], &f[4], &f[5]);
            let mut d = Drbg::new();
            d.instantiate(ent, nonce, pers);
            let mut out = std::vec![0u8; want.len()];
            d.generate(&mut out, a).unwrap();
            d.generate(&mut out, b).unwrap();
            assert_eq!(&out, want, "vector {n}");
            n += 1;
        }
        assert_eq!(n, 480);
    }

    #[test]
    fn rules() {
        let mut d = Drbg::new();
        let mut out = [7u8; 16];
        assert_eq!(d.generate(&mut out, &[]), Err(DrbgError::NotSeeded));
        assert_eq!(out, [7; 16]);
        d.instantiate(&[1; 32], &[2; 16], b"nsos");
        let mut big = std::vec![0u8; MAX_REQUEST + 1];
        assert_eq!(d.generate(&mut big, &[]), Err(DrbgError::TooLong));
        d.generate(&mut out, &[]).unwrap();
        let mut out2 = [0u8; 16];
        d.generate(&mut out2, &[]).unwrap();
        assert_ne!(out, out2);
        let mut e = Entropy::new();
        e.add(&[1; 16], 128);
        e.add(&[0; 8], 1000); // no puede acreditar más de 8 bits por byte
        assert_eq!(e.bits(), 192);
        assert!(!e.ready());
        e.add(&[2; 8], 64);
        assert!(e.ready());
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Sin instanciar, `generate` no entrega nada (ni toca la salida), haga
    /// lo que haga quien llama antes (resembrar no instancia).
    #[kani::proof]
    fn unseeded_gives_nothing() {
        let mut d = Drbg::new();
        if kani::any() {
            let e: [u8; 2] = kani::any();
            d.reseed(&e, &[]);
        }
        let mut out: [u8; 4] = kani::any();
        let before = out;
        assert!(d.generate(&mut out, &[]) == Err(DrbgError::NotSeeded));
        assert!(out == before && !d.seeded());
    }

    /// Instanciado: los pedidos salen mientras no pasen
    /// [`RESEED_INTERVAL`] pedidos; después, ninguno hasta resembrar. (Que
    /// un pedido más largo que [`MAX_REQUEST`] no sale lo prueba `rules`.)
    #[kani::proof]
    #[kani::unwind(8)]
    fn generate_limits() {
        let mut d = Drbg::new();
        d.instantiate(&[1], &[], &[]);
        d.count = kani::any();
        kani::assume(d.count >= 1);
        let before = d.count;
        let mut out = [0u8; 40];
        let r = d.generate(&mut out, &[]);
        if before > RESEED_INTERVAL {
            assert!(r == Err(DrbgError::NeedReseed) && d.count == before);
            d.reseed(&[2], &[]);
            assert!(d.generate(&mut out, &[]).is_ok());
        } else {
            assert!(r.is_ok() && d.count == before + 1);
        }
    }

    /// La cuenta de entropía: nunca acredita más de 8 bits por byte que
    /// guardó, y `ready` es exactamente tener [`SEED_BITS`].
    #[kani::proof]
    #[kani::unwind(5)]
    fn entropy_any() {
        let mut e = Entropy::new();
        let mut stored = 0usize;
        for _ in 0..3 {
            let n: usize = kani::any();
            kani::assume(n <= 120);
            let data = [0u8; 120];
            let bits: u32 = kani::any();
            let before = e.bytes().len();
            e.add(&data[..n], bits);
            stored += e.bytes().len() - before;
            assert!(e.bits() as usize <= 8 * stored);
            assert!(e.bytes().len() <= 256);
        }
        assert!(e.ready() == (e.bits() >= SEED_BITS));
    }
}
