//! Disco del almacén (`crates/store`). El disco no es de confianza: un
//! disco dañado o armado a mano no puede hacer entrar en pánico al almacén
//! ni hacerle devolver datos que no coinciden con su hash.
//!
//! El objetivo arma un almacén válido con algunos objetos, le aplica los
//! cambios de bytes que pide el fuzzer (así llega a superbloques y tablas
//! casi válidos, que con bytes al azar no saldrían nunca), y lo monta sin
//! permitir formatear. Si monta: cada objeto está dentro del disco y sus
//! datos coinciden con el hash de la tabla; escribir uno nuevo no entra en
//! pánico, y si se confirma, al volver a montar está.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nsos_link::sha256::sha256;
use nsos_store::layout::Name;
use nsos_store::{BlockDev, DevError, Store, BLOCK};

const BLOCKS: usize = 48;

#[derive(Clone)]
struct MemDev(Vec<[u8; BLOCK]>);

impl BlockDev for MemDev {
    fn blocks(&self) -> u32 {
        self.0.len() as u32
    }
    fn read(&mut self, blk: u32, buf: &mut [u8; BLOCK]) -> Result<(), DevError> {
        *buf = *self.0.get(blk as usize).ok_or(DevError)?;
        Ok(())
    }
    fn write(&mut self, blk: u32, buf: &[u8; BLOCK]) -> Result<(), DevError> {
        *self.0.get_mut(blk as usize).ok_or(DevError)? = *buf;
        Ok(())
    }
    fn flush(&mut self) -> Result<(), DevError> {
        Ok(())
    }
}

fn put(
    st: &mut Store<MemDev>,
    owner: u32,
    name: &[u8],
    data: &[u8],
) -> Result<u64, nsos_store::Error> {
    st.put(
        owner,
        &Name::new(name).unwrap(),
        data.len(),
        None,
        |i, buf| {
            let s = i as usize * BLOCK;
            let e = data.len().min(s + BLOCK);
            buf.fill(0);
            buf[..e - s].copy_from_slice(&data[s..e]);
            Ok(())
        },
    )
}

/// Un almacén válido con tres objetos (uno de dos bloques).
fn base() -> MemDev {
    let (mut st, _) = Store::mount(MemDev(vec![[0; BLOCK]; BLOCKS]), true).unwrap();
    put(&mut st, 1, b"uno", b"hola").unwrap();
    put(&mut st, 2, b"dos", &[0xab; BLOCK + 100]).unwrap();
    put(&mut st, 1, b"uno", b"hola de nuevo").unwrap();
    st.into_dev()
}

/// Revisa que todo objeto montado esté dentro del disco y coincida con su hash.
fn check(st: &mut Store<MemDev>) {
    let entries: Vec<_> = st.entries().to_vec();
    for e in &entries {
        assert!(e.len as usize <= e.nblocks as usize * BLOCK);
        assert!(e.nblocks == 0 || (e.start as usize + e.nblocks as usize) <= BLOCKS);
        let mut data = Vec::new();
        let mut buf = [0u8; BLOCK];
        for i in 0..e.nblocks {
            st.read_block(e, i, &mut buf).unwrap();
            data.extend_from_slice(&buf);
        }
        data.truncate(e.len as usize);
        assert_eq!(sha256(&data), e.hash, "datos que no coinciden con su hash");
    }
}

fuzz_target!(|data: &[u8]| {
    thread_local!(static BASE: MemDev = base());
    let mut dev = BASE.with(|b| b.clone());
    // Cambios: (bloque, posición de 16 bits, byte), de a 4 bytes.
    let (edits, tail) = data.split_at(data.len() / 4 * 4);
    for c in edits.chunks(4) {
        let blk = c[0] as usize % BLOCKS;
        let off = u16::from_le_bytes([c[1], c[2]]) as usize % BLOCK;
        dev.0[blk][off] = c[3];
    }
    let Ok((mut st, _)) = Store::mount(dev, false) else {
        return;
    };
    check(&mut st);
    let seq = st.seq();
    if let Ok(v) = put(&mut st, 3, b"tres", tail) {
        assert!(st.seq() > seq);
        let (mut st2, _) = Store::mount(st.into_dev(), false).expect("se confirmó y no monta");
        assert_eq!(st2.get(3, &Name::new(b"tres").unwrap()).unwrap().version, v);
        check(&mut st2);
    }
});
