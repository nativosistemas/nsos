//! Tests derivados del modelo del IPC (`Sys` en
//! `verification/lean/Nsos/System.lean`).
//!
//! `lake exe tracegen` ejecuta escenarios de varias cells con canales sobre
//! el modelo (`Sys.step`: syscalls de capacidades y de canal, bloqueo y
//! recolección de extremos inalcanzables) y anota, después de cada paso, el
//! resultado y el estado: quién está bloqueado y en qué extremo, el largo de
//! cada cola, los extremos cerrados y las capacidades vivas de cada cell.
//!
//! Aquí se repiten los mismos pasos con el código real del kernel que no
//! depende del scheduler: la `CSpace` de cada cell, las colas y listas de
//! espera de [`nsos_kcore::channel`] y el recolector de
//! [`nsos_kcore::ipc_gc`], unidos como lo hace el kernel
//! (`kernel/src/syscall.rs` y `kernel/src/cell.rs`): `Message::from_bytes`
//! valida, el handle se resuelve con `get_with`, `send` saca las capacidades
//! con `remove_all` solo si el envío va a tener éxito, `recv` las mete con
//! `insert_all` y deja el mensaje si no entran, con espera se anota bajo el
//! mismo lock, un extremo se cierra cuando muere su última referencia (el
//! `Drop` de su `Arc`) y el recolector corre después de `cap_drop` y de
//! cada envío con capacidades. Se exige el mismo resultado y el mismo estado
//! que el modelo, así las propiedades demostradas en `Nsos/Ipc.lean` (ningún
//! mensaje se pierde ni se duplica, sin despertares perdidos, el recolector
//! no cierra nada vivo) valen para este código en las secuencias probadas.

use nsos_abi::cap::CapHandle;
use nsos_abi::msg::{Message, MAX_CAPS};
use nsos_abi::{Error, Rights};
use nsos_kcore::channel::{Channel, Side};
use nsos_kcore::cspace::{CSpace, Cap};
use nsos_kcore::ipc_gc;

const TRACES: &str = include_str!("data/ipc_model.trace");

/// `QUEUE_LIMIT` de `kernel/src/cell.rs` (y del modelo).
const QUEUE_LIMIT: usize = 64;

/// `ENDPOINT_RIGHTS` de `kernel/src/cell.rs` (y del modelo).
const ENDPOINT_RIGHTS: Rights = Rights(
    Rights::SEND.0 | Rights::RECV.0 | Rights::GRANT.0 | Rights::DUPLICATE.0 | Rights::WAIT.0,
);

/// Un extremo: `Obj.endpoint par lado` (en el kernel, un `Arc<Endpoint>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Obj {
    pair: usize,
    side: Side,
}

impl Obj {
    fn peer(self) -> Obj {
        Obj {
            pair: self.pair,
            side: self.side.peer(),
        }
    }

    fn show(self) -> String {
        format!("{}.{}", self.pair, if self.side == Side::B { 1 } else { 0 })
    }
}

/// Mensaje encolado (los datos se abstraen en la etiqueta, como en el modelo).
struct Msg {
    label: u64,
    caps: Vec<Cap<Obj>>,
}

#[derive(Clone, Copy)]
enum Wait {
    Recv(Obj),
    Send(Obj),
}

struct Sys {
    cells: Vec<CSpace<Obj>>,
    chans: Vec<Channel<Msg, Vec<usize>, QUEUE_LIMIT>>,
    blocked: Vec<Option<Wait>>,
}

fn num<T: core::str::FromStr>(s: &str) -> T {
    s.parse().unwrap_or_else(|_| panic!("número inválido: {s}"))
}

fn handles(s: &str) -> Vec<CapHandle> {
    if s == "-" {
        return Vec::new();
    }
    s.split(',').map(|h| CapHandle(num(h))).collect()
}

fn list<T: ToString>(v: impl IntoIterator<Item = T>) -> String {
    let v: Vec<String> = v.into_iter().map(|x| x.to_string()).collect();
    if v.is_empty() {
        "-".into()
    } else {
        v.join(",")
    }
}

