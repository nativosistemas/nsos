//! Formato de las estructuras del SMMUv3 (el IOMMU de ARM), sin tocar
//! hardware: entradas de la tabla de streams (STE), descriptores de
//! contexto (CD), comandos y los índices de las colas.
//!
//! El kernel (`kernel/src/arch/aarch64/smmu.rs`) escribe en memoria lo que
//! devuelven estas funciones. Las tablas de traducción (etapa 1) tienen el
//! mismo formato que las de la CPU y las arma `crate::paging_arm64`. Kani
//! demuestra que cada estructura tiene solo los campos pedidos y que los
//! índices de las colas nunca dicen «llena» y «vacía» a la vez.
//!
//! Referencia: ARM IHI 0070 (SMMUv3), capítulos 3, 4 y 5.

/// Bytes de una entrada de la tabla de streams (8 palabras).
pub const STE_WORDS: usize = 8;
/// Bytes de un descriptor de contexto (8 palabras).
pub const CD_WORDS: usize = 8;

const ADDR_51_6: u64 = 0x000f_ffff_ffff_ffc0;
const ADDR_51_4: u64 = 0x000f_ffff_ffff_fff0;

/// Entrada de la tabla de streams que **traduce** con la etapa 1, con el
/// descriptor de contexto en `cd` (un solo contexto, sin `SubstreamID`).
/// Las otras palabras van en cero. Una entrada en cero (no válida) hace que
/// el SMMU aborte todo lo que llegue de ese stream.
pub fn ste_translate(cd: u64) -> [u64; STE_WORDS] {
    let mut s = [0u64; STE_WORDS];
    // V, Config = 0b101 (etapa 1 sí, etapa 2 no), S1Fmt = 0, S1CDMax = 0.
    s[0] = 1 | 0b101 << 1 | (cd & ADDR_51_6);
    // S1CIR = S1COR = 0b01 (write-back), S1CSH = 0b11 (interno compartible).
    s[1] = 0b01 << 2 | 0b01 << 4 | 0b11 << 6;
    s
}

/// Descriptor de contexto: tablas de etapa 1 en `ttb0` (4 niveles, 48 bits,
/// gránulo de 4 KiB, como las de la CPU), atributos de memoria `mair`,
/// tamaño de dirección física `ips` (de `IDR5.OAS`) y `asid`. Abortar y
/// registrar los fallos de traducción; la mitad alta (`TTB1`) apagada.
pub fn cd(ttb0: u64, mair: u64, ips: u8, asid: u16) -> [u64; CD_WORDS] {
    let mut c = [0u64; CD_WORDS];
    // T0SZ = 16: 48 bits; TG0 = 0 (bits 6..=7): 4 KiB.
    c[0] = 16
        | 0b01 << 8 // IR0: write-back
        | 0b01 << 10 // OR0
        | 0b11 << 12 // SH0: interno compartible
        | 1 << 30 // EPD1: sin TTB1
        | 1 << 31 // V
        | ((ips & 0b111) as u64) << 32
        | 1 << 41 // AA64
        | 1 << 45 // R: registrar fallos
        | 1 << 46 // A: abortar en fallo
        | 1 << 47 // ASET: ASID propio, no compartido con la CPU
        | (asid as u64) << 48;
    c[1] = ttb0 & ADDR_51_4;
    c[3] = mair;
    c
}

/// Comando de 16 bytes.
pub type Cmd = [u64; 2];

/// Invalidar la entrada de la tabla de streams de `sid` (y lo que dependa
/// de ella).
pub fn cmd_cfgi_ste(sid: u32) -> Cmd {
    [0x03 | (sid as u64) << 32, 0]
}

/// Invalidar los descriptores de contexto de `sid`.
pub fn cmd_cfgi_cd_all(sid: u32) -> Cmd {
    [0x06 | (sid as u64) << 32, 0]
}

/// Invalidar toda la configuración guardada (todas las STE y CD).
pub const CMD_CFGI_ALL: Cmd = [0x04, 31];
/// Invalidar las traducciones de un ASID.
pub fn cmd_tlbi_asid(asid: u16) -> Cmd {
    [0x11 | (asid as u64) << 48, 0]
}
/// Invalidar todas las traducciones no seguras.
pub const CMD_TLBI_NSNH_ALL: Cmd = [0x30, 0];
/// Esperar a que terminen los comandos anteriores (sin interrupción: quien
/// manda espera a que el consumidor alcance al productor).
pub const CMD_SYNC: Cmd = [0x46, 0];

/// Valor de `*_BASE` de una cola: dirección y `log2` de la cantidad de
/// entradas, con lectura (o escritura) asignable en caché.
pub fn queue_base(addr: u64, log2: u8) -> u64 {
    1 << 62 | (addr & 0x000f_ffff_ffff_ffe0) | (log2 & 0x1f) as u64
}

/// Índices de una cola circular de `2^log2` entradas: los `log2` bits bajos
/// son la posición y el siguiente es el de vuelta (así se distingue llena
/// de vacía).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Queue {
    /// `log2` de la cantidad de entradas.
    pub log2: u8,
}

