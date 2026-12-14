//! Las claves conocidas de servidores SSH (`known_hosts`, ver
//! `docs/ssh.md`). Las tiene la consola, no la cell `ssh`: esa parsea lo
//! que manda un servidor hostil y no puede tocar la tabla.
//!
//! La tabla (`nsos_ssh::known_hosts`) se guarda en el almacén, en el objeto
//! `known_hosts` de la raíz que recibe la consola en la capacidad de
//! arranque 4. Sin almacén, vale solo hasta que se apague. Se lee la
//! primera vez que hace falta; cada cambio se escribe con la versión que se
//! leyó (si otro la cambió entre medio, se vuelve a leer y se aplica el
//! cambio otra vez, una sola vez).

use nsos_rt::abi::Rights;
use nsos_rt::contract::protocols::{store_obj, store_root};
use nsos_rt::contract::{Bytes, Chan, Mem, RW};
use nsos_rt::{bootstrap, mem_create, mem_map, mem_unmap, memory, Sys};
use nsos_ssh::known_hosts::{KnownHosts, ENCODED_MAX};
use nsos_store::proto;

/// El objeto en el almacén.
const OBJECT: &[u8] = b"known_hosts";
/// Dónde se mapea, un momento, el búfer que va y viene del almacén.
const BUF_VADDR: u64 = 0x3100_0000;
/// Tamaño del búfer (la tabla codificada entra entera).
const BUF_SIZE: usize = ENCODED_MAX.div_ceil(4096) * 4096;

type Root = Chan<Sys, store_root::client::Ready>;
type Obj = Chan<Sys, store_obj::client::Idle>;

/// Dónde vive la tabla.
pub enum Where {
    /// Solo en memoria: no hay almacén.
    Memory,
    /// En el almacén.
    Store,
    /// Había almacén pero falló (o el objeto está dañado): solo en memoria
    /// desde ahí, y no se escribe encima de lo que haya.
    Broken,
}

/// La tabla y su lugar en el almacén.
pub struct Known {
    pub table: KnownHosts,
    root: Option<Root>,
    obj: Option<Obj>,
    buf: Option<Mem<RW>>,
    /// Versión del objeto que se leyó (0: no existe todavía).
    version: u64,
    loaded: bool,
    broken: bool,
    /// Para copiar lo que va y viene del búfer.
    scratch: Option<&'static mut [u8]>,
}

impl Known {
    /// Sin leer nada todavía.
    pub fn new() -> Known {
        Known {
            table: KnownHosts::new(),
            root: Root::open(Sys, bootstrap(4)).ok(),
            obj: None,
            buf: None,
            version: 0,
            loaded: false,
            broken: false,
            scratch: None,
        }
    }

    /// Dónde vive la tabla.
    pub fn place(&self) -> Where {
        if self.broken {
            Where::Broken
        } else if self.root.is_none() {
            Where::Memory
        } else {
            Where::Store
        }
    }

    /// La lee del almacén la primera vez. `false` si había almacén y no se
    /// pudo (desde ahí la tabla es solo de memoria).
    pub fn load(&mut self) -> bool {
        if self.loaded {
            return !self.broken;
        }
        self.loaded = true;
        if self.root.is_none() {
            return true;
        }
        if self.open().is_none() || self.read().is_none() {
            self.broken = true;
            self.obj = None;
            self.table = KnownHosts::new();
        }
        !self.broken
    }

    /// Cambia la tabla con `f` (que dice si cambió algo) y la guarda.
    /// Devuelve lo que dijo `f` y si quedó guardada (`true` también si no
    /// hay almacén: no hay dónde).
    pub fn update(&mut self, f: impl Fn(&mut KnownHosts) -> bool) -> (bool, bool) {
        self.load();
        let changed = f(&mut self.table);
        if !changed || !matches!(self.place(), Where::Store) {
            return (changed, matches!(self.place(), Where::Memory));
        }
        for _ in 0..2 {
            match self.write() {
                Some(true) => return (true, true),
                // Otra versión: leerla y volver a aplicar el cambio.
                Some(false) => {
                    if self.read().is_none() {
                        break;
                    }
                    f(&mut self.table);
                }
                None => break,
            }
        }
        // Que no se escriba encima de algo que no se pudo leer o escribir.
        self.broken = true;
        (true, false)
    }

