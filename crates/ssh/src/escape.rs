//! El escape del cliente, como en OpenSSH: al principio de una línea
//! (después de Enter, o al empezar), `~.` corta la conexión; `~~` manda un
//! `~`; un `~` seguido de otra cosa manda las dos. Todo lo demás pasa tal
//! cual. Así se sale aunque el servidor no conteste.

/// Qué hacer con una tecla.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Mandar estos bytes (`len` de `buf`) al servidor.
    Send { buf: [u8; 2], len: u8 },
    /// Guardar la tecla: puede ser un escape.
    Hold,
    /// Cortar la conexión.
    Disconnect,
}

impl Action {
    fn one(b: u8) -> Action {
        Action::Send {
            buf: [b, 0],
            len: 1,
        }
    }

    /// Los bytes a mandar.
    pub fn bytes(&self) -> &[u8] {
        match self {
            Action::Send { buf, len } => &buf[..*len as usize],
            _ => &[],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    LineStart,
    Middle,
    Tilde,
}

/// El detector.
#[derive(Clone, Copy, Debug)]
pub struct Escape {
    state: State,
}

impl Default for Escape {
    fn default() -> Self {
        Self::new()
    }
}

fn newline(b: u8) -> bool {
    b == b'\r' || b == b'\n'
}

impl Escape {
    /// Al empezar es principio de línea.
    pub const fn new() -> Escape {
        Escape {
            state: State::LineStart,
        }
    }

    /// Una tecla.
    pub fn feed(&mut self, b: u8) -> Action {
        let (next, act) = match self.state {
            State::LineStart if b == b'~' => (State::Tilde, Action::Hold),
            State::Tilde if b == b'.' => (State::Middle, Action::Disconnect),
            State::Tilde if b == b'~' => (State::Middle, Action::one(b'~')),
            State::Tilde => (
                if newline(b) {
                    State::LineStart
                } else {
                    State::Middle
                },
                Action::Send {
                    buf: [b'~', b],
                    len: 2,
                },
            ),
            _ if newline(b) => (State::LineStart, Action::one(b)),
            _ => (State::Middle, Action::one(b)),
        };
        self.state = next;
        act
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    fn run(input: &[u8]) -> (Vec<u8>, bool) {
        let mut e = Escape::new();
        let mut out = Vec::new();
        for &b in input {
            match e.feed(b) {
                Action::Disconnect => return (out, true),
                a => out.extend_from_slice(a.bytes()),
            }
        }
        (out, false)
    }

    #[test]
    fn cases() {
        assert_eq!(run(b"~."), (b"".to_vec(), true));
        assert_eq!(run(b"ls\r~."), (b"ls\r".to_vec(), true));
        assert_eq!(run(b"a~."), (b"a~.".to_vec(), false));
        assert_eq!(run(b"~~."), (b"~.".to_vec(), false));
        assert_eq!(run(b"~x"), (b"~x".to_vec(), false));
        assert_eq!(run(b"~\r~."), (b"~\r".to_vec(), true));
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Con cualquier secuencia de 4 teclas, el detector hace lo mismo que
    /// la especificación del módulo escrita aparte (recorriendo la entrada
    /// a mano): corta en el mismo lugar, y hasta ahí manda exactamente los
    /// mismos bytes (`~~` de principio de línea hecho uno, `~` y otra
    /// tecla tal cual, un `~` final todavía guardado).
    #[kani::proof]
    #[kani::unwind(6)]
    fn escape_any() {
        let input: [u8; 4] = kani::any();
        let mut e = Escape::new();
        let mut out = [0u8; 8];
        let mut n = 0;
        let mut cut = None;
        for (i, &b) in input.iter().enumerate() {
            match e.feed(b) {
                Action::Disconnect => {
                    cut = Some(i);
                    break;
                }
                a => {
                    for &x in a.bytes() {
                        out[n] = x;
                        n += 1;
                    }
                }
            }
        }
        // Especificación: recorrer la entrada a mano.
        let mut start = true;
        let mut k = 0;
        let mut want = [0u8; 8];
        let mut m = 0;
        let mut want_cut = None;
        while k < 4 {
            let b = input[k];
            if start && b == b'~' {
                if k + 1 == 4 {
                    break; // `~` guardado al final
                }
                let c = input[k + 1];
                if c == b'.' {
                    want_cut = Some(k + 1);
                    break;
                }
                want[m] = b'~';
                m += 1;
                if c != b'~' {
                    want[m] = c;
                    m += 1;
                }
                start = newline(c);
                k += 2;
                continue;
            }
            want[m] = b;
            m += 1;
            start = newline(b);
            k += 1;
        }
        assert!(cut == want_cut);
        assert!(n == m);
        for i in 0..m {
            assert!(out[i] == want[i]);
        }
    }
}
