//! La configuración de red que el kernel le da a la cell `red`, en un
//! objeto `Memory` de solo lectura (ver `docs/red.md`).
//!
//! Sin nada, `red` pide la dirección por DHCP y usa el servidor de nombres
//! que le den. En la línea de comandos del kernel se puede fijar:
//!
//! * `ip=a.b.c.d/n` o `ip=a.b.c.d/n,g.g.g.g`: dirección, prefijo y puerta
//!   de enlace fijos (sin DHCP).
//! * `dns=a.b.c.d`: el servidor de nombres, en vez del de DHCP.
//!
//! El formato en memoria son [`SIZE`] bytes: banderas ([`FIXED`],
//! [`GATEWAY`], [`DNS`]), dirección, prefijo, puerta de enlace y servidor de
//! nombres. Los campos que no se usan van en cero: así cada configuración
//! tiene una sola codificación ([`NetConfig::decode`] rechaza las demás).

/// Bytes de la configuración codificada.
pub const SIZE: usize = 14;
/// Bandera: dirección fija (sin DHCP).
pub const FIXED: u8 = 1 << 0;
/// Bandera: hay puerta de enlace fija.
pub const GATEWAY: u8 = 1 << 1;
/// Bandera: servidor de nombres fijo.
pub const DNS: u8 = 1 << 2;

/// Dirección fija.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fixed {
    /// Dirección IPv4.
    pub addr: [u8; 4],
    /// Largo del prefijo (0 a 32).
    pub prefix: u8,
    /// Puerta de enlace, si hay.
    pub gateway: Option<[u8; 4]>,
}

/// La configuración.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetConfig {
    /// Dirección fija; `None`: por DHCP.
    pub fixed: Option<Fixed>,
    /// Servidor de nombres fijo; `None`: el de DHCP.
    pub dns: Option<[u8; 4]>,
}

/// Qué hizo [`NetConfig::parse_arg`] con un argumento.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arg {
    /// Era de la red y se usó.
    Used,
    /// No es de la red.
    Other,
    /// Era de la red pero está mal escrito: no se usó.
    Invalid,
}

impl NetConfig {
    /// Toma un argumento de la línea de comandos del kernel.
    pub fn parse_arg(&mut self, arg: &str) -> Arg {
        let arg = arg.as_bytes();
        if let Some(v) = arg.strip_prefix(b"ip=") {
            match parse_fixed(v) {
                Some(f) => {
                    self.fixed = Some(f);
                    Arg::Used
                }
                None => Arg::Invalid,
            }
        } else if let Some(v) = arg.strip_prefix(b"dns=") {
            match parse_ipv4(v) {
                Some(a) => {
                    self.dns = Some(a);
                    Arg::Used
                }
                None => Arg::Invalid,
            }
        } else {
            Arg::Other
        }
    }

    /// Los [`SIZE`] bytes que lee `red`.
    pub fn encode(&self) -> [u8; SIZE] {
        let mut b = [0u8; SIZE];
        if let Some(f) = self.fixed {
            b[0] |= FIXED;
            b[1..5].copy_from_slice(&f.addr);
            b[5] = f.prefix;
            if let Some(g) = f.gateway {
                b[0] |= GATEWAY;
                b[6..10].copy_from_slice(&g);
            }
        }
        if let Some(d) = self.dns {
            b[0] |= DNS;
            b[10..14].copy_from_slice(&d);
        }
        b
    }

