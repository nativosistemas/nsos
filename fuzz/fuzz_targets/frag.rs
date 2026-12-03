//! Tramas en pedazos (`nsos_link::frag`, el flujo `eth`) con tamaños reales:
//! el emisor parte tramas cualesquiera y el canal pierde pedazos
//! cualesquiera. Cada trama que sale es exactamente una de las que se
//! mandaron, y las que no perdieron pedazos salen todas.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nsos_link::frag::{pieces, Reassembly, FRAME_MAX};

fuzz_target!(|data: &[u8]| {
    let mut r = Reassembly::<FRAME_MAX>::new();
    let mut rest = data;
    let mut tag = 0u16;
    // Cada trama: 2 bytes de largo, 1 byte con los pedazos que se pierden
    // (un bit por pedazo) y los bytes.
    while rest.len() >= 3 {
        let len = (u16::from_le_bytes([rest[0], rest[1]]) as usize).min(FRAME_MAX);
        let lose = rest[2];
        rest = &rest[3..];
        let n = len.min(rest.len());
        let frame = &rest[..n];
        rest = &rest[n..];
        tag = tag.wrapping_add(1);
        let mut lost = false;
        let mut out = None;
        for (i, (part, piece)) in pieces(frame).enumerate() {
            if lose >> (i % 8) & 1 == 1 {
                lost = true;
                continue;
            }
            if let Some(f) = r.push(part, tag, piece) {
                out = Some(f.to_vec());
            }
        }
        if let Some(f) = &out {
            assert_eq!(f.as_slice(), frame);
        }
        assert_eq!(out.is_some(), !lost);
    }
});
