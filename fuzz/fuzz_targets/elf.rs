//! ELF de una cell: `elf::parse` nunca entra en pánico, y lo que acepta
//! cumple las reglas que el cargador da por ciertas (ver `crates/kcore/src/elf.rs`).
#![no_main]

use libfuzzer_sys::fuzz_target;
use nsos_kcore::elf::{parse, IMAGE_MAX, MAX_SEGMENTS, USER_MIN};

const PAGE: u64 = 4096;

fuzz_target!(|data: &[u8]| {
    let Ok(img) = parse(data) else { return };
    assert!(img.segments.len() <= MAX_SEGMENTS);
    for (i, s) in img.segments.iter().enumerate() {
        assert!(s.vaddr % PAGE == 0 && s.memsz % PAGE == 0 && s.memsz > 0);
        assert!(s.vaddr >= USER_MIN);
        assert!(s
            .vaddr
            .checked_add(s.memsz)
            .is_some_and(|end| end <= IMAGE_MAX));
        assert!(s.filesz <= s.memsz);
        assert!(s
            .offset
            .checked_add(s.filesz)
            .is_some_and(|end| end <= data.len() as u64));
        assert!(!(s.write && s.exec), "W^X");
        for t in &img.segments[..i] {
            assert!(
                s.vaddr + s.memsz <= t.vaddr || t.vaddr + t.memsz <= s.vaddr,
                "segmentos solapados"
            );
        }
    }
    assert!(img
        .segments
        .iter()
        .any(|s| s.exec && s.vaddr <= img.entry && img.entry < s.vaddr + s.memsz));
});