fn show<T>(r: Result<T, Error>, f: impl FnOnce(T) -> String) -> String {
    match r {
        Ok(v) => format!("ok {}", f(v)),
        Err(e) => format!("err {e:?}"),
    }
}

fn show_handles(hs: &[CapHandle]) -> String {
    list(hs.iter().map(|h| h.0))
}

impl Sys {
    fn new(ncells: usize, limit: u32) -> Sys {
        Sys {
            cells: (0..ncells).map(|_| CSpace::new(limit)).collect(),
            chans: Vec::new(),
            blocked: vec![None; ncells],
        }
    }

    fn endpoints(&self) -> impl Iterator<Item = Obj> + '_ {
        (0..self.chans.len()).flat_map(|pair| {
            [Side::A, Side::B]
                .into_iter()
                .map(move |side| Obj { pair, side })
        })
    }

    fn wake(&mut self, ts: Vec<usize>) {
        for t in ts {
            self.blocked[t] = None;
        }
    }

    /// Capacidades a `o` en CSpaces y en colas: las referencias de su `Arc`.
    fn refs(&self, o: Obj) -> (usize, usize) {
        let held = self
            .cells
            .iter()
            .flat_map(|cs| cs.caps())
            .filter(|c| c.object == o)
            .count();
        let in_flight = self
            .endpoints()
            .flat_map(|e| self.chans[e.pair].queue(e.side))
            .flat_map(|m| m.caps.iter())
            .filter(|c| c.object == o)
            .count();
        (held, in_flight)
    }

    /// `Drop for Endpoint`: un extremo sin referencias se cierra; su cola se
    /// descarta, lo que puede dejar sin referencias a otros (en cascada).
    fn settle(&mut self) {
        loop {
            let dead = self
                .endpoints()
                .find(|&e| !self.chans[e.pair].is_closed(e.side) && self.refs(e) == (0, 0));
            let Some(e) = dead else { break };
            let closed = self.chans[e.pair].close(e.side);
            for w in closed.waiters {
                self.wake(w);
            }
            drop(closed.orphans);
        }
    }

    /// `cell::ipc_gc`: arma el grafo de los extremos en vuelo, le pregunta a
    /// `ipc_gc::garbage` y descarta las colas de la basura.
    fn ipc_gc(&mut self) {
        let nodes: Vec<Obj> = self
            .endpoints()
            .filter(|&e| !self.chans[e.pair].is_closed(e.side) && self.refs(e).1 > 0)
            .collect();
        let graph: Vec<ipc_gc::Node> = nodes
            .iter()
            .map(|&e| {
                let (held, in_flight) = self.refs(e);
                ipc_gc::Node {
                    candidate: held == 0,
                    in_flight,
                    contents: self.chans[e.pair]
                        .queue(e.side)
                        .flat_map(|m| m.caps.iter())
                        .filter_map(|c| nodes.iter().position(|&n| n == c.object))
                        .collect(),
                }
            })
            .collect();
        let garbage = ipc_gc::garbage(&graph);
        let queues: Vec<_> = nodes
            .iter()
            .zip(&garbage)
            .filter(|(_, g)| **g)
            .map(|(e, _)| self.chans[e.pair].take_queue(e.side))
            .collect();
        drop(queues);
        self.settle();
    }

    fn running(&self, a: usize) -> Result<(), Error> {
        match self.blocked.get(a) {
            Some(None) => Ok(()),
            Some(Some(_)) => Err(Error::WouldBlock),
            None => Err(Error::BadHandle),
        }
    }

    /// `channel_create`: el canal se crea y sus extremos entran a la CSpace;
    /// si no entran, el kernel los suelta y el canal desaparece sin que nadie
    /// lo vea (el modelo no lo crea).
    fn create(&mut self, a: usize) -> Result<Vec<CapHandle>, Error> {
        self.running(a)?;
        let pair = self.chans.len();
        self.chans.push(Channel::new());
        let caps = vec![
            Cap {
                object: Obj {
                    pair,
                    side: Side::A,
                },
                rights: ENDPOINT_RIGHTS,
            },
            Cap {
                object: Obj {
                    pair,
                    side: Side::B,
                },
                rights: ENDPOINT_RIGHTS,
            },
        ];
        match self.cells[a].insert_all(caps) {
            Ok(hs) => Ok(hs),
            Err((e, _)) => {
                self.chans.pop();
                Err(e)
            }
        }
    }

    fn dup(&mut self, a: usize, h: CapHandle, mask: u32) -> Result<CapHandle, Error> {
        self.running(a)?;
        let mask = Rights::from_bits(mask).ok_or(Error::InvalidArgs)?;
        self.cells[a].dup(h, mask)
    }

    /// `cap_drop`: soltar la capacidad (puede cerrar el extremo) y recolectar.
    fn drop_cap(&mut self, a: usize, h: CapHandle) -> Result<(), Error> {
        self.running(a)?;
        self.cells[a].remove(h)?;
        self.settle();
        self.ipc_gc();
        Ok(())
    }

    /// El kernel pasa una capacidad de `a` a `b` (primero entra en `b`).
    fn give(&mut self, a: usize, b: usize, h: CapHandle) -> Result<CapHandle, Error> {
        let cap = self.cells[a].get(h)?.clone();
        let h2 = self.cells[b].insert(cap)?;
        self.cells[a].remove(h)?;
        Ok(h2)
    }

    /// `send_msg` + `Endpoint::send_with`.
    fn send(
        &mut self,
        a: usize,
        h: CapHandle,
        label: u64,
        hs: &[CapHandle],
        wait: bool,
    ) -> Result<(), Error> {
        self.running(a)?;
        // Lo que escribe la cell: hasta `MAX_CAPS` handles en el arreglo y su
        // cantidad en la cabecera (de más, `from_bytes` lo rechaza).
        let mut raw = Message::default();
        raw.header.label = label;
        raw.header.cap_count = hs.len() as u8;
        for (slot, h) in raw.caps.iter_mut().zip(hs.iter().take(MAX_CAPS)) {
            *slot = *h;
        }
        let msg = Message::from_bytes(&raw.to_bytes())?;
        let Sys { cells, chans, .. } = self;
        let cs = &mut cells[a];
        let ep = cs.get_with(h, Rights::SEND)?.object;
        let r = chans[ep.pair].send(ep.side, || {
            let caps = cs.remove_all(msg.cap_slice(), Rights::GRANT)?;
            Ok(Msg { label, caps })
        });
        match r {
            Ok(woken) => {
                self.wake(woken);
                if !msg.cap_slice().is_empty() {
                    self.ipc_gc();
                }
                Ok(())
            }
            Err(Error::WouldBlock) => {
                if wait {
                    if let Ok(list) = chans[ep.pair].wait_send(ep.side) {
                        if !list.contains(&a) {
                            list.push(a);
                        }
                        self.blocked[a] = Some(Wait::Send(ep.peer()));
                    }
                }
                Err(Error::WouldBlock)
            }
            Err(e) => Err(e),
        }
    }

    /// `recv_msg` + `Endpoint::recv_with`.
    fn recv(&mut self, a: usize, h: CapHandle, wait: bool) -> Result<(u64, Vec<CapHandle>), Error> {
        self.running(a)?;
        let Sys { cells, chans, .. } = self;
        let cs = &mut cells[a];
        let ep = cs.get_with(h, Rights::RECV)?.object;
        let r = chans[ep.pair].recv_with(ep.side, |m| {
            let caps = core::mem::take(&mut m.caps);
            cs.insert_all(caps).map_err(|(e, caps)| {
                m.caps = caps;
                e
            })
        });
        match r {
            Ok((m, hs, woken)) => {
                self.wake(woken);
                Ok((m.label, hs))
            }
            Err(Error::WouldBlock) => {
                if wait {
                    if let Ok(list) = chans[ep.pair].wait_recv(ep.side) {
                        if !list.contains(&a) {
                            list.push(a);
                        }
                        self.blocked[a] = Some(Wait::Recv(ep));
                    }
                }
                Err(Error::WouldBlock)
            }
            Err(e) => Err(e),
        }
    }

    fn state(&self) -> String {
        let b = self.blocked.iter().enumerate().filter_map(|(t, w)| {
            w.map(|w| match w {
                Wait::Recv(e) => format!("{t}r{}", e.show()),
                Wait::Send(e) => format!("{t}s{}", e.show()),
            })
        });
        let q = self.endpoints().filter_map(|e| {
            let n = self.chans[e.pair].queued(e.side);
            (n > 0).then(|| format!("{}:{n}", e.show()))
        });
        let c = self
            .endpoints()
            .filter(|e| self.chans[e.pair].is_closed(e.side))
            .map(|e| e.show());
        let n: Vec<String> = self.cells.iter().map(|cs| cs.len().to_string()).collect();
        format!(
            "b={} q={} c={} n={}",
            list(b),
            list(q),
            list(c),
            n.join(",")
        )
    }

    /// Ejecuta una línea y devuelve el resultado en el formato de la traza.
    fn run(&mut self, a: usize, op: &str, args: &[&str]) -> String {
        let res = match (op, args) {
            ("create", []) => show(self.create(a), |hs| show_handles(&hs)),
            ("dup", [h, mask]) => show(self.dup(a, CapHandle(num(h)), num(mask)), |h| {
                h.0.to_string()
            }),
            ("drop", [h]) => show(self.drop_cap(a, CapHandle(num(h))), |()| "-".into()),
            ("give", [b, h]) => show(self.give(a, num(b), CapHandle(num(h))), |h| h.0.to_string()),
            ("send", [h, label, hs, w]) => show(
                self.send(a, CapHandle(num(h)), num(label), &handles(hs), *w == "1"),
                |()| "-".into(),
            ),
            ("fill", [h, k, label]) => {
                let (k, label): (u64, u64) = (num(k), num(label));
                let mut out = format!("ok {k}");
                for i in 0..k {
                    if let Err(e) = self.send(a, CapHandle(num(h)), label + i, &[], false) {
                        out = format!("err {e:?} {i}");
                        break;
                    }
                }
                out
            }
            ("recv", [h, w]) => show(self.recv(a, CapHandle(num(h)), *w == "1"), |(l, hs)| {
                format!("{l} {}", show_handles(&hs))
            }),
            ("info", [h]) => show(self.cells[a].get(CapHandle(num(h))).cloned(), |c| {
                format!("{}:{}", c.object.show(), c.rights.bits())
            }),
            _ => panic!("operación desconocida: {op} {args:?}"),
        };
        self.settle();
        res
    }
}

