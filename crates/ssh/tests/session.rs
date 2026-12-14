//! El cliente contra un servidor de `sunset` en memoria: la clave del
//! servidor se pregunta, la contraseña buena entra y la mala no, la shell
//! lleva y trae bytes, `~.` corta y cuando el servidor corta la conexión
//! la sesión termina. Quien implementa `Term::hostkey` (la cell, que le
//! pregunta a la consola) recibe el SHA-256 de la clave del servidor.

use nsos_ssh::{End, Session, Term};
use std::collections::VecDeque;
use sunset::{ChanData, ChanHandle, Event, KeyType, Runner, ServEvent, SignKey};

/// Una terminal con teclas escritas de antemano.
struct Script {
    keys: VecDeque<u8>,
    out: Vec<u8>,
    /// Si es `Some`, `hostkey` contesta esto sin preguntar (como la cell
    /// con la consola) y anota lo que recibió.
    decide: Option<bool>,
    seen: Vec<(Vec<u8>, [u8; 32])>,
}

impl Script {
    fn new(keys: &[u8]) -> Script {
        Script {
            keys: keys.iter().copied().collect(),
            out: Vec::new(),
            decide: None,
            seen: Vec::new(),
        }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.out).into_owned()
    }
}

impl Term for Script {
    fn write(&mut self, b: &[u8]) {
        self.out.extend_from_slice(b);
    }
    fn read_key(&mut self) -> Option<u8> {
        self.keys.pop_front()
    }
    fn hostkey(&mut self, kind: &[u8], hash: &[u8; 32]) -> Option<bool> {
        let Some(d) = self.decide else {
            // Lo de siempre: mostrar la huella y preguntar.
            return Term::hostkey(&mut Asker(self), kind, hash);
        };
        self.seen.push((kind.to_vec(), *hash));
        Some(d)
    }
}

/// `Script` con el `hostkey` de siempre.
struct Asker<'a>(&'a mut Script);

impl Term for Asker<'_> {
    fn write(&mut self, b: &[u8]) {
        self.0.write(b)
    }
    fn read_key(&mut self) -> Option<u8> {
        self.0.read_key()
    }
}

/// El servidor de prueba: contraseña `secreta` para `pablo`; la shell
/// contesta cada línea con `eco: <línea>` y `fin` cierra la sesión.
struct Server<'a> {
    runner: Runner<'a, sunset::Server>,
    key: SignKey,
    chan: Option<ChanHandle>,
    line: Vec<u8>,
    tries: usize,
    closed: bool,
}

impl Server<'_> {
    fn poll(&mut self) {
        loop {
            let mut opened = None;
            {
                let ev = self.runner.progress().expect("servidor");
                match ev {
                    Event::Serv(ServEvent::Hostkeys(h)) => h.hostkeys(&[&self.key]).unwrap(),
                    Event::Serv(ServEvent::FirstAuth(mut a)) => {
                        a.enable_password_auth(true).unwrap();
                        a.reject().unwrap();
                    }
                    Event::Serv(ServEvent::PasswordAuth(a)) => {
                        self.tries += 1;
                        if a.matches_username("pablo") && a.matches_password("secreta") {
                            a.allow().unwrap()
                        } else {
                            a.reject().unwrap()
                        }
                    }
                    Event::Serv(ServEvent::OpenSession(o)) => opened = Some(o.accept().unwrap()),
                    Event::Serv(ServEvent::SessionPty(p)) => p.succeed().unwrap(),
                    Event::Serv(ServEvent::SessionShell(s)) => s.succeed().unwrap(),
                    Event::None => break,
                    _ => {}
                }
            }
            if let Some(c) = opened {
                self.chan = Some(c);
            }
        }
        let Some(c) = &self.chan else { return };
        let mut buf = [0u8; 256];
        loop {
            let n = self
                .runner
                .read_channel(c, ChanData::Normal, &mut buf)
                .unwrap_or(0);
            if n == 0 {
                break;
            }
            for &b in &buf[..n] {
                if b == b'\r' {
                    let line = std::mem::take(&mut self.line);
                    if line == b"fin" {
                        let c = self.chan.take().unwrap();
                        self.runner.channel_done(c).unwrap();
                        self.closed = true;
                        return;
                    }
                    let mut reply = b"eco: ".to_vec();
                    reply.extend_from_slice(&line);
                    reply.extend_from_slice(b"\r\n");
                    self.runner
                        .write_channel(c, ChanData::Normal, &reply)
                        .unwrap();
                } else {
                    self.line.push(b);
                }
            }
        }
    }
}

/// Lleva los bytes de un lado al otro hasta que la sesión termina o no se
/// mueve nada.
fn run(keys: &[u8], later: &[u8]) -> (Option<End>, String, usize) {
    let (end, term, tries, _) = run_with(Script::new(keys), later);
    (end, term.text(), tries)
}

