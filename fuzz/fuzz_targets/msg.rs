//! Mensaje de IPC que el kernel lee de la memoria de una cell:
//! `Message::from_bytes` nunca entra en pánico, lo que acepta cumple
//! `validate`, y serializarlo da exactamente los mismos bytes (no se pierde
//! ni se inventa nada en el camino).
#![no_main]

use libfuzzer_sys::fuzz_target;
use nsos_abi::msg::{Message, MSG_SIZE};

fuzz_target!(|data: &[u8]| {
    let mut b = [0u8; MSG_SIZE];
    let n = data.len().min(MSG_SIZE);
    b[..n].copy_from_slice(&data[..n]);
    let Ok(m) = Message::from_bytes(&b) else {
        return;
    };
    assert!(m.validate().is_ok());
    assert_eq!(m.to_bytes(), b);
    assert!(m.payload().len() == m.header.data_len as usize);
    assert!(m.cap_slice().len() == m.header.cap_count as usize);
});
