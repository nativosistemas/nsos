//! Controlador de interrupciones GICv2 (QEMU `virt` con `gic-version=2`;
//! la Raspberry Pi 4 y la 5 también usan un GIC-400, que es GICv2).
//!
//! Avisos entre núcleos (`crate::smp`): la SGI [`WAKE_SGI`], que cada núcleo
//! habilita en su interfaz y que [`send_wake`] manda por `GICD_SGIR` a la
//! interfaz de CPU del destino (su bit, que cada núcleo lee de
//! `GICD_ITARGETSR0` al prepararse).

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use nsos_kcore::platform::Region;

const GICD_CTLR: u64 = 0x000;
const GICD_TYPER: u64 = 0x004;
const GICD_ISENABLER: u64 = 0x100;
const GICD_ICENABLER: u64 = 0x180;
const GICD_IPRIORITYR: u64 = 0x400;
const GICD_ITARGETSR: u64 = 0x800;
const GICD_ICFGR: u64 = 0xC00;
const GICD_SGIR: u64 = 0xF00;
const GICC_CTLR: u64 = 0x000;
const GICC_PMR: u64 = 0x004;
const GICC_IAR: u64 = 0x00C;
const GICC_EOIR: u64 = 0x010;

/// INTID que devuelve `ack` cuando no hay nada pendiente.
pub const SPURIOUS: u32 = 1023;

/// SGI del aviso entre núcleos (hay hilos listos: pasar por el scheduler).
pub const WAKE_SGI: u32 = 0;

static GICD: AtomicU64 = AtomicU64::new(0);
static GICC: AtomicU64 = AtomicU64::new(0);

/// Bit de la interfaz de CPU de cada núcleo, por índice (`smp::cpu`), para
/// `GICD_SGIR`.
static TARGETS: [AtomicU32; crate::smp::MAX_CPUS] =
    [const { AtomicU32::new(0) }; crate::smp::MAX_CPUS];

fn write(base: &AtomicU64, off: u64, v: u32) {
    // SAFETY: `base` es un bloque del GIC mapeado como dispositivo por
    // `init`; `off` es un registro de 32 bits dentro del bloque.
    unsafe { ((base.load(Ordering::Relaxed) + off) as *mut u32).write_volatile(v) }
}

fn read(base: &AtomicU64, off: u64) -> u32 {
    // SAFETY: ídem `write`.
    unsafe { ((base.load(Ordering::Relaxed) + off) as *const u32).read_volatile() }
}

/// Mapea el GIC (distribuidor e interfaz de CPU, del device tree) y lo
/// habilita. Las interrupciones siguen enmascaradas en la CPU hasta que el
/// kernel las habilite.
pub fn init(gicd: Region, gicc: Region) {
    // Los registros que se usan están en los primeros 4 KiB de cada bloque
    // (el device tree de la Pi declara 4 KiB para el distribuidor).
    GICD.store(
        crate::mm::map_mmio(gicd.base, gicd.len.max(0x1000)),
        Ordering::Relaxed,
    );
    GICC.store(
        crate::mm::map_mmio(gicc.base, gicc.len.max(0x1000)),
        Ordering::Relaxed,
    );
    write(&GICD, GICD_CTLR, 1);
    init_cpu();
}

/// Habilita la interfaz de CPU del núcleo actual (cada núcleo tiene la
/// suya, en la misma dirección) y su SGI de aviso, y anota su bit para
/// [`send_wake`]: `GICD_ITARGETSR0` es de cada núcleo y da el suyo.
pub fn init_cpu() {
    write(&GICC, GICC_PMR, 0xFF);
    write(&GICC, GICC_CTLR, 1);
    TARGETS[super::cpu_index()].store(read(&GICD, GICD_ITARGETSR) & 0xFF, Ordering::Relaxed);
    enable(WAKE_SGI);
}

/// Manda el aviso entre núcleos ([`WAKE_SGI`]) al núcleo `index`.
pub fn send_wake(index: usize) {
    let target = TARGETS[index].load(Ordering::Relaxed);
    // Filtro 0: a los núcleos de la lista; la SGI va en los bits 0..4.
    write(&GICD, GICD_SGIR, (target << 16) | WAKE_SGI);
}

/// Habilita la interrupción `id` (SGI/PPI/SPI) con prioridad media. Las
/// SGI y PPI (0 a 31) son de cada núcleo: las habilita cada uno.
pub fn enable(id: u32) {
    let prio = GICD_IPRIORITYR + (id as u64 & !3);
    let shift = (id % 4) * 8;
    let v = read(&GICD, prio) & !(0xFF << shift);
    write(&GICD, prio, v | (0x80 << shift));
    write(&GICD, GICD_ISENABLER + 4 * (id as u64 / 32), 1 << (id % 32));
}

/// ¿Es una SPI que este GIC implementa? (Las SGI y PPI, 0 a 31, son del
/// kernel: timer y avisos entre núcleos.)
pub fn valid_spi(id: u32) -> bool {
    let lines = 32 * ((read(&GICD, GICD_TYPER) & 0x1F) + 1);
    (32..lines.min(1020)).contains(&id)
}

/// Prepara una SPI de un dispositivo PCI: por nivel, hacia la interfaz de
/// CPU del núcleo `cpu` (índice de `crate::smp`, su bit anotado por
/// [`init_cpu`]), y la habilita. La SPI está deshabilitada (sin dueño):
/// primero se fija el destino y recién después se habilita.
pub fn route_spi(id: u32, cpu: usize) {
    let cfg = GICD_ICFGR + 4 * (id as u64 / 16);
    let shift = (id % 16) * 2;
    write(&GICD, cfg, read(&GICD, cfg) & !(0b11 << shift)); // por nivel
    let tgt = GICD_ITARGETSR + (id as u64 & !3);
    let tshift = (id % 4) * 8;
    // Un núcleo sin bit anotado (no debería: solo se eligen núcleos en
    // marcha) recibiría nada; entonces, al 0.
    let bit = match TARGETS[cpu].load(Ordering::Relaxed) {
        0 => TARGETS[0].load(Ordering::Relaxed).max(1),
        b => b,
    };
    write(
        &GICD,
        tgt,
        (read(&GICD, tgt) & !(0xFF << tshift)) | (bit << tshift),
    );
    enable(id);
}

/// Como [`route_spi`], pero por flanco (las de MSI). Solo la usa la prueba
/// del IOMMU.
#[allow(dead_code)]
pub fn route_spi_edge(id: u32) {
    route_spi(id, 0);
    let cfg = GICD_ICFGR + 4 * (id as u64 / 16);
    let shift = (id % 16) * 2;
    write(&GICD, cfg, read(&GICD, cfg) | 0b10 << shift);
}

/// Deshabilita (enmascara) la interrupción `id`.
pub fn disable(id: u32) {
    write(&GICD, GICD_ICENABLER + 4 * (id as u64 / 32), 1 << (id % 32));
}

/// Reconoce la interrupción pendiente de mayor prioridad. Devuelve el valor
/// entero de `GICC_IAR`: el INTID (bits 0..9, ver [`intid`]) y, en una SGI,
/// el núcleo que la mandó (bits 10..12), que [`eoi`] tiene que devolver.
pub fn ack() -> u32 {
    read(&GICC, GICC_IAR) & 0x1FFF
}

/// El INTID de un valor de [`ack`].
pub fn intid(iar: u32) -> u32 {
    iar & 0x3FF
}

/// Fin de interrupción, con el valor que dio [`ack`].
pub fn eoi(iar: u32) {
    write(&GICC, GICC_EOIR, iar);
}
