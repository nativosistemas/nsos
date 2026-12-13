//! Qué nombres se le preguntan al servidor de nombres.
//!
//! Un nombre de máquina como los de RFC 1123: etiquetas separadas por
//! puntos, de 1 a 63 letras ASCII, dígitos o guiones, sin guion al principio
//! ni al final; 253 bytes como mucho, más un punto final optativo. La
//! última etiqueta no puede ser solo dígitos: así `10.0.2.256` no es un
//! nombre (es una dirección mal escrita), y lo que parece una dirección
//! nunca sale a la red como pregunta.

/// Largo máximo de un nombre, sin el punto final.
pub const MAX: usize = 253;
/// Largo máximo de una etiqueta.
pub const LABEL_MAX: usize = 63;

/// Si `name` es un nombre válido, el nombre sin el punto final.
pub fn valid(name: &[u8]) -> Option<&str> {
    let name = name.strip_suffix(b".").unwrap_or(name);
    if name.is_empty() || name.len() > MAX {
        return None;
    }
    let mut last_numeric = false;
    for label in name.split(|&c| c == b'.') {
        if label.is_empty()
            || label.len() > LABEL_MAX
            || label[0] == b'-'
            || label[label.len() - 1] == b'-'
            || !label
                .iter()
                .all(|&c| c.is_ascii_alphanumeric() || c == b'-')
        {
            return None;
        }
        last_numeric = label.iter().all(u8::is_ascii_digit);
    }
    if last_numeric {
        return None;
    }
    // Solo ASCII: siempre es UTF-8.
    core::str::from_utf8(name).ok()
}

#[cfg(test)]
mod tests {
    use super::valid;

    #[test]
    fn names() {
        for ok in [
            "servidor.prueba",
            "a",
            "x-1.example.com.",
            "nsos",
            "1a.2b",
            "10.0.2.x",
        ] {
            assert!(valid(ok.as_bytes()).is_some(), "{ok}");
        }
        assert_eq!(valid(b"nsos.ar."), Some("nsos.ar"));
        let long_label = [b'a'; 64];
        let max = [
            [b'a'; 63].as_slice(),
            b".",
            &[b'b'; 63],
            b".",
            &[b'c'; 63],
            b".",
            &[b'd'; 61],
        ]
        .concat();
        assert_eq!(max.len(), 253);
        assert!(valid(&max).is_some());
        let too_long = [max.as_slice(), b"d"].concat();
        for bad in [
            &b""[..],
            b".",
            b"..",
            b"a..b",
            b".a",
            b"-a",
            b"a-",
            b"a.-b",
            b"a b",
            b"a_b",
            b"10.0.2.256",
            b"1.2.3.4",
            b"a.123",
            "ñandú".as_bytes(),
            &long_label,
            &too_long,
        ] {
            assert!(valid(bad).is_none(), "{:?}", core::str::from_utf8(bad));
        }
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Con cualquier entrada de hasta 6 bytes: si `valid` la acepta, el
    /// nombre devuelto es la entrada sin el punto final, no está vacío,
    /// solo tiene letras, dígitos, guiones y puntos, ningún punto está al
    /// principio, al final ni al lado de otro, ningún guion toca un punto
    /// ni un borde, y la última etiqueta tiene algo que no es un dígito.
    /// Es lo que `smoltcp` necesita para armar la pregunta (etiquetas no
    /// vacías) y lo que separa un nombre de una dirección.
    #[kani::proof]
    #[kani::unwind(8)]
    fn valid_any() {
        let s: [u8; 6] = kani::any();
        let len: usize = kani::any_where(|&l| l <= 6);
        let input = &s[..len];
        let Some(name) = valid(input) else { return };
        let b = name.as_bytes();
        let n = b.len();
        assert!(n > 0);
        assert!(n == len || (n + 1 == len && input[n] == b'.'));
        let mut i = 0;
        let mut last_label_has_letter = false;
        while i < n {
            let c = b[i];
            assert!(c == input[i]);
            assert!(c.is_ascii_alphanumeric() || c == b'-' || c == b'.');
            let first = i == 0 || b[i - 1] == b'.';
            let last = i + 1 == n || b[i + 1] == b'.';
            if c == b'.' {
                assert!(i != 0 && i + 1 != n && b[i + 1] != b'.');
                last_label_has_letter = false;
            } else {
                if c == b'-' {
                    assert!(!first && !last);
                }
                if !c.is_ascii_digit() {
                    last_label_has_letter = true;
                }
            }
            i += 1;
        }
        assert!(last_label_has_letter);
    }
}
