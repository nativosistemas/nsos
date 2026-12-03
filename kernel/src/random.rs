//! Números al azar para las cells (syscall `random`).
//!
//! Un HMAC_DRBG con SHA-256 (`nsos_kcore::drbg`, probado contra los
//! vectores del NIST) instanciado con entropía de hardware que junta cada
//! arquitectura (`arch::entropy`): `rdseed`/`rdrand` en x86_64; en ARM64
//! `RNDR` si la CPU lo tiene, la semilla del firmware (`/chosen/rng-seed`) y
//! el generador de la Raspberry Pi 4 (RNG200). El contador de la CPU se
//! mezcla siempre, pero no suma: no se sabe cuánto aporta.
//!
//! Sin [`SEED_BITS`](nsos_kcore::drbg::SEED_BITS) bits de esas fuentes, la
//! syscall devuelve `Unsupported` y no un número débil. Si al arrancar no
//! alcanzó, se vuelve a intentar en cada pedido (el RNG200 tarda en
//! llenar su cola). Con `sin-azar` en la línea de comandos el kernel no usa
//! ninguna fuente (para probar esa negativa).

use crate::sync::SpinLock;
use core::sync::atomic::AtomicU64;
use nsos_abi::Error;
use nsos_kcore::drbg::{Drbg, DrbgError, Entropy};

struct State {
    drbg: Drbg,
    /// `sin-azar`: no usar fuentes.
    off: bool,
}

static STATE: SpinLock<State> = SpinLock::new(State {
    drbg: Drbg::new(),
    off: false,
});

/// Junta entropía; instancia el generador o lo resiembra. `false` si no
/// alcanzó.
fn gather(s: &mut State, report: bool) -> bool {
    if s.off {
        return false;
    }
    let mut e = Entropy::new();
    let mut names: [&str; 4] = [""; 4];
    let mut n = 0;
    crate::arch::entropy(&mut e, &mut |name| {
        if let Some(slot) = names.get_mut(n) {
            *slot = name;
            n += 1;
        }
    });
    e.add(&crate::arch::time::counter().to_le_bytes(), 0);
    if report {
        crate::kprintln!(
            "azar: {} bits de entropía ({}{}{}{}{}{}{}){}",
            e.bits(),
            names[0],
            if n > 1 { ", " } else { "" },
            names[1],
            if n > 2 { ", " } else { "" },
            names[2],
            if n > 3 { ", " } else { "" },
            names[3],
            if e.ready() {
                ""
            } else {
                "; no alcanza: la syscall random devuelve Unsupported"
            }
        );
    }
    if !e.ready() {
        return false;
    }
    if s.drbg.seeded() {
        s.drbg.reseed(e.bytes(), &[]);
    } else {
        let nonce = crate::arch::time::counter().to_le_bytes();
        s.drbg.instantiate(e.bytes(), &nonce, b"nsos random");
    }
    true
}

/// Junta la entropía del arranque. `off`: no usar fuentes (`sin-azar`).
pub fn init(off: bool) {
    let mut s = STATE.lock();
    s.off = off;
    if off {
        crate::kprintln!("azar: sin fuentes (sin-azar): la syscall random devuelve Unsupported");
        return;
    }
    gather(&mut s, true);
}

/// ¿Hay números? (Para ktest.)
pub fn ready() -> bool {
    STATE.lock().drbg.seeded()
}

/// ¿Se arrancó con `sin-azar`? (Para ktest.)
pub fn off() -> bool {
    STATE.lock().off
}

/// Pedidos de cells atendidos por la syscall (para ktest: con `sin-azar`,
/// ninguno).
pub static SERVED: AtomicU64 = AtomicU64::new(0);

/// Llena `out` (hasta `MAX_RANDOM` bytes).
pub fn fill(out: &mut [u8]) -> Result<(), Error> {
    let mut s = STATE.lock();
    // Datos adicionales en cada pedido: el contador (no suma entropía, pero
    // separa pedidos aunque el estado se copiara).
    let add = crate::arch::time::counter().to_le_bytes();
    match s.drbg.generate(out, &add) {
        Ok(()) => Ok(()),
        Err(DrbgError::TooLong) => Err(Error::InvalidArgs),
        Err(DrbgError::NotSeeded | DrbgError::NeedReseed) => {
            if !gather(&mut s, false) {
                return Err(Error::Unsupported);
            }
            s.drbg.generate(out, &add).map_err(|_| Error::Unsupported)
        }
    }
}
