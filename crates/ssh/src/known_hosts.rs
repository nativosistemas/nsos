//! La tabla de claves conocidas de servidores SSH (`known_hosts`, ver
//! `docs/ssh.md`): para cada máquina y puerto, el SHA-256 de la clave que
//! la persona aceptó. La guarda la consola en el almacén, en el objeto
//! `known_hosts` de su dueño, con el formato de [`Table::encode`].
//!
//! Qué hace la consola con una clave ([`Table::classify`], el modelo es
//! `Nsos.KnownHosts.check` en `verification/lean`):
//! * conocida (misma máquina, mismo puerto, misma clave): sigue sin
//!   preguntar;
//! * cambiada (la máquina está con otra clave): corta, avisa y **no**
//!   pregunta (para cambiarla hay que olvidar la vieja a propósito);
//! * desconocida: pregunta, y solo si la persona acepta la agrega.
//!
//! La máquina se compara sin distinguir mayúsculas (como un nombre de DNS)
//! y se guarda en minúscula. Sin heap: la tabla tiene lugar para `N`
//! entradas.

/// Largo máximo del nombre de la máquina (el mismo que acepta la consola).
pub const HOST_MAX: usize = 64;
/// Entradas de la tabla de la consola.
pub const MAX: usize = 64;
/// Lo primero del objeto: el formato y su versión.
pub const MAGIC: &[u8; 8] = b"NSOSKH01";
/// Bytes de cada entrada codificada: largo del nombre, el nombre (con
/// ceros al final), el puerto y la huella.
pub const RECORD: usize = 1 + HOST_MAX + 2 + 32;
/// Bytes de la cabecera: `MAGIC` y la cantidad de entradas.
pub const HEADER: usize = MAGIC.len() + 1;
/// Lo más largo que puede medir la tabla codificada.
pub const ENCODED_MAX: usize = encoded_len(MAX);

/// Lo que mide una tabla de `n` entradas codificada.
pub const fn encoded_len(n: usize) -> usize {
    HEADER + n * RECORD
}

/// La tabla de la consola.
pub type KnownHosts = Table<MAX>;

/// Una entrada: máquina, puerto y SHA-256 de la clave.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Entry {
    host: [u8; HOST_MAX],
    host_len: u8,
    port: u16,
    hash: [u8; 32],
}

impl Entry {
    const EMPTY: Entry = Entry {
        host: [0; HOST_MAX],
        host_len: 0,
        port: 0,
        hash: [0; 32],
    };

    /// La máquina (en minúscula).
    pub fn host(&self) -> &[u8] {
        &self.host[..self.host_len as usize]
    }

    /// El puerto.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// El SHA-256 de la clave.
    pub fn hash(&self) -> &[u8; 32] {
        &self.hash
    }

    fn is(&self, host: &[u8], port: u16) -> bool {
        self.port == port && same_host(self.host(), host)
    }
}

/// ¿Es el mismo nombre de máquina, sin distinguir mayúsculas? Byte a byte,
/// en vez de `<[u8]>::eq_ignore_ascii_case` de `core`: aquella compara de a
/// bloques y con ella las pruebas de Kani de la tabla no terminaban.
fn same_host(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.eq_ignore_ascii_case(y))
}

/// ¿Es la misma clave? Con un recorrido de largo fijo en vez de `==`
/// sobre los arreglos: con `==`, Kani daba resultados distintos para la
/// misma comparación (`classify_matches`, `lookup_insert`).
fn same_key(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.iter().zip(b).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

/// Qué es una clave para la tabla.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Verdict {
    /// La máquina está, con esta clave.
    Known,
    /// La máquina no está.
    Unknown,
    /// La máquina está con otra clave (la que se aceptó antes).
    Changed([u8; 32]),
}

/// Por qué no se pudo agregar.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum InsertError {
    /// El nombre es vacío, muy largo o tiene caracteres que no van.
    BadHost,
    /// No hay lugar.
    Full,
}