impl Queue {
    fn mask(&self) -> u32 {
        (1u32 << self.log2.min(19)) - 1
    }
    fn wrap(&self) -> u32 {
        1u32 << self.log2.min(19)
    }
    /// Posición (índice de la entrada) de un valor de productor o
    /// consumidor.
    pub fn slot(&self, v: u32) -> u32 {
        v & self.mask()
    }
    /// ¿Está vacía?
    pub fn empty(&self, prod: u32, cons: u32) -> bool {
        prod & (self.mask() | self.wrap()) == cons & (self.mask() | self.wrap())
    }
    /// ¿Está llena?
    pub fn full(&self, prod: u32, cons: u32) -> bool {
        self.slot(prod) == self.slot(cons) && (prod ^ cons) & self.wrap() != 0
    }
    /// El valor siguiente (avanza una entrada, cambiando el bit de vuelta al
    /// pasar por el final).
    pub fn next(&self, v: u32) -> u32 {
        (v.wrapping_add(1)) & (self.mask() | self.wrap())
    }
}

/// Un evento de la cola de eventos (32 bytes): su tipo, el stream y la
/// dirección de entrada.
pub fn event(e: &[u64; 4]) -> (u8, u32, u64) {
    (e[0] as u8, (e[0] >> 32) as u32, e[2])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodings() {
        let s = ste_translate(0x4012_3440);
        assert_eq!(s[0], 0x4012_3440 | 0b1011);
        let c = cd(0x4000_0000, 0xff, 5, 7);
        assert_eq!(c[0] & 0x3f, 16);
        assert_eq!(c[0] >> 48, 7);
        assert_eq!(c[1], 0x4000_0000);
        assert_eq!(cmd_cfgi_ste(0x20), [0x20_0000_0003, 0]);
        let q = Queue { log2: 2 };
        let mut p = 0;
        for _ in 0..4 {
            assert!(!q.full(p, 0));
            p = q.next(p);
        }
        assert!(q.full(p, 0) && !q.empty(p, 0));
        assert_eq!(q.next(0b111), 0);
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Una STE de traducción: válida, configuración de etapa 1 y nada más
    /// que la dirección del CD (alineada) y los atributos de su lectura.
    #[kani::proof]
    fn ste_any() {
        let cd: u64 = kani::any();
        let s = ste_translate(cd);
        assert!(s[0] & 1 == 1 && (s[0] >> 1) & 0b111 == 0b101);
        assert!(s[0] & !(0b1111 | ADDR_51_6) == 0);
        assert!(s[0] & ADDR_51_6 == cd & ADDR_51_6);
        assert!(s[1] == 0b1101_0100);
        assert!(s[2..].iter().all(|&w| w == 0));
    }

    /// Un CD: válido, 48 bits, gránulo de 4 KiB, aborta y registra los
    /// fallos, sin `TTB1`, con el ASID y la raíz pedidos; nada en los bits
    /// que no se pidieron.
    #[kani::proof]
    fn cd_any() {
        let (ttb, mair, ips, asid): (u64, u64, u8, u16) =
            (kani::any(), kani::any(), kani::any(), kani::any());
        let c = cd(ttb, mair, ips, asid);
        assert!(c[0] & 0x3f == 16 && (c[0] >> 6) & 3 == 0);
        assert!((c[0] >> 31) & 1 == 1 && (c[0] >> 30) & 1 == 1);
        assert!((c[0] >> 41) & 1 == 1 && (c[0] >> 45) & 3 == 3);
        assert!((c[0] >> 48) as u16 == asid);
        assert!(c[1] == ttb & ADDR_51_4 && c[3] == mair);
        assert!(c[2] == 0 && c[4..].iter().all(|&w| w == 0));
        // Sin TTB1, sin stall, sin actualizar bits de acceso ni sucio.
        assert!((c[0] >> 16) & 0x3f == 0 && (c[0] >> 42) & 0b111 == 0);
    }

    /// Las colas, en cualquier estado posible (el productor a lo sumo una
    /// vuelta delante del consumidor): nunca llenas y vacías a la vez;
    /// avanzar deja el valor dentro del rango, y después de avanzar el
    /// productor de una cola no llena, la cola no está vacía.
    #[kani::proof]
    fn queue_any() {
        let log2: u8 = kani::any();
        kani::assume(log2 >= 1 && log2 <= 19);
        let q = Queue { log2 };
        let (p, c): (u32, u32) = (kani::any(), kani::any());
        let range = (1u32 << (log2 + 1)) - 1;
        kani::assume(p <= range && c <= range);
        // Un estado posible: el productor está a lo sumo una vuelta delante.
        kani::assume(p.wrapping_sub(c) & range <= 1 << log2);
        assert!(!(q.full(p, c) && q.empty(p, c)));
        let n = q.next(p);
        assert!(n <= range && q.slot(n) < 1 << log2);
        if !q.full(p, c) {
            assert!(!q.empty(n, c));
        }
    }
}