    /// Lee la configuración. `None` si no es una codificación válida:
    /// banderas desconocidas, prefijo de más de 32, una puerta de enlace sin
    /// dirección fija, o algún campo sin usar que no está en cero.
    pub fn decode(b: &[u8]) -> Option<NetConfig> {
        let b: &[u8; SIZE] = b.get(..SIZE)?.try_into().ok()?;
        let flags = b[0];
        if flags & !(FIXED | GATEWAY | DNS) != 0 {
            return None;
        }
        let quad = |i: usize| [b[i], b[i + 1], b[i + 2], b[i + 3]];
        let zero = |r: core::ops::Range<usize>| b[r].iter().all(|&x| x == 0);
        let fixed = if flags & FIXED != 0 {
            if b[5] > 32 {
                return None;
            }
            let gateway = if flags & GATEWAY != 0 {
                Some(quad(6))
            } else if zero(6..10) {
                None
            } else {
                return None;
            };
            Some(Fixed {
                addr: quad(1),
                prefix: b[5],
                gateway,
            })
        } else if flags & GATEWAY == 0 && zero(1..10) {
            None
        } else {
            return None;
        };
        let dns = if flags & DNS != 0 {
            Some(quad(10))
        } else if zero(10..14) {
            None
        } else {
            return None;
        };
        Some(NetConfig { fixed, dns })
    }
}

/// `a.b.c.d/n` o `a.b.c.d/n,g.g.g.g`.
fn parse_fixed(v: &[u8]) -> Option<Fixed> {
    let (cidr, gateway) = match v.iter().position(|&c| c == b',') {
        Some(i) => (&v[..i], Some(parse_ipv4(&v[i + 1..])?)),
        None => (v, None),
    };
    let slash = cidr.iter().position(|&c| c == b'/')?;
    let addr = parse_ipv4(&cidr[..slash])?;
    let prefix = parse_dec(&cidr[slash + 1..], 2).filter(|&p| p <= 32)? as u8;
    Some(Fixed {
        addr,
        prefix,
        gateway,
    })
}

/// Un número decimal de 1 a `max_digits` dígitos, sin signo, espacios ni
/// ceros a la izquierda (`010` podría leerse en octal: se rechaza).
fn parse_dec(s: &[u8], max_digits: usize) -> Option<u16> {
    if s.is_empty() || s.len() > max_digits || (s.len() > 1 && s[0] == b'0') {
        return None;
    }
    let mut n: u16 = 0;
    for &c in s {
        if !c.is_ascii_digit() {
            return None;
        }
        n = n * 10 + (c - b'0') as u16;
    }
    Some(n)
}

/// Una dirección IPv4 en decimal con puntos (`10.0.2.15`): cuatro números
/// de 1 a 3 dígitos, de 0 a 255, y nada más.
pub fn parse_ipv4(s: &[u8]) -> Option<[u8; 4]> {
    let mut out = [0u8; 4];
    let mut parts = s.split(|&c| c == b'.');
    for o in out.iter_mut() {
        *o = u8::try_from(parse_dec(parts.next()?, 3)?).ok()?;
    }
    parts.next().is_none().then_some(out)
}