#[test]
fn ipc_matches_lean_model() {
    let mut sys: Option<Sys> = None;
    let (mut ops, mut blocked, mut full, mut closed, mut moved) = (0, 0, 0, 0, 0);
    for (n, line) in TRACES.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("I ") {
            let (cells, limit) = rest.split_once(' ').expect("I <cells> <límite>");
            sys = Some(Sys::new(num(cells), num(limit)));
            continue;
        }
        let (call, expected) = line.split_once(" => ").expect("línea sin =>");
        let mut words = call.split(' ');
        let a: usize = num(words.next().unwrap());
        let op = words.next().expect("falta la operación");
        let args: Vec<&str> = words.collect();
        let sys = sys.as_mut().expect("operación antes de I");
        let got = format!("{} | {}", sys.run(a, op, &args), sys.state());
        assert_eq!(
            got,
            expected,
            "línea {}: `{call}` no coincide con el modelo",
            n + 1
        );
        ops += 1;
        blocked += usize::from(!expected.contains("b=- "));
        full += usize::from(expected.contains("err WouldBlock") && (op == "send" || op == "fill"));
        closed += usize::from(op == "recv" && expected.contains("err PeerClosed"));
        moved +=
            usize::from(op == "recv" && expected.starts_with("ok") && !expected.contains(" - |"));
    }
    // Que la traza cubra los casos que importan, no solo errores de handle.
    assert!(
        ops > 2000,
        "la traza es demasiado corta ({ops} operaciones)"
    );
    assert!(blocked > 50, "pocos pasos con cells bloqueadas ({blocked})");
    assert!(full > 10, "pocas colas llenas ({full})");
    assert!(closed > 10, "pocos recv con el peer cerrado ({closed})");
    assert!(moved > 10, "pocas capacidades recibidas ({moved})");
}