    fn open(&mut self) -> Option<()> {
        let root = self.root.take()?;
        let open = store_root::Open {
            flags: proto::OPEN_WRITE,
            name: Bytes::new(OBJECT)?,
        };
        match root.call(open) {
            Ok(store_root::client::recv::Opening::Opened(root, o)) => {
                self.root = Some(root);
                if !o.write {
                    return None;
                }
                self.obj = Some(Chan::attach(Sys, o.handle));
                self.version = o.version;
            }
            Ok(store_root::client::recv::Opening::Fail(root, _)) => {
                self.root = Some(root);
                return None;
            }
            Err(_) => return None,
        }
        let buf = mem_create(BUF_SIZE)
            .ok()
            .and_then(|h| Mem::<RW>::open(Sys, h).ok())?;
        self.buf = Some(buf);
        self.scratch = Some(memory(ENCODED_MAX).ok()?);
        Some(())
    }

    /// Lee la tabla (si el objeto existe). `None` si no se pudo o está
    /// dañada.
    fn read(&mut self) -> Option<()> {
        let (obj, buf) = (self.obj.take()?, self.buf.take()?);
        let (version, len, buf) = match obj.call(store_obj::Read { buf }) {
            Ok(store_obj::client::recv::Reading::Data(obj, d)) => {
                self.obj = Some(obj);
                (d.version, d.len as usize, d.buf)
            }
            Ok(store_obj::client::recv::Reading::FailMem(obj, f)) => {
                self.obj = Some(obj);
                self.buf = Some(f.buf);
                // Todavía no existe: tabla vacía.
                if f.code == proto::E_NOT_FOUND {
                    self.version = 0;
                    self.table = KnownHosts::new();
                    return Some(());
                }
                return None;
            }
            Err(_) => return None,
        };
        let scratch = self.scratch.as_deref_mut()?;
        let ok = len <= scratch.len() && {
            let map = mem_map(buf.handle(), BUF_VADDR, Rights::READ).ok()?;
            for (i, b) in scratch[..len].iter_mut().enumerate() {
                *b = map.read_u8(i);
            }
            let _ = mem_unmap(map);
            true
        };
        self.buf = Some(buf);
        self.version = version;
        self.table = if version == 0 {
            KnownHosts::new()
        } else if ok {
            KnownHosts::decode(&scratch[..len])?
        } else {
            return None;
        };
        Some(())
    }

    /// Escribe la tabla con la versión leída. `Some(false)` si el objeto
    /// cambió entre medio.
    fn write(&mut self) -> Option<bool> {
        let scratch = self.scratch.as_deref_mut()?;
        let n = self.table.encode(scratch)?;
        let (obj, buf) = (self.obj.take()?, self.buf.take()?);
        let map = mem_map(buf.handle(), BUF_VADDR, Rights::READ | Rights::WRITE).ok()?;
        map.write_bytes(0, &scratch[..n]);
        let _ = mem_unmap(map);
        let req = store_obj::Write {
            expected: self.version,
            len: n as u32,
            buf,
        };
        match obj.call(req) {
            Ok(store_obj::client::recv::Writing::Written(obj, w)) => {
                (self.obj, self.buf) = (Some(obj), Some(w.buf));
                self.version = w.version;
                Some(true)
            }
            Ok(store_obj::client::recv::Writing::FailMem(obj, f)) => {
                (self.obj, self.buf) = (Some(obj), Some(f.buf));
                (f.code == proto::E_VERSION).then_some(false)
            }
            Err(_) => None,
        }
    }
}