/// Escribe `addr` en decimal con puntos; devuelve cuántos bytes usó (como
/// mucho 15).
pub fn format_ipv4(addr: [u8; 4], out: &mut [u8; 15]) -> usize {
    let mut n = 0;
    for (i, &x) in addr.iter().enumerate() {
        if i > 0 {
            out[n] = b'.';
            n += 1;
        }
        if x >= 100 {
            out[n] = b'0' + x / 100;
            n += 1;
        }
        if x >= 10 {
            out[n] = b'0' + x / 10 % 10;
            n += 1;
        }
        out[n] = b'0' + x % 10;
        n += 1;
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(args: &[&str]) -> (NetConfig, [Arg; 4]) {
        let mut c = NetConfig::default();
        let mut r = [Arg::Other; 4];
        for (i, a) in args.iter().enumerate() {
            r[i] = c.parse_arg(a);
        }
        (c, r)
    }

    #[test]
    fn args() {
        let (c, r) = cfg(&["ip=10.0.2.15/24,10.0.2.2", "dns=10.0.2.3", "test-consola"]);
        assert_eq!(r[..3], [Arg::Used, Arg::Used, Arg::Other]);
        assert_eq!(
            c.fixed,
            Some(Fixed {
                addr: [10, 0, 2, 15],
                prefix: 24,
                gateway: Some([10, 0, 2, 2])
            })
        );
        assert_eq!(c.dns, Some([10, 0, 2, 3]));
        let (c, _) = cfg(&["ip=192.168.1.9/16"]);
        assert_eq!(c.fixed.unwrap().gateway, None);
        for bad in [
            "ip=10.0.2.15",
            "ip=10.0.2.15/33",
            "ip=10.0.2/24",
            "ip=10.0.2.256/24",
            "ip=10.0.2.15/24,",
            "ip=1.2.3.4/024",
            "dns=1.2.3",
            "dns=1.2.3.4.5",
            "dns=",
            "dns=1..2.3",
            "dns=01.2.3.4",
        ] {
            let (c, r) = cfg(&[bad]);
            assert_eq!(r[0], Arg::Invalid, "{bad}");
            assert_eq!(c, NetConfig::default(), "{bad}");
        }
    }

    #[test]
    fn roundtrip() {
        let (c, _) = cfg(&["ip=10.0.2.15/24,10.0.2.2", "dns=10.0.2.3"]);
        assert_eq!(NetConfig::decode(&c.encode()), Some(c));
        assert_eq!(NetConfig::decode(&[0; SIZE]), Some(NetConfig::default()));
        // Una puerta de enlace sin dirección fija no es una codificación.
        let mut b = [0u8; SIZE];
        b[0] = GATEWAY;
        assert_eq!(NetConfig::decode(&b), None);
        assert_eq!(NetConfig::decode(&[0; SIZE - 1]), None);
    }

    #[test]
    fn ipv4_text() {
        let mut out = [0u8; 15];
        let n = format_ipv4([255, 10, 0, 7], &mut out);
        assert_eq!(&out[..n], b"255.10.0.7");
        assert_eq!(parse_ipv4(&out[..n]), Some([255, 10, 0, 7]));
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Toda configuración se codifica y se vuelve a leer igual.
    #[kani::proof]
    fn encode_decode_any() {
        let fixed: Option<(([u8; 4], u8), Option<[u8; 4]>)> = kani::any();
        let c = NetConfig {
            fixed: fixed.map(|((addr, prefix), gateway)| Fixed {
                addr,
                prefix: prefix % 33,
                gateway,
            }),
            dns: kani::any(),
        };
        assert!(NetConfig::decode(&c.encode()) == Some(c));
    }

    /// Lo que `decode` acepta tiene una sola codificación: volver a
    /// codificarlo da exactamente los mismos bytes. Y el prefijo nunca pasa
    /// de 32.
    #[kani::proof]
    fn decode_any() {
        let b: [u8; SIZE] = kani::any();
        if let Some(c) = NetConfig::decode(&b) {
            assert!(c.encode() == b);
            if let Some(f) = c.fixed {
                assert!(f.prefix <= 32);
            }
        }
    }

    /// Escribir una dirección y volver a leerla da la misma dirección.
    #[kani::proof]
    #[kani::unwind(17)]
    fn ipv4_text_any() {
        let a: [u8; 4] = kani::any();
        let mut out = [0u8; 15];
        let n = format_ipv4(a, &mut out);
        assert!(n >= 7 && n <= 15);
        assert!(parse_ipv4(&out[..n]) == Some(a));
    }

    /// Con cualquier texto de hasta 8 bytes, `parse_ipv4` no entra en
    /// pánico, y si acepta, escribir el resultado da el mismo texto (no
    /// acepta ceros a la izquierda, espacios ni signos: una sola forma).
    #[kani::proof]
    #[kani::unwind(10)]
    fn parse_ipv4_any() {
        let s: [u8; 8] = kani::any();
        let len: usize = kani::any_where(|&l| l <= 8);
        if let Some(a) = parse_ipv4(&s[..len]) {
            let mut out = [0u8; 15];
            let n = format_ipv4(a, &mut out);
            assert!(n == len);
            for i in 0..n {
                assert!(out[i] == s[i]);
            }
        }
    }
}
