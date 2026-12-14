//! Una sesión de cliente SSH sobre [`sunset`], sin E/S propia: quien la
//! usa le pasa los bytes que llegan por TCP ([`Session::net_in`]), manda
//! los que salen ([`Session::net_out`]), le pasa las teclas
//! ([`Session::keys`]) y la hace avanzar ([`Session::poll`]), que escribe en
//! la terminal lo que manda el servidor.
//!
//! Lo que necesita una respuesta de la persona (aceptar la clave del
//! servidor, la contraseña) se pregunta en la terminal y se espera ahí
//! mismo ([`Term::read_key`]): `sunset` exige contestar cada evento antes
//! de seguir, y mientras tanto lo que llegue por la red espera en su
//! búfer.
//!
//! Reglas:
//! * La clave del servidor se le pasa a [`Term::hostkey`] (su SHA-256) y la
//!   conexión sigue solo si contesta que sí. En nsos decide la consola,
//!   con su `known_hosts` ([`crate::known_hosts`]); lo que hace si no se
//!   cambia es mostrar la huella (`SHA256:`, como OpenSSH) y preguntar.
//! * Solo contraseña, como mucho [`PASSWORD_TRIES`] intentos; no se
//!   muestra al teclearla y se borra después de mandarla.
//! * Una shell con pty de 80×24.
//! * `~.` al principio de una línea corta la conexión ([`crate::escape`]).

use crate::escape::{Action, Escape};
use crate::fingerprint;
use heapless::{Deque, String};
use nsos_link::sha256::sha256;
use sunset::{ChanData, ChanHandle, CliEvent, Event, Pty, Runner};

/// Tamaño de cada búfer de [`Runner`]: tiene que entrar el paquete SSH más
/// grande que acepta `sunset` (35 000 bytes).
pub const BUF: usize = 36 * 1024;
/// Intentos de contraseña.
pub const PASSWORD_TRIES: u8 = 3;
/// Largo máximo de una contraseña.
const PASSWORD_MAX: usize = 128;
/// Teclas que esperan para salir.
const PENDING: usize = 512;

/// La terminal de la persona.
pub trait Term {
    /// Escribe tal cual.
    fn write(&mut self, b: &[u8]);
    /// Espera una tecla. `None` si la terminal se cerró.
    fn read_key(&mut self) -> Option<u8>;

    /// ¿Se acepta la clave del servidor? `kind` es el algoritmo
    /// (`ssh-ed25519`) y `hash` el SHA-256 de la clave en formato de
    /// cable. `None` si ya no se puede contestar (la terminal se cerró).
    ///
    /// Lo que hace si no se cambia: muestra la huella y pregunta.
    fn hostkey(&mut self, kind: &[u8], hash: &[u8; 32]) -> Option<bool> {
        self.write(b"clave del servidor (");
        self.write(kind);
        self.write(b"):\r\n  ");
        self.write(&fingerprint::format(hash));
        self.write("\r\n¿es la que esperás? (s/n) ".as_bytes());
        loop {
            let k = self.read_key()?;
            let yes = match k {
                b's' | b'S' => true,
                b'n' | b'N' => false,
                _ => continue,
            };
            self.write(&[k, b'\r', b'\n']);
            return Some(yes);
        }
    }
}

/// Cómo terminó la sesión.
#[derive(Debug)]
pub enum End {
    /// El servidor cerró la sesión (con el estado de salida, si lo mandó).
    Closed(Option<u32>),
    /// La persona no aceptó la clave del servidor.
    HostkeyRejected,
    /// No se pudo entrar (contraseña mal, o el servidor no acepta
    /// contraseñas).
    AuthFailed,
    /// La persona cortó con `~.`.
    Escaped,
    /// Se cerró la terminal.
    TermClosed,
    /// Error del protocolo (o el servidor mandó algo inválido).
    Error(sunset::Error),
}

/// La sesión.
pub struct Session<'a> {
    runner: Runner<'a, sunset::Client>,
    user: String<64>,
    host: String<64>,
    chan: Option<ChanHandle>,
    authenticated: bool,
    pending: Deque<u8, PENDING>,
    escape: Escape,
    tries: u8,
    exit: Option<u32>,
}