/// ¿Sirve como nombre de máquina? ASCII visible, sin espacios, de 1 a
/// [`HOST_MAX`] bytes.
pub fn valid_host(host: &[u8]) -> bool {
    !host.is_empty() && host.len() <= HOST_MAX && host.iter().all(|&b| (0x21..=0x7e).contains(&b))
}

/// Una tabla de hasta `N` entradas, sin dos para la misma máquina y
/// puerto.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Table<const N: usize> {
    entries: [Entry; N],
    len: usize,
}

impl<const N: usize> Default for Table<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> Table<N> {
    /// Una tabla vacía.
    pub const fn new() -> Self {
        Table {
            entries: [Entry::EMPTY; N],
            len: 0,
        }
    }

    /// Cuántas entradas tiene.
    pub fn len(&self) -> usize {
        self.len
    }

    /// ¿Está vacía?
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Las entradas, en el orden en que se agregaron.
    pub fn entries(&self) -> &[Entry] {
        &self.entries[..self.len]
    }

    fn find(&self, host: &[u8], port: u16) -> Option<usize> {
        // Con el índice acotado por `N` (y no iterando `entries()`): así
        // Kani sabe cuántas vueltas da el bucle.
        (0..N)
            .take_while(|&i| i < self.len)
            .find(|&i| self.entries[i].is(host, port))
    }

    /// La clave aceptada para `host` y `port`, si hay.
    pub fn lookup(&self, host: &[u8], port: u16) -> Option<&[u8; 32]> {
        self.find(host, port).map(|i| &self.entries[i].hash)
    }

    /// Qué es la clave `hash` para `host` y `port`.
    pub fn classify(&self, host: &[u8], port: u16, hash: &[u8; 32]) -> Verdict {
        match self.lookup(host, port) {
            None => Verdict::Unknown,
            Some(k) if same_key(k, hash) => Verdict::Known,
            Some(k) => Verdict::Changed(*k),
        }
    }

    /// Agrega `host` y `port` con la clave `hash` (si ya estaba, la
    /// reemplaza). Si falla, la tabla queda como estaba.
    pub fn insert(&mut self, host: &[u8], port: u16, hash: &[u8; 32]) -> Result<(), InsertError> {
        if !valid_host(host) {
            return Err(InsertError::BadHost);
        }
        let i = match self.find(host, port) {
            Some(i) => i,
            None if self.len < N => {
                self.len += 1;
                self.len - 1
            }
            None => return Err(InsertError::Full),
        };
        let mut e = Entry::EMPTY;
        for (d, s) in e.host.iter_mut().zip(host) {
            *d = s.to_ascii_lowercase();
        }
        e.host_len = host.len() as u8;
        e.port = port;
        e.hash = *hash;
        self.entries[i] = e;
        Ok(())
    }

    /// Saca `host` y `port`. `false` si no estaba.
    pub fn remove(&mut self, host: &[u8], port: u16) -> bool {
        let Some(i) = self.find(host, port) else {
            return false;
        };
        self.entries.copy_within(i + 1..self.len, i);
        self.len -= 1;
        self.entries[self.len] = Entry::EMPTY;
        true
    }

