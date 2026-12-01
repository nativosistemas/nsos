//! Device tree del firmware: con cualquier blob, abrirlo y recorrerlo
//! entero (lo que hace `kernel/src/arch/aarch64/platform.rs`) no entra en
//! pánico ni se cuelga, y todo lo que devuelve está dentro del blob.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nsos_kcore::fdt::Fdt;

fn inside(blob: &[u8], s: &[u8]) -> bool {
    let (b, e) = (blob.as_ptr() as usize, blob.as_ptr() as usize + blob.len());
    let p = s.as_ptr() as usize;
    s.is_empty() || (b <= p && p + s.len() <= e)
}

fuzz_target!(|data: &[u8]| {
    let _ = Fdt::total_size(data);
    let Ok(fdt) = Fdt::new(data) else { return };
    for node in fdt.nodes() {
        let _ = node.parent_cells();
        let _ = node.own_cells();
        for (name, value) in node.props() {
            assert!(inside(data, name) && inside(data, value));
        }
        for i in 0..4 {
            let _ = node.reg_raw(i);
            let _ = node.reg(i);
        }
        let _ = node.is_compatible("arm,pl011");
    }
    let _ = fdt.root();
    let _ = fdt.find_compatible("pci-host-ecam-generic");
    let _ = fdt.find_path(b"/chosen");
});
