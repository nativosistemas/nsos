//! Huella de la clave del servidor, como la muestra OpenSSH
//! (`ssh-keygen -l`): `SHA256:` y el SHA-256 de la clave pública en formato
//! de cable, en base64 sin el relleno `=` (43 caracteres).

use nsos_link::sha256::sha256;

/// Largo de la huella: `SHA256:` y 43 caracteres de base64.
pub const LEN: usize = 7 + 43;

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Base64 estándar (RFC 4648) sin relleno. Escribe en `out` y devuelve
/// cuántos bytes escribió: `ceil(4 * len / 3)`. `None` si no entra.
pub fn base64(data: &[u8], out: &mut [u8]) -> Option<usize> {
    let n = (data.len() * 4).div_ceil(3);
    if out.len() < n {
        return None;
    }
    let mut o = 0;
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let v = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        for i in 0..chunk.len() + 1 {
            out[o] = ALPHABET[(v >> (18 - 6 * i) & 0x3f) as usize];
            o += 1;
        }
    }
    Some(o)
}

/// La huella de una clave pública en formato de cable.
pub fn of_wire(key: &[u8]) -> [u8; LEN] {
    format(&sha256(key))
}

/// La huella a partir del SHA-256 de la clave (lo que guarda
/// `known_hosts`).
pub fn format(hash: &[u8; 32]) -> [u8; LEN] {
    let mut out = [0u8; LEN];
    out[..7].copy_from_slice(b"SHA256:");
    // 32 bytes dan exactamente 43 caracteres.
    let _ = base64(hash, &mut out[7..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b64(s: &[u8]) -> std::string::String {
        let mut out = [0u8; 64];
        let n = base64(s, &mut out).unwrap();
        std::string::String::from_utf8(out[..n].to_vec()).unwrap()
    }

    /// RFC 4648, sección 10 (sin el relleno).
    #[test]
    fn rfc4648() {
        for (i, o) in [
            ("", ""),
            ("f", "Zg"),
            ("fo", "Zm8"),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg"),
            ("fooba", "Zm9vYmE"),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(b64(i.as_bytes()), o);
        }
        assert_eq!(base64(b"foo", &mut [0u8; 3]), None);
    }

    /// Una clave ed25519 y su huella (calculada aparte, con `hashlib` y
    /// `base64` de Python, como lo hace `ssh-keygen -l`).
    #[test]
    fn openssh_fingerprint() {
        // ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl
        let wire = [
            0, 0, 0, 11, b's', b's', b'h', b'-', b'e', b'd', b'2', b'5', b'5', b'1', b'9', 0, 0, 0,
            32, 0xe3, 0x2a, 0xaa, 0x79, 0x15, 0xce, 0xb9, 0xb4, 0x49, 0xd1, 0xba, 0x50, 0xea, 0x2a,
            0x28, 0xbb, 0x1a, 0x6e, 0x01, 0xf9, 0x0b, 0xda, 0x24, 0x5a, 0x2d, 0x1d, 0x87, 0x69,
            0x7d, 0x18, 0xa2, 0x65,
        ];
        assert_eq!(
            core::str::from_utf8(&of_wire(&wire)).unwrap(),
            "SHA256:+DiY3wvvV6TuJJhbpZisF/zLDA0zPMSvHdkr4UvCOqU"
        );
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// El inverso del alfabeto, escrito aparte (y que el carácter esté en
    /// el alfabeto).
    fn decode(c: u8) -> u32 {
        (match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => panic!("fuera del alfabeto"),
        }) as u32
    }

    /// Con cualquier entrada de hasta 3 bytes: escribe exactamente
    /// `ceil(4n/3)` caracteres, todos del alfabeto, y decodificarlos da los
    /// mismos bytes (no se pierde ni se inventa ningún bit).
    #[kani::proof]
    #[kani::unwind(5)]
    fn base64_any() {
        let data: [u8; 3] = kani::any();
        let n: usize = kani::any();
        kani::assume(n <= 3);
        let mut out = [0u8; 4];
        let w = base64(&data[..n], &mut out).unwrap();
        assert!(w == (4 * n).div_ceil(3));
        let mut v = 0u32;
        for (i, &c) in out[..w].iter().enumerate() {
            v |= decode(c) << (18 - 6 * i);
        }
        for i in 0..n {
            assert!((v >> (16 - 8 * i)) as u8 == data[i]);
        }
    }
}
