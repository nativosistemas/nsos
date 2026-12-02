//! Tablas ACPI del firmware (`kcore::acpi`): RSDP, RSDT/XSDT y DMAR. Con
//! cualquier entrada, nada entra en pánico ni se cuelga; una tabla aceptada
//! tiene exactamente el largo de su cabecera, y la DMAR no pasa de los
//! límites de unidades y dispositivos.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nsos_kcore::acpi::{self, HEADER_LEN, MAX_ENDPOINTS, MAX_UNITS};

fuzz_target!(|data: &[u8]| {
    let _ = acpi::rsdp(data);
    let Some(t) = acpi::table(data) else { return };
    assert_eq!(Some(t.data.len()), acpi::table_len(data));
    assert!(t.data.len() >= HEADER_LEN && t.data.len() <= data.len());
    for wide in [false, true] {
        let n = acpi::entries(&t, wide).count();
        assert!(n <= (t.data.len() - HEADER_LEN) / 4);
    }
    // La DMAR se mira aunque la firma diga otra cosa.
    let t = acpi::Table {
        sig: *b"DMAR",
        data: t.data,
    };
    if let Some(d) = acpi::dmar(&t) {
        assert!(d.units.len() <= MAX_UNITS);
        for u in &d.units {
            assert!(u.endpoints.len() <= MAX_ENDPOINTS);
            for e in &u.endpoints {
                assert!(e.dev < 32 && e.func < 8);
                // El kernel solo usa el segmento 0.
                assert!(u.segment != 0 || d.unit_for(e.bus, e.dev, e.func).is_some());
            }
        }
    }
});