impl<'a> Session<'a> {
    /// Una sesión nueva como `user` en `host` (solo para mostrar). `None`
    /// si los nombres no entran.
    pub fn new(
        inbuf: &'a mut [u8],
        outbuf: &'a mut [u8],
        user: &str,
        host: &str,
    ) -> Option<Session<'a>> {
        Some(Session {
            runner: Runner::new_client(inbuf, outbuf),
            user: String::try_from(user).ok()?,
            host: String::try_from(host).ok()?,
            chan: None,
            authenticated: false,
            pending: Deque::new(),
            escape: Escape::new(),
            tries: 0,
            exit: None,
        })
    }

    /// Bytes que llegaron por TCP; devuelve cuántos tomó (el resto, otra
    /// vez después de [`Session::poll`]).
    pub fn net_in(&mut self, data: &[u8]) -> Result<usize, End> {
        self.runner.input(data).map_err(End::Error)
    }

    /// El otro lado cerró la conexión TCP.
    pub fn net_closed(&mut self) {
        self.runner.close_input();
    }

    /// Bytes para mandar por TCP.
    pub fn net_out(&mut self) -> &[u8] {
        self.runner.output_buf()
    }

    /// Se mandaron `n` bytes de [`Session::net_out`].
    pub fn net_sent(&mut self, n: usize) {
        self.runner.consume_output(n);
    }

    /// ¿Ya se entró?
    pub fn authenticated(&self) -> bool {
        self.authenticated
    }

    /// Teclas de la persona. Las que no entran en la cola (si el servidor
    /// no las toma) se pierden, como en una terminal lenta.
    pub fn keys(&mut self, data: &[u8]) -> Option<End> {
        for &b in data {
            match self.escape.feed(b) {
                Action::Disconnect => return Some(End::Escaped),
                a => {
                    for &x in a.bytes() {
                        let _ = self.pending.push_back(x);
                    }
                }
            }
        }
        None
    }

    /// Hace avanzar la sesión: atiende los eventos (preguntando en `term`
    /// lo que haga falta), manda las teclas pendientes y escribe en `term`
    /// lo que mandó el servidor. `Some` si terminó.
    pub fn poll(&mut self, term: &mut impl Term) -> Option<End> {
        loop {
            if let Some(end) = self.events(term) {
                return Some(end);
            }
            let moved = match self.channel_io(term) {
                Ok(m) => m,
                Err(end) => return Some(end),
            };
            if let Some(c) = &self.chan {
                if self.runner.is_channel_closed(c) {
                    return Some(End::Closed(self.exit));
                }
            }
            if !moved {
                return None;
            }
        }
    }

    /// Atiende eventos hasta que no haya más.
    fn events(&mut self, term: &mut impl Term) -> Option<End> {
        loop {
            let mut open_session = false;
            // El evento toma prestado al `Runner` hasta que se suelta: al
            // terminar este bloque.
            let r: Result<(), End> = {
                let ev = match self.runner.progress() {
                    Ok(ev) => ev,
                    Err(e) => return Some(End::Error(e)),
                };
                match ev {
                    Event::Cli(CliEvent::Hostkey(h)) => {
                        let mut wire = [0u8; 512];
                        let key = h.hostkey().map_err(End::Error);
                        match key.and_then(|k| {
                            let n =
                                sunset::sshwire::write_ssh(&mut wire, &k).map_err(End::Error)?;
                            let name = k.algorithm_name().unwrap_or("desconocida");
                            let mut kind = [0u8; 32];
                            let l = name.len().min(32);
                            kind[..l].copy_from_slice(&name.as_bytes()[..l]);
                            Ok((sha256(&wire[..n]), kind, l))
                        }) {
                            Err(e) => Err(e),
                            Ok((hash, kind, l)) => match term.hostkey(&kind[..l], &hash) {
                                Some(true) => h.accept().map_err(End::Error),
                                Some(false) => {
                                    let _ = h.reject();
                                    Err(End::HostkeyRejected)
                                }
                                None => {
                                    let _ = h.reject();
                                    Err(End::TermClosed)
                                }
                            },
                        }
                    }
                    Event::Cli(CliEvent::Banner(b)) => {
                        if let Ok(text) = b.banner() {
                            write_clean(term, text.as_bytes());
                        }
                        Ok(())
                    }
                    Event::Cli(CliEvent::Username(r)) => r.username(&self.user).map_err(End::Error),
                    Event::Cli(CliEvent::Password(r)) => {
                        self.tries += 1;
                        if self.tries > PASSWORD_TRIES {
                            let _ = r.skip();
                            Err(End::AuthFailed)
                        } else {
                            if self.tries > 1 {
                                term.write("contraseña equivocada\r\n".as_bytes());
                            }
                            term.write("contraseña de ".as_bytes());
                            term.write(self.user.as_bytes());
                            term.write(b"@");
                            term.write(self.host.as_bytes());
                            term.write(b": ");
                            let mut pw = [0u8; PASSWORD_MAX];
                            let got = read_secret(term, &mut pw);
                            term.write(b"\r\n");
                            let r = match got {
                                Some(n) => match core::str::from_utf8(&pw[..n]) {
                                    Ok(s) => r.password(s).map_err(End::Error),
                                    Err(_) => {
                                        let _ = r.skip();
                                        Err(End::AuthFailed)
                                    }
                                },
                                None => {
                                    let _ = r.skip();
                                    Err(End::TermClosed)
                                }
                            };
                            // Que no quede en memoria (las copias de `sunset`
                            // son asunto suyo).
                            for b in pw.iter_mut() {
                                zero(b);
                            }
                            r
                        }
                    }
                    Event::Cli(CliEvent::Pubkey(r)) => r.skip().map_err(End::Error),
                    Event::Cli(CliEvent::AgentSign(r)) => r.skip().map_err(End::Error),
                    Event::Cli(CliEvent::Authenticated) => {
                        open_session = true;
                        Ok(())
                    }
                    Event::Cli(CliEvent::SessionOpened(mut o)) => {
                        let pty = Pty {
                            term: String::try_from("xterm").unwrap_or_default(),
                            cols: 80,
                            rows: 24,
                            width: 0,
                            height: 0,
                            modes: heapless::Vec::new(),
                        };
                        o.pty(pty).and_then(|_| o.shell()).map_err(End::Error)
                    }
                    Event::Cli(CliEvent::SessionExit(x)) => {
                        if let sunset::CliSessionExit::Status(s) = x {
                            self.exit = Some(s);
                        }
                        Ok(())
                    }
                    Event::Cli(CliEvent::Defunct) => {
                        return Some(if self.authenticated {
                            End::Closed(self.exit)
                        } else if self.tries > 0 {
                            End::AuthFailed
                        } else {
                            End::Closed(None)
                        });
                    }
                    Event::Cli(CliEvent::PollAgain) | Event::Progressed => Ok(()),
                    Event::None => return None,
                    Event::Serv(_) => {
                        return Some(End::Error(sunset::Error::msg("evento de servidor")))
                    }
                }
            };
            if let Err(end) = r {
                return Some(end);
            }
            if open_session {
                self.authenticated = true;
                match self.runner.open_client_session() {
                    Ok(c) => self.chan = Some(c),
                    Err(e) => return Some(End::Error(e)),
                }
            }
        }
    }

    /// Manda teclas y trae lo que mandó el servidor. `true` si se movió
    /// algo.
    fn channel_io(&mut self, term: &mut impl Term) -> Result<bool, End> {
        let Some(c) = &self.chan else {
            return Ok(false);
        };
        let mut moved = false;
        while !self.pending.is_empty() {
            let (a, _) = self.pending.as_slices();
            // Si todavía no abrió del todo (o ya se cerró), las teclas esperan.
            let n = self
                .runner
                .write_channel(c, ChanData::Normal, a)
                .unwrap_or_default();
            if n == 0 {
                break;
            }
            for _ in 0..n {
                self.pending.pop_front();
            }
            moved = true;
        }
        let mut buf = [0u8; 256];
        loop {
            match self.runner.read_channel_either(c, &mut buf) {
                Ok((0, _)) => break,
                Ok((n, _)) => {
                    term.write(&buf[..n]);
                    moved = true;
                }
                Err(e) => return Err(End::Error(e)),
            }
        }
        Ok(moved)
    }
}

/// Lee una línea sin mostrarla. Borrar (`DEL`, `BS`) borra; Enter
/// termina. Devuelve el largo, o `None` si se cerró la terminal.
fn read_secret(term: &mut impl Term, out: &mut [u8]) -> Option<usize> {
    let mut n = 0;
    loop {
        match term.read_key()? {
            b'\r' | b'\n' => return Some(n),
            0x7f | 0x08 => n = n.saturating_sub(1),
            k if n < out.len() => {
                out[n] = k;
                n += 1;
            }
            _ => {}
        }
    }
}

/// Escribe texto del servidor sacando los caracteres de control salvo
/// salto de línea y tabulador (el banner viene antes de aceptar a nadie:
/// que no pueda mover el cursor ni borrar la pantalla).
fn write_clean(term: &mut impl Term, text: &[u8]) {
    for &b in text {
        match b {
            b'\n' => term.write(b"\r\n"),
            b'\t' | 0x20..=0x7e | 0x80..=0xff => term.write(&[b]),
            _ => {}
        }
    }
}

/// Pone un byte en cero de forma que el compilador no la saque.
fn zero(b: &mut u8) {
    *b = 0;
    core::hint::black_box(b);
}