    /// Escribe la tabla en `out` ([`encoded_len`] de la cantidad de
    /// entradas). `None` si no entra.
    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        let n = encoded_len(self.len);
        let out = out.get_mut(..n)?;
        out[..MAGIC.len()].copy_from_slice(MAGIC);
        out[MAGIC.len()] = self.len as u8;
        for i in (0..N).take_while(|&i| i < self.len) {
            let (r, e) = (&mut out[HEADER + i * RECORD..][..RECORD], &self.entries[i]);
            r[0] = e.host_len;
            r[1..1 + HOST_MAX].copy_from_slice(&e.host);
            r[1 + HOST_MAX..3 + HOST_MAX].copy_from_slice(&e.port.to_le_bytes());
            r[3 + HOST_MAX..].copy_from_slice(&e.hash);
        }
        Some(n)
    }

    /// Lee una tabla escrita por [`Table::encode`]. `None` si los bytes no
    /// son exactamente una tabla válida: otro formato, más de `N`
    /// entradas, un largo que no da, un nombre que no sirve o con
    /// mayúsculas, bytes de más después del nombre, o dos entradas para la
    /// misma máquina y puerto.
    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() < HEADER || &data[..MAGIC.len()] != MAGIC {
            return None;
        }
        let n = data[MAGIC.len()] as usize;
        if n > N || data.len() != encoded_len(n) {
            return None;
        }
        let mut t = Self::new();
        for r in data[HEADER..].as_chunks::<RECORD>().0 {
            let len = r[0] as usize;
            let name = &r[1..1 + HOST_MAX];
            if !valid_host(name.get(..len)?)
                || name[..len].iter().any(u8::is_ascii_uppercase)
                || name[len..].iter().any(|&b| b != 0)
            {
                return None;
            }
            let port = u16::from_le_bytes([r[1 + HOST_MAX], r[2 + HOST_MAX]]);
            if t.find(&name[..len], port).is_some() {
                return None;
            }
            let mut e = Entry::EMPTY;
            e.host.copy_from_slice(name);
            e.host_len = len as u8;
            e.port = port;
            e.hash.copy_from_slice(&r[3 + HOST_MAX..]);
            t.entries[t.len] = e;
            t.len += 1;
        }
        Some(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(b: u8) -> [u8; 32] {
        [b; 32]
    }

    #[test]
    fn classify_and_insert() {
        let mut t = KnownHosts::new();
        assert_eq!(t.classify(b"10.0.2.2", 22, &h(1)), Verdict::Unknown);
        t.insert(b"10.0.2.2", 22, &h(1)).unwrap();
        assert_eq!(t.classify(b"10.0.2.2", 22, &h(1)), Verdict::Known);
        assert_eq!(t.classify(b"10.0.2.2", 22, &h(2)), Verdict::Changed(h(1)));
        // Otro puerto es otra máquina.
        assert_eq!(t.classify(b"10.0.2.2", 2222, &h(1)), Verdict::Unknown);
        // Sin distinguir mayúsculas; se guarda en minúscula.
        t.insert(b"Servidor.Lan", 22, &h(3)).unwrap();
        assert_eq!(t.classify(b"servidor.lan", 22, &h(3)), Verdict::Known);
        assert_eq!(t.entries()[1].host(), b"servidor.lan");
        // Reemplazar no agrega.
        t.insert(b"SERVIDOR.LAN", 22, &h(4)).unwrap();
        assert_eq!(t.len(), 2);
        assert_eq!(t.lookup(b"servidor.lan", 22), Some(&h(4)));
    }

    #[test]
    fn bad_host_and_full() {
        let mut t = Table::<2>::new();
        assert_eq!(t.insert(b"", 22, &h(0)), Err(InsertError::BadHost));
        assert_eq!(t.insert(b"a b", 22, &h(0)), Err(InsertError::BadHost));
        assert_eq!(
            t.insert(&[b'a'; HOST_MAX + 1], 22, &h(0)),
            Err(InsertError::BadHost)
        );
        t.insert(&[b'a'; HOST_MAX], 22, &h(0)).unwrap();
        t.insert(b"b", 22, &h(0)).unwrap();
        assert_eq!(t.insert(b"c", 22, &h(0)), Err(InsertError::Full));
        // Reemplazar con la tabla llena sí se puede.
        t.insert(b"b", 22, &h(9)).unwrap();
        assert_eq!(t.len(), 2);
    }

    #[test]
    fn remove_keeps_order() {
        let mut t = KnownHosts::new();
        for (i, name) in [&b"a"[..], b"b", b"c"].iter().enumerate() {
            t.insert(name, 22, &h(i as u8)).unwrap();
        }
        assert!(t.remove(b"B", 22));
        assert!(!t.remove(b"b", 22));
        let names: std::vec::Vec<&[u8]> = t.entries().iter().map(|e| e.host()).collect();
        assert_eq!(names, [&b"a"[..], b"c"]);
        assert_eq!(t.lookup(b"c", 22), Some(&h(2)));
    }

    #[test]
    fn roundtrip() {
        let mut t = KnownHosts::new();
        let mut buf = [0u8; ENCODED_MAX];
        assert_eq!(t.encode(&mut buf), Some(HEADER));
        assert_eq!(KnownHosts::decode(&buf[..HEADER]), Some(t.clone()));
        for i in 0..MAX {
            let name = std::format!("maquina{i}");
            t.insert(name.as_bytes(), 22, &h(i as u8)).unwrap();
        }
        let n = t.encode(&mut buf).unwrap();
        assert_eq!(n, ENCODED_MAX);
        assert_eq!(KnownHosts::decode(&buf[..n]), Some(t.clone()));
        assert_eq!(t.encode(&mut buf[..n - 1]), None);
    }

    #[test]
    fn decode_rejects() {
        let mut t = KnownHosts::new();
        t.insert(b"a", 22, &h(1)).unwrap();
        let mut buf = [0u8; ENCODED_MAX];
        let n = t.encode(&mut buf).unwrap();
        let good = buf[..n].to_vec();
        assert!(KnownHosts::decode(&good).is_some());
        // Cortada, con bytes de más, otro formato, más entradas de las que
        // hay.
        assert!(KnownHosts::decode(&good[..n - 1]).is_none());
        let mut long = good.clone();
        long.push(0);
        assert!(KnownHosts::decode(&long).is_none());
        let mut b = good.clone();
        b[7] = b'2';
        assert!(KnownHosts::decode(&b).is_none());
        let mut b = good.clone();
        b[8] = 2;
        assert!(KnownHosts::decode(&b).is_none());
        // Nombre vacío, con mayúscula, con basura después, largo de más.
        for (i, v) in [
            (HEADER, 0),
            (HEADER + 1, b'A'),
            (HEADER + 3, 1),
            (HEADER, 65),
        ] {
            let mut b = good.clone();
            b[i] = v;
            assert!(KnownHosts::decode(&b).is_none(), "{i} {v}");
        }
        // Dos veces la misma máquina.
        let mut two = good.clone();
        two[8] = 2;
        two.extend_from_slice(&good[HEADER..]);
        assert!(KnownHosts::decode(&two).is_none());
        // Más entradas de las que entran en la tabla.
        assert!(Table::<0>::decode(&good).is_none());
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Un nombre cualquiera de hasta 2 bytes (puede no servir).
    fn any_host(buf: &mut [u8; 2]) -> &[u8] {
        *buf = kani::any();
        let n: usize = kani::any();
        kani::assume(n <= 2);
        &buf[..n]
    }

    /// Una tabla de 2 lugares a la que se le agregaron 0, 1 o 2 entradas
    /// cualesquiera (así cumple sus invariantes).
    fn any_table() -> Table<2> {
        let mut t = Table::new();
        for _ in 0..2 {
            if kani::any() {
                let mut b = [0u8; 2];
                let host = any_host(&mut b);
                let _ = t.insert(host, kani::any(), &kani::any());
            }
        }
        t
    }

    /// Lo mismo en las dos búsquedas: nada, o la misma clave.
    fn same_entry(a: Option<&[u8; 32]>, b: Option<&[u8; 32]>) -> bool {
        match (a, b) {
            (None, None) => true,
            (Some(x), Some(y)) => same_key(x, y),
            _ => false,
        }
    }

    /// Lo que se agregó se encuentra con esa clave.
    #[kani::proof]
    #[kani::unwind(34)]
    fn lookup_insert() {
        let mut t = any_table();
        let mut b = [0u8; 2];
        let host = any_host(&mut b);
        let port: u16 = kani::any();
        let k: [u8; 32] = kani::any();
        if t.insert(host, port, &k).is_ok() {
            assert!(t.lookup(host, port).is_some_and(|x| same_key(x, &k)));
            assert!(matches!(t.classify(host, port, &k), Verdict::Known));
        }
    }

    /// Agregar no cambia lo que hay para otra máquina o puerto (ni
    /// fallando).
    #[kani::proof]
    #[kani::unwind(34)]
    fn lookup_insert_other() {
        let mut t = any_table();
        let (mut b1, mut b2) = ([0u8; 2], [0u8; 2]);
        let (h1, h2) = (any_host(&mut b1), any_host(&mut b2));
        let (p1, p2): (u16, u16) = (kani::any(), kani::any());
        kani::assume(p1 != p2 || !same_host(h1, h2));
        let before = t.lookup(h2, p2).copied();
        let _ = t.insert(h1, p1, &kani::any());
        assert!(same_entry(t.lookup(h2, p2), before.as_ref()));
    }

    /// Lo que se sacó ya no está.
    #[kani::proof]
    #[kani::unwind(34)]
    fn lookup_remove() {
        let mut t = any_table();
        let mut b = [0u8; 2];
        let host = any_host(&mut b);
        let port: u16 = kani::any();
        let was = t.lookup(host, port).is_some();
        assert!(t.remove(host, port) == was);
        assert!(t.lookup(host, port).is_none());
    }

    /// Sacar no cambia lo que hay para otra máquina o puerto.
    #[kani::proof]
    #[kani::unwind(34)]
    fn lookup_remove_other() {
        let mut t = any_table();
        let (mut b1, mut b2) = ([0u8; 2], [0u8; 2]);
        let (h1, h2) = (any_host(&mut b1), any_host(&mut b2));
        let (p1, p2): (u16, u16) = (kani::any(), kani::any());
        kani::assume(p1 != p2 || !same_host(h1, h2));
        let before = t.lookup(h2, p2).copied();
        t.remove(h1, p1);
        assert!(same_entry(t.lookup(h2, p2), before.as_ref()));
    }

    /// `classify` dice lo mismo que `lookup`: conocida solo con la misma
    /// clave, cambiada (con la vieja) solo con otra.
    #[kani::proof]
    #[kani::unwind(34)]
    fn classify_matches() {
        let t = any_table();
        let mut b = [0u8; 2];
        let host = any_host(&mut b);
        let port: u16 = kani::any();
        let k: [u8; 32] = kani::any();
        match t.classify(host, port, &k) {
            Verdict::Known => assert!(t.lookup(host, port).is_some_and(|x| same_key(x, &k))),
            Verdict::Unknown => assert!(t.lookup(host, port).is_none()),
            Verdict::Changed(old) => {
                assert!(!same_key(&old, &k));
                assert!(t.lookup(host, port).is_some_and(|x| same_key(x, &old)));
            }
        }
    }

    /// Con cualquier largo que no sea el de una tabla de 1 entrada (hasta
    /// ese largo): sin pánicos, y lo único que se acepta es la tabla vacía,
    /// que vuelve a dar los mismos bytes.
    #[kani::proof]
    #[kani::unwind(12)]
    fn decode_short() {
        let data: [u8; encoded_len(1)] = kani::any();
        let n: usize = kani::any();
        kani::assume(n < data.len());
        if let Some(t) = Table::<1>::decode(&data[..n]) {
            assert!(n == encoded_len(0) && t.is_empty());
            let mut out = [0u8; encoded_len(0)];
            assert!(t.encode(&mut out) == Some(n));
            assert!(out == data[..encoded_len(0)]);
        }
    }

    /// Con cualquier contenido de una entrada: sin pánicos; si se acepta,
    /// volver a escribir la tabla da exactamente esos bytes (una sola
    /// codificación). El largo es fijo: con un largo simbólico la prueba
    /// no terminaba en la CI.
    #[kani::proof]
    #[kani::unwind(66)]
    fn decode_one() {
        let data: [u8; encoded_len(1)] = kani::any();
        if let Some(t) = Table::<1>::decode(&data) {
            assert!(t.len() == 1);
            let mut out = [0u8; encoded_len(1)];
            assert!(t.encode(&mut out) == Some(data.len()));
            // En dos mitades, para que ninguna comparación pase de 66 vueltas.
            let half = data.len() / 2;
            assert!(out[..half] == data[..half]);
            assert!(out[half..] == data[half..]);
        }
    }
}