/// Como `run`, con una terminal armada y devolviendo también la huella de
/// la clave del servidor.
fn run_with(mut term: Script, later: &[u8]) -> (Option<End>, Script, usize, [u8; 50]) {
    let (mut ci, mut co) = (
        vec![0u8; nsos_ssh::session::BUF],
        vec![0u8; nsos_ssh::session::BUF],
    );
    let (mut si, mut so) = (
        vec![0u8; nsos_ssh::session::BUF],
        vec![0u8; nsos_ssh::session::BUF],
    );
    let mut cli = Session::new(&mut ci, &mut co, "pablo", "10.0.2.2").unwrap();
    let mut srv = Server {
        runner: Runner::new_server(&mut si, &mut so),
        key: SignKey::generate(KeyType::Ed25519, None).unwrap(),
        chan: None,
        line: Vec::new(),
        tries: 0,
        closed: false,
    };
    let mut wire = [0u8; 512];
    let n = sunset::sshwire::write_ssh(&mut wire, &srv.key.pubkey()).unwrap();
    let fp = nsos_ssh::fingerprint::of_wire(&wire[..n]);
    let mut sent_later = false;
    for _ in 0..2000 {
        if let Some(end) = cli.poll(&mut term) {
            return (Some(end), term, srv.tries, fp);
        }
        // Cliente → servidor.
        let out = cli.net_out().to_vec();
        let n = srv.runner.input(&out).unwrap();
        cli.net_sent(n);
        srv.poll();
        // Servidor → cliente.
        let out = srv.runner.output_buf().to_vec();
        if !out.is_empty() {
            let n = cli.net_in(&out).unwrap();
            srv.runner.consume_output(n);
        }
        // `sunset` no tiene cómo cerrar un canal desde el servidor: este
        // corta la conexión TCP, y el cliente se entera como en la cell.
        if srv.closed && srv.runner.output_buf().is_empty() {
            cli.net_closed();
        }
        if cli.authenticated() && !sent_later {
            sent_later = true;
            if let Some(end) = cli.keys(later) {
                return (Some(end), term, srv.tries, fp);
            }
        }
    }
    (None, term, srv.tries, fp)
}

#[test]
fn password_and_shell() {
    let (end, text, tries) = run(b"ssecreta\r", b"hola\rfin\r");
    assert!(
        text.contains("clave del servidor (ssh-ed25519):\r\n  SHA256:"),
        "{text}"
    );
    assert!(text.contains("contraseña de pablo@10.0.2.2: "), "{text}");
    assert!(!text.contains("secreta"), "la contraseña se mostró: {text}");
    assert!(text.contains("eco: hola\r\n"), "{text}");
    assert!(matches!(end, Some(End::Closed(_))), "{end:?} {text}");
    assert_eq!(tries, 1);
}

#[test]
fn hostkey_rejected() {
    let (end, text, tries) = run(b"n", b"");
    assert!(matches!(end, Some(End::HostkeyRejected)), "{end:?}");
    assert!(!text.contains("contraseña"), "{text}");
    assert_eq!(tries, 0);
}

#[test]
fn wrong_password() {
    let (end, text, tries) = run(b"suna\rdos\rtres\r", b"");
    assert!(matches!(end, Some(End::AuthFailed)), "{end:?} {text}");
    assert_eq!(tries, 3);
    assert_eq!(text.matches("contraseña equivocada").count(), 2, "{text}");
}

#[test]
fn second_try() {
    let (end, text, tries) = run(b"smala\rsecreta\r", b"fin\r");
    assert!(matches!(end, Some(End::Closed(_))), "{end:?} {text}");
    assert_eq!(tries, 2);
}

#[test]
fn escape_cuts() {
    let (end, text, _) = run(b"ssecreta\r", b"hola\r~.");
    assert!(matches!(end, Some(End::Escaped)), "{end:?} {text}");
}

#[test]
fn term_closed_at_prompt() {
    let (end, _, _) = run(b"", b"");
    assert!(matches!(end, Some(End::TermClosed)), "{end:?}");
}

/// La cell decide la clave con la consola: recibe el algoritmo y el
/// SHA-256 de la clave (el de la huella), no se pregunta nada en la
/// terminal, y si la consola dice que no, no se intenta entrar.
#[test]
fn hostkey_decided_elsewhere() {
    let mut term = Script::new(b"secreta\r");
    term.decide = Some(true);
    let (end, term, tries, fp) = run_with(term, b"fin\r");
    assert!(
        matches!(end, Some(End::Closed(_))),
        "{end:?} {}",
        term.text()
    );
    assert!(
        !term.text().contains("clave del servidor"),
        "{}",
        term.text()
    );
    assert_eq!(term.seen.len(), 1);
    assert_eq!(term.seen[0].0, b"ssh-ed25519");
    assert_eq!(nsos_ssh::fingerprint::format(&term.seen[0].1), fp);
    assert_eq!(tries, 1);

    let mut term = Script::new(b"");
    term.decide = Some(false);
    let (end, term, tries, _) = run_with(term, b"");
    assert!(matches!(end, Some(End::HostkeyRejected)), "{end:?}");
    assert_eq!(term.seen.len(), 1);
    assert_eq!(tries, 0);
}
