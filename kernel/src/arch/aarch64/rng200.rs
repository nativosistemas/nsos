//! Generador de números al azar por hardware de la Raspberry Pi 4 (RNG200,
//! `brcm,bcm2711-rng200`). Los registros y la secuencia son los del driver
//! `iproc-rng200` de Linux. **Sin probar en el hardware todavía**: si no
//! responde a tiempo, no aporta nada (y el kernel no lo cuenta).
//!
//! La región sale del device tree, validada contra la RAM
//! (`platform::mmio_allowed`) y mapeada como dispositivo.

use crate::mm;

const CTRL: usize = 0x00;
const RNG_SOFT_RESET: usize = 0x04;
const RBG_SOFT_RESET: usize = 0x08;
const INT_STATUS: usize = 0x18;
const FIFO_DATA: usize = 0x20;
const FIFO_COUNT: usize = 0x24;
/// Lo que ocupan los registros.
const LEN: u64 = 0x28;

const CTRL_RBGEN_MASK: u32 = 0x1fff;
const CTRL_RBGEN_ENABLE: u32 = 1;
/// Fallas que piden reiniciar el generador (NIST, bloqueo maestro).
const INT_FAIL: u32 = 0x8000_0000 | 0x20;

struct Regs(usize);

impl Regs {
    fn read(&self, off: usize) -> u32 {
        // SAFETY: `self.0` es la región del RNG200 mapeada como dispositivo
        // (`mm::map_mmio`) y `off < LEN`, alineado a 4.
        unsafe { ((self.0 + off) as *const u32).read_volatile() }
    }

    fn write(&self, off: usize, v: u32) {
        // SAFETY: ídem.
        unsafe { ((self.0 + off) as *mut u32).write_volatile(v) }
    }

    /// Reinicio completo, como `iproc_rng200_restart`.
    fn restart(&self) {
        let c = self.read(CTRL) & !CTRL_RBGEN_MASK;
        self.write(CTRL, c);
        self.write(INT_STATUS, 0xffff_ffff);
        for r in [RBG_SOFT_RESET, RNG_SOFT_RESET] {
            self.write(r, self.read(r) | 1);
            self.write(r, self.read(r) & !1);
        }
        self.write(CTRL, c | CTRL_RBGEN_ENABLE);
    }
}

/// Hasta `out.len()` palabras de 32 bits del generador, esperando como
/// mucho `timeout_ns`. Devuelve cuántas entregó.
pub fn read(out: &mut [u32], timeout_ns: u64) -> usize {
    let Some(r) = super::platform::get().rng else {
        return 0;
    };
    if r.len < LEN {
        return 0;
    }
    let regs = Regs(mm::map_mmio(r.base, LEN) as usize);
    let c = regs.read(CTRL);
    if c & CTRL_RBGEN_MASK != CTRL_RBGEN_ENABLE {
        regs.write(CTRL, (c & !CTRL_RBGEN_MASK) | CTRL_RBGEN_ENABLE);
    }
    let t0 = super::cpu::counter();
    let deadline = timeout_ns * super::cpu::counter_hz() / 1_000_000_000;
    let mut n = 0;
    while n < out.len() && super::cpu::counter() - t0 < deadline {
        if regs.read(INT_STATUS) & INT_FAIL != 0 {
            regs.restart();
            n = 0; // lo leído antes de la falla no cuenta
            continue;
        }
        let avail = (regs.read(FIFO_COUNT) & 0xff) as usize;
        for _ in 0..avail.min(out.len() - n) {
            out[n] = regs.read(FIFO_DATA);
            n += 1;
        }
    }
    n
}
