//! nsos: microkernel experimental en Rust.
//!
//! Secuencia de arranque: consola serie → validación de Limine → GDT/IDT →
//! memoria (marcos, tablas de páginas propias, heap) → APIC y timer →
//! scheduler. Ver `docs/arquitectura.md` y `docs/hoja-de-ruta.md`.

#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

extern crate alloc;

mod arch;
mod boot;
mod cell;
mod console;
mod iommu;
mod irq;
mod ktest;
mod mm;
mod pci;
mod quota;
mod random;
mod sched;
mod smp;
mod sync;
mod syscall;
mod terminal;
mod trap;
mod usercopy;
mod waitlist;

use arch::cpu;
use boot::limine::{self, MemKind};
use core::panic::PanicInfo;

/// Marca que los tests de humo buscan en la salida serie.
const BOOT_OK: &str = "nsos: arranque OK";
/// Frecuencia del timer del scheduler.
pub const TIMER_HZ: u32 = 100;

/// Punto de entrada que invoca Limine (ver `ENTRY` en el linker script).
#[no_mangle]
extern "C" fn kmain() -> ! {
    let t_start = arch::time::counter();
    console::init();
    kprintln!();
    kprintln!(
        "nsos {} (ABI v{})",
        env!("CARGO_PKG_VERSION"),
        nsos_abi::ABI_VERSION
    );

    if !limine::BASE_REVISION.is_supported() {
        panic!(
            "el bootloader no soporta la revisión base {} del protocolo Limine",
            limine::REQUESTED_BASE_REVISION
        );
    }
    if let Some(info) = limine::BOOTLOADER_INFO.response() {
        kprintln!("bootloader: {} {}", info.name(), info.version());
    }
    let cmdline = limine::CMDLINE.response().map(|c| c.as_str()).unwrap_or("");
    let has_flag = |f: &str| cmdline.split_whitespace().any(|a| a == f);
    kprintln!("cmdline: \"{}\"", cmdline);
    arch::configure(&has_flag);

    let hhdm = limine::HHDM.response().expect("falta la respuesta HHDM");
    mm::set_hhdm(hhdm.offset);
    let memmap = limine::MEMMAP.response().expect("falta el mapa de memoria");
    let exec = limine::EXECUTABLE_ADDRESS
        .response()
        .expect("falta la dirección del ejecutable");

    if has_flag("memmap") {
        for e in memmap.entries() {
            kprintln!(
                "  mem [{:#014x} - {:#014x}) {:>8} KiB {:?}",
                e.base,
                e.base + e.length,
                e.length / 1024,
                e.kind()
            );
        }
    }

    // CPU: segmentos, TSS e interrupciones (aún deshabilitadas).
    arch::init_cpu();
    #[cfg(target_arch = "x86_64")]
    kprintln!("cpu: GDT, TSS e IDT cargadas");
    #[cfg(target_arch = "aarch64")]
    kprintln!("cpu: vectores de excepción instalados (EL1)");

    // Dispositivos según el device tree (ARM64), y memoria.
    arch::discover(memmap);
    mm::init(memmap, exec);
    arch::init_devices();
    pci::init();
    iommu::init();
    let st = mm::pmm::stats();
    // De acá salen las cuotas de memoria de todas las cells.
    quota::init(st.free_frames as u64, mm::heap::size() as u64);
    kprintln!(
        "cuotas: {} marcos y {} KiB de heap del kernel para las cells; por cell {} KiB, por mensaje {} B, por canal {} B",
        quota::root().avail(),
        quota::root().kmem_avail() / 1024,
        cell::CELL_KMEM / 1024,
        cell::MSG_KMEM,
        cell::CHANNEL_KMEM
    );
    let reclaimable: u64 = memmap
        .entries()
        .filter(|e| e.kind() == MemKind::BootloaderReclaimable)
        .map(|e| e.length)
        .sum();
    kprintln!(
        "mm: {} MiB libres de {} MiB gestionados (+{} KiB del bootloader sin reclamar); tablas de páginas propias, W^X",
        st.free_frames * 4 / 1024,
        st.total_frames * 4 / 1024,
        reclaimable / 1024
    );
    let (_, heap_free) = mm::heap::usage();
    kprintln!("mm: heap del kernel de {} KiB", heap_free / 1024);
    let yn = |b| if b { "sí" } else { "no (la CPU no lo tiene)" };
    let [(n1, p1), (n2, p2)] = arch::paging::protections();
    kprintln!("mm: {} {}, {} {}", n1, yn(p1), n2, yn(p2));
    #[cfg(target_arch = "x86_64")]
    kprintln!(
        "mm: KPTI, PCID {}",
        if arch::kpti::pcid() {
            "sí"
        } else {
            "no (la CPU no lo tiene o se arrancó con `nopcid`)"
        }
    );

    // Interrupciones y scheduler.
    arch::time::init(TIMER_HZ);
    random::init(has_flag("sin-azar"));
    sched::init();
    // Desde acá la consola escribe por el búfer y su hilo (`console`).
    console::start();
    // Los demás núcleos (`nosmp`: solo este).
    smp::start(!has_flag("nosmp"));
    cpu::enable_interrupts();

    let boot_us = arch::time::counter_ns(arch::time::counter() - t_start) / 1000;
    kprintln!(
        "arranque del kernel: {}.{:03} ms (desde kmain)",
        boot_us / 1000,
        boot_us % 1000
    );
    kprintln!("bench: arranque_kernel_us = {}", boot_us);
    kprintln!("{}", BOOT_OK);

    if has_flag("test-wx-fault") {
        // Test negativo: escribir en .rodata debe producir #PF (W^X activo)
        // y un pánico controlado, nunca una escritura silenciosa.
        static RO: u64 = 0;
        // SAFETY: deliberadamente inválido; se espera el fallo de página.
        unsafe { (&RO as *const u64 as *mut u64).write_volatile(1) };
        kprintln!("ERROR: se pudo escribir en .rodata");
    }

    if has_flag("test-smap-fault") {
        // Test negativo: con SMAP (PAN en ARM64), que el kernel lea una
        // página de usuario directamente (sin `usercopy`) debe producir un
        // fallo de página y un pánico.
        kprintln!(
            "test-smap-fault: el kernel lee una página de usuario en {:#x}",
            ktest::USER_TEST_VADDR
        );
        // Mapear y leer sin interrupciones: en ARM64 la página está en una
        // mitad baja propia (`TTBR0_EL1`), y si el scheduler pasara a otro
        // hilo del kernel en el medio, al volver la mitad baja sería otra y
        // la lectura daría «no presente» en vez del fallo de PAN.
        let x = cpu::without_interrupts(|| {
            let v = ktest::map_user_test_page();
            // SAFETY: deliberadamente prohibido por SMAP; se espera el #PF.
            unsafe { (v as *const u64).read_volatile() }
        });
        kprintln!("ERROR: el kernel leyó memoria de usuario sin SMAP ({})", x);
        arch::qemu_exit(arch::QemuExit::Failure);
    }

    if has_flag("bench") {
        // Benchmarks: solo la cell `bench`, sin nada más compitiendo.
        let ok = ktest::run_bench();
        arch::qemu_exit(if ok {
            arch::QemuExit::Success
        } else {
            arch::QemuExit::Failure
        });
    }

    for (flag, origin) in [("migrar-origen", true), ("migrar-destino", false)] {
        if has_flag(flag) {
            // Una de las dos máquinas de la migración (las une virtio-net).
            let ok = ktest::run_migration(origin);
            arch::qemu_exit(if ok {
                arch::QemuExit::Success
            } else {
                arch::QemuExit::Failure
            });
        }
    }

    if let Some(mode) = cmdline
        .split_whitespace()
        .find_map(|a| a.strip_prefix("almacen="))
    {
        // Almacenamiento propio: driver virtio-blk, almacén y clientes
        // (ver docs/almacenamiento.md y tools/store-test.sh).
        let ok = ktest::run_store(mode);
        arch::qemu_exit(if ok {
            arch::QemuExit::Success
        } else {
            arch::QemuExit::Failure
        });
    }

    // La consola interactiva sola (`tools/terminal-test.py`): termina cuando
    // la cell `consola` termina, con éxito si salió con 0.
    if has_flag("test-consola") {
        sched::spawn("arranque", || {
            if let Err(e) = boot_console() {
                kprintln!("no arrancó la consola: {}", e);
            }
        });
        sched::wait_all();
        // Lo último que escribió la consola, antes de apagar.
        let t0 = arch::time::now_ns();
        while !terminal::done() && arch::time::now_ns() - t0 < 1_000_000_000 {
            crate::smp::idle();
        }
        let ok = cell::EXITS
            .lock()
            .iter()
            .any(|(n, s)| n == "consola" && *s == cell::ExitStatus::Exited(0));
        arch::qemu_exit(if ok {
            arch::QemuExit::Success
        } else {
            arch::QemuExit::Failure
        });
    }

    if has_flag("test-iommu") {
        let ok = ktest::run_iommu();
        arch::qemu_exit(if ok {
            arch::QemuExit::Success
        } else {
            arch::QemuExit::Failure
        });
    }

    if has_flag("test-exit") {
        let ok = ktest::run() & ktest::run_cells();
        kprintln!(
            "sched: {} cambios de contexto, {} handoffs, {} ticks",
            sched::switches(),
            sched::handoffs(),
            arch::time::ticks()
        );
        let mut line = alloc::string::String::from("sched: hilos del kernel:");
        for (name, ns) in sched::kernel_times() {
            line.push_str(&alloc::format!(" {} {} ms", name, ns / 1_000_000));
        }
        kprintln!("{}", line);
        arch::qemu_exit(if ok {
            arch::QemuExit::Success
        } else {
            arch::QemuExit::Failure
        });
    }

    // Demo: arrancar las cells de ejemplo, desde un hilo del kernel (este
    // contexto es el idle, que solo corre con la cola vacía: con cells que
    // giran, las últimas tardarían en arrancar).
    sched::spawn("arranque", || {
        if let Err(e) = boot_demo_cells() {
            kprintln!("no se pudieron arrancar las cells: {}", e);
        }
        if let Err(e) = boot_console() {
            kprintln!("no arrancó la consola: {}", e);
        }
    });

    // Este contexto es ahora el hilo idle.
    loop {
        crate::smp::idle();
    }
}

/// Busca un módulo de Limine cuyo path termina en `/name`.
pub fn module(name: &str) -> Option<&'static [u8]> {
    limine::MODULES
        .response()?
        .iter()
        .find(|m| m.path().rsplit('/').next() == Some(name))
        .map(|m| m.bytes())
}

/// Arranca la cell `consola` con la terminal: el teclado del puerto serie es
/// suyo.
pub fn boot_console() -> Result<(), &'static str> {
    let img = module("consola").ok_or("falta el módulo consola")?;
    let (user, kernel) = cell::channel_create(nsos_contract::protocols::terminal::ID);
    let cap = |e| nsos_kcore::cspace::Cap {
        object: cell::KObject::Channel(e),
        rights: cell::ENDPOINT_RIGHTS,
    };
    let mut caps = alloc::vec![cap(user)];
    // Con red, la consola recibe el canal de pedidos de `red` (slot 2) y,
    // si está el módulo, la imagen de la cell `ssh` (slot 3). Sin red no
    // hay slot 3: el comando `ssh` dice que no hay red antes de usarlo.
    if let Some(net) = boot_network()? {
        caps.push(cap(net));
        if module("ssh").is_some() {
            caps.push(image("ssh")?);
            // Con disco, la raíz del dueño 1 en el almacén (slot 4): ahí
            // guarda la consola las claves conocidas de los servidores SSH
            // (`known_hosts`, ver docs/ssh.md). Sin disco, o si el almacén
            // no arranca, la consola las tiene solo en memoria.
            let (theirs, mine) = cell::channel_create(nsos_contract::protocols::store_root::ID);
            match boot_store([b'S', 0, 1], alloc::vec![theirs]) {
                Ok(true) => caps.push(cap(mine)),
                Ok(false) => {}
                Err(e) => kprintln!("almacén: {}; la consola sigue sin él", e),
            }
        }
    }
    cell::spawn("consola", img, caps).map_err(|e| {
        kprintln!("cell::spawn: {:?}", e);
        "la consola no arrancó"
    })?;
    terminal::start(kernel);
    Ok(())
}

/// Placa de red virtio.
pub const VIRTIO_NET: (u16, u16) = (0x1AF4, 0x1000);
/// virtio-blk (PCI legacy, `1af4:1001`): el disco del almacén.
pub const VIRTIO_BLK: (u16, u16) = (0x1AF4, 0x1001);

/// Almacenamiento (docs/almacenamiento.md): si hay un disco virtio-blk,
/// arranca su driver (`virtblk`) y el almacén (`almacen`), con la
/// configuración `config` (`[modo, n, formatear]`) y las raíces `roots`
/// (los extremos del almacén; el primero es el dueño 1, el segundo el
/// 2). El búfer de datos es un solo objeto `Memory` con dos capacidades:
/// la del driver (con `CONTROL`, para DMA) y la del almacén (sin
/// `CONTROL`). Sin disco, `Ok(false)`.
pub fn boot_store(
    config: [u8; 3],
    roots: alloc::vec::Vec<alloc::sync::Arc<cell::Endpoint>>,
) -> Result<bool, &'static str> {
    use nsos_kcore::cspace::Cap;
    let Some(dev) = pci::find(VIRTIO_BLK.0, VIRTIO_BLK.1) else {
        return Ok(false);
    };
    let (base, len) = dev.io_bar(0).ok_or("virtio-blk sin BAR0 de E/S")?;
    dev.enable_io_and_dma();
    kprintln!("pci: virtio-blk en puertos {:#x}+{:#x}", base, len);
    let chan = |e| Cap {
        object: cell::KObject::Channel(e),
        rights: cell::ENDPOINT_RIGHTS,
    };
    let ports = Cap {
        object: cell::KObject::IoPorts(alloc::sync::Arc::new(cell::PortRange::Pio { base, len })),
        rights: cell::PORT_RIGHTS,
    };
    let ring = dev.dma_obj(5).ok_or("sin memoria contigua para DMA")?;
    let buf = dev.dma_obj(1).ok_or("sin memoria contigua para DMA")?;
    let mem = |m: &alloc::sync::Arc<cell::MemObj>, rights| Cap {
        object: cell::KObject::Memory(m.clone()),
        rights,
    };
    let config = cell::MemObj::from_bytes(&config).ok_or("sin memoria")?;
    let (drv_a, drv_b) = cell::channel_create(nsos_contract::protocols::block::ID);
    let module = |n| module(n).ok_or("falta un módulo del almacén");
    let mut blk_caps = alloc::vec![
        ports,
        mem(&ring, cell::DMA_RIGHTS),
        mem(&buf, cell::DMA_RIGHTS),
        chan(drv_a)
    ];
    blk_caps.extend(dev.irq_cap()); // slot 5, si la línea se pudo entregar
    cell::spawn("virtblk", module("virtblk")?, blk_caps).map_err(|_| "virtblk no arrancó")?;
    let mut caps = alloc::vec![
        chan(drv_b),
        mem(&buf, nsos_abi::Rights::READ | nsos_abi::Rights::WRITE),
        mem(&config, nsos_abi::Rights::READ)
    ];
    caps.extend(roots.into_iter().map(chan));
    cell::spawn("almacen", module("almacen")?, caps).map_err(|_| "almacen no arrancó")?;
    Ok(true)
}

/// Configuración de `red` (`nsos_abi::netcfg`): por DHCP (en la red de
/// usuario de QEMU: 10.0.2.15/24, puerta de enlace 10.0.2.2, DNS 10.0.2.3),
/// salvo lo que fije la línea de comandos (`ip=a.b.c.d/n[,puerta]`,
/// `dns=a.b.c.d`). Un valor mal escrito se avisa y no se usa. Ver
/// `docs/red.md`.
fn net_config() -> [u8; nsos_abi::netcfg::SIZE] {
    use nsos_abi::netcfg::{Arg, NetConfig};
    let cmdline = limine::CMDLINE.response().map(|c| c.as_str()).unwrap_or("");
    let mut cfg = NetConfig::default();
    for arg in cmdline.split_whitespace() {
        if cfg.parse_arg(arg) == Arg::Invalid {
            kprintln!("red: \"{}\" está mal escrito; no lo uso", arg);
        }
    }
    cfg.encode()
}

/// Si hay una placa de red, arranca su driver (`virtnet` para virtio-net, o
/// `genet` para la Ethernet de la Raspberry Pi 4; tramas crudas: flujo
/// `eth`) y la cell `red` (TCP/IP), y devuelve el extremo del cliente de su
/// canal de pedidos (`tcp`). Sin placa, `None`.
fn boot_network() -> Result<Option<alloc::sync::Arc<cell::Endpoint>>, &'static str> {
    use nsos_contract::protocols::{eth, tcp};
    use nsos_kcore::cspace::Cap;
    let virtio = pci::find(VIRTIO_NET.0, VIRTIO_NET.1);
    #[cfg(target_arch = "aarch64")]
    let genet = arch::platform::get().genet.filter(|_| virtio.is_none());
    #[cfg(not(target_arch = "aarch64"))]
    let genet: Option<()> = None;
    if virtio.is_none() && genet.is_none() {
        return Ok(None);
    }
    let chan = |e| Cap {
        object: cell::KObject::Channel(e),
        rights: cell::ENDPOINT_RIGHTS,
    };
    let (eth_drv, eth_red) = cell::channel_create(eth::ID);
    let (tcp_red, tcp_user) = cell::channel_create(tcp::ID);
    let report = |e: cell::SpawnError| {
        kprintln!("cell::spawn: {:?}", e);
        "la red no arrancó"
    };
    match (virtio, genet) {
        (Some(dev), _) => {
            let (base, len) = dev.io_bar(0).ok_or("virtio-net sin BAR0 de E/S")?;
            dev.enable_io_and_dma();
            let dma = |pages| {
                dev.dma_obj(pages)
                    .map(|m| Cap {
                        object: cell::KObject::Memory(m),
                        rights: cell::DMA_RIGHTS,
                    })
                    .ok_or("sin memoria contigua para DMA")
            };
            let ports = Cap {
                object: cell::KObject::IoPorts(alloc::sync::Arc::new(cell::PortRange::Pio {
                    base,
                    len,
                })),
                rights: cell::PORT_RIGHTS,
            };
            let virtnet = module("virtnet").ok_or("falta el módulo virtnet")?;
            let mut caps = alloc::vec![ports, dma(8)?, dma(5)?, chan(eth_drv)];
            caps.extend(dev.irq_cap()); // slot 5, si la línea se pudo entregar
            cell::spawn("virtnet", virtnet, caps).map_err(report)?;
        }
        #[cfg(target_arch = "aarch64")]
        (None, Some(g)) => {
            let caps = genet_caps(&g, chan(eth_drv))?;
            let genet = module("genet").ok_or("falta el módulo genet")?;
            cell::spawn("genet", genet, caps).map_err(report)?;
        }
        _ => unreachable!(),
    }
    let config = Cap {
        object: cell::KObject::Memory(
            cell::MemObj::from_bytes(&net_config()).ok_or("sin memoria")?,
        ),
        rights: nsos_abi::Rights::READ,
    };
    let red = module("red").ok_or("falta el módulo red")?;
    cell::spawn(
        "red",
        red,
        alloc::vec![chan(eth_red), chan(tcp_red), config],
    )
    .map_err(report)?;
    Ok(Some(tcp_user))
}

/// Las capacidades de la cell `genet` (ver `cells/genet`): 1 sus registros
/// (MMIO, con la guardia del DMA), 2 su memoria de DMA (sin caché), 3 el
/// canal `eth`, 4 su configuración y 5 su interrupción, si se pudo
/// entregar.
///
/// La Pi 4 no tiene IOMMU para la GENET: el kernel la confina con la
/// guardia (`nsos_kcore::dmaguard`), que solo deja apuntar los descriptores
/// a esta memoria. La memoria no se libera nunca, aunque la cell muera: el
/// dispositivo podría seguir escribiendo en ella.
#[cfg(target_arch = "aarch64")]
fn genet_caps(
    g: &nsos_kcore::platform::Genet,
    eth: cell::KCap,
) -> Result<alloc::vec::Vec<cell::KCap>, &'static str> {
    use nsos_kcore::cspace::Cap;
    use nsos_kcore::platform::PhyMode as DtMode;
    // El tramo extra cubre lo que el DMA alcanza desde el último buffer
    // (`dmaguard::DMA_REACH`).
    let pages = nsos_genet::DMA_LEN.div_ceil(nsos_kcore::paging::PAGE_SIZE as usize) + 1;
    let dma = cell::MemObj::new_uncached(pages, quota::root())
        .ok_or("sin memoria para el DMA de la GENET")?;
    if dma.phys + dma.size() > nsos_genet::DMA_LIMIT {
        return Err("la memoria de DMA quedó fuera del alcance de la GENET");
    }
    core::mem::forget(dma.clone());
    let len = g.regs.len.min(0x1_0000);
    let regs = cell::PortRange::Mmio {
        virt: mm::map_mmio(g.regs.base, len),
        len,
        dma: Some((dma.phys, dma.size())),
    };
    let config = nsos_genet::Config {
        mac: g.mac,
        phy_addr: g.phy_addr,
        phy_mode: g.phy_mode.map(|m| match m {
            DtMode::Rgmii => nsos_genet::PhyMode::Rgmii,
            DtMode::RgmiiId => nsos_genet::PhyMode::RgmiiId,
            DtMode::RgmiiRxid => nsos_genet::PhyMode::RgmiiRxid,
            DtMode::RgmiiTxid => nsos_genet::PhyMode::RgmiiTxid,
        }),
    };
    let config = cell::MemObj::from_bytes(&config.encode()).ok_or("sin memoria")?;
    let mut caps = alloc::vec![
        Cap {
            object: cell::KObject::IoPorts(alloc::sync::Arc::new(regs)),
            rights: cell::PORT_RIGHTS,
        },
        Cap {
            object: cell::KObject::Memory(dma),
            rights: cell::DMA_RIGHTS,
        },
        eth,
        Cap {
            object: cell::KObject::Memory(config),
            rights: nsos_abi::Rights::READ,
        },
    ];
    match g.irq.and_then(irq::claim) {
        Some(line) => caps.push(Cap {
            object: cell::KObject::Irq(line),
            rights: cell::IRQ_RIGHTS,
        }),
        None => kprintln!("genet: sin interrupción; el driver consulta la placa cada tanto"),
    }
    Ok(caps)
}

/// Arranca `ping` y `pong` conectados por un canal, y la cell `intruso`.
pub fn boot_demo_cells() -> Result<(), &'static str> {
    use nsos_kcore::cspace::Cap;
    let (a, b) = cell::channel_create(nsos_contract::protocols::echo::ID);
    let cap = |e| Cap {
        object: cell::KObject::Channel(e),
        rights: cell::ENDPOINT_RIGHTS,
    };
    let pong = module("pong").ok_or("falta el módulo pong")?;
    let ping = module("ping").ok_or("falta el módulo ping")?;
    let intruso = module("intruso").ok_or("falta el módulo intruso")?;
    let report = |e: cell::SpawnError| {
        kprintln!("cell::spawn: {:?}", e);
        "una cell no arrancó"
    };
    cell::spawn("pong", pong, alloc::vec![cap(b)]).map_err(report)?;
    cell::spawn("ping", ping, alloc::vec![cap(a)]).map_err(report)?;
    cell::spawn("intruso", intruso, alloc::vec![]).map_err(report)?;
    let caos = module("caos").ok_or("falta el módulo caos")?;
    cell::spawn("caos", caos, alloc::vec![]).map_err(report)?;
    let espera = module("espera").ok_or("falta el módulo espera")?;
    cell::spawn("espera", espera, alloc::vec![]).map_err(report)?;
    let desmapeo = module("desmapeo").ok_or("falta el módulo desmapeo")?;
    cell::spawn("desmapeo", desmapeo, alloc::vec![]).map_err(report)?;
    let sellada = module("sellada").ok_or("falta el módulo sellada")?;
    // `sellada` usa una sola página de memoria y `reloj` ninguna: con la
    // cuota chica, la demo sigue entrando en la memoria del kernel de la
    // máquina de 256 MiB arrancada por UEFI (16 MiB para las cells; con
    // `reloj` y `sellada` en la cuota de arranque, `hola` no arrancaba).
    cell::spawn_with_quota("sellada", sellada, alloc::vec![], SMALL_QUOTA).map_err(report)?;
    let reloj = module("reloj").ok_or("falta el módulo reloj")?;
    cell::spawn_with_quota("reloj", reloj, alloc::vec![cell::clock_cap()], SMALL_QUOTA)
        .map_err(report)?;
    let glotona = module("glotona").ok_or("falta el módulo glotona")?;
    cell::spawn_with_quota("glotona", glotona, alloc::vec![], GLOTONA_QUOTA).map_err(report)?;
    // Reservas de CPU: `puntual` con reserva y varias `acaparadora` sin
    // reserva que giran a la vez.
    let acaparadora = module("acaparadora").ok_or("falta el módulo acaparadora")?;
    for _ in 0..ACAPARADORAS {
        cell::spawn_with_quota("acaparadora", acaparadora, alloc::vec![], SMALL_QUOTA)
            .map_err(report)?;
    }
    let puntual = module("puntual").ok_or("falta el módulo puntual")?;
    // `puntual` mide huecos de 200 µs: necesita el reloj fino.
    let clock = alloc::vec![cell::clock_cap()];
    cell::spawn_with_reserve("puntual", puntual, clock, SMALL_QUOTA, PUNTUAL_CPU)
        .map_err(report)?;
    let parlanchina = module("parlanchina").ok_or("falta el módulo parlanchina")?;
    cell::spawn_with_quota("parlanchina", parlanchina, alloc::vec![], SMALL_QUOTA)
        .map_err(report)?;
    let charlatana = module("charlatana").ok_or("falta el módulo charlatana")?;
    cell::spawn_with_quota("charlatana", charlatana, alloc::vec![], CHARLATANA_QUOTA)
        .map_err(report)?;
    boot_supervisor(report)?;
    boot_virtio_console(report)
}

/// Capacidad a la imagen del módulo `name` (para que una cell cree otras).
pub fn image(name: &str) -> Result<cell::KCap, &'static str> {
    let bytes = module(name).ok_or("falta un módulo de cell")?;
    Ok(nsos_kcore::cspace::Cap {
        object: cell::KObject::Image(alloc::sync::Arc::new(cell::Image {
            name: alloc::string::String::from(name),
            bytes,
        })),
        rights: cell::IMAGE_RIGHTS,
    })
}

/// Reserva de CPU de `puntual` (unidades de `quota::CPU_UNITS` por segundo).
pub const PUNTUAL_CPU: u64 = 40;

/// Cuota de las cells de prueba que casi no usan memoria (2 MiB, 256 KiB de
/// memoria del kernel). Con la cuota de arranque entera, todas las cells de
/// la demo juntas no entran en la memoria del kernel de una máquina de
/// 256 MiB arrancada por UEFI: `init` arrancaba solo si alguna ya había
/// terminado.
const SMALL_QUOTA: u64 = 512;

/// Cuántas `acaparadora` giran a la vez que `puntual`.
const ACAPARADORAS: usize = 6;

/// Cuota de `glotona` (4 MiB): la prueba negativa de las cuotas.
pub const GLOTONA_QUOTA: u64 = 1024;

/// Cuota de `charlatana` (4 MiB, 512 KiB de memoria del kernel): la prueba
/// negativa de la cuota de memoria del kernel.
pub const CHARLATANA_QUOTA: u64 = 1024;

/// Reserva de CPU de `init` (el supervisor tiene que poder reaccionar).
const INIT_CPU: u64 = 10;

/// Cuota de `init` (32 MiB): de ella salen las de las cells que crea.
const INIT_QUOTA: u64 = 8192;

/// Arranca `init`, el supervisor, con las imágenes de las cells que vigila.
fn boot_supervisor(report: impl Fn(cell::SpawnError) -> &'static str) -> Result<(), &'static str> {
    let init = module("init").ok_or("falta el módulo init")?;
    let caps = alloc::vec![
        image("fragil")?,
        image("dormilona")?,
        image("contador-v1")?,
        image("contador-v2")?,
        image("cliente")?,
        image("contador-roto")?,
    ];
    cell::spawn_with_reserve("init", init, caps, INIT_QUOTA, INIT_CPU).map_err(report)?;
    Ok(())
}

/// virtio-console (PCI legacy, `1af4:1003`).
pub const VIRTIO_CONSOLE: (u16, u16) = (0x1AF4, 0x1003);

/// ¿Hay una consola virtio (y por lo tanto arrancó `virtcon`)?
pub fn virtio_console_present() -> bool {
    pci::find(VIRTIO_CONSOLE.0, VIRTIO_CONSOLE.1).is_some()
}

/// Si hay una consola virtio, arranca su driver (`virtcon`) en user-space
/// y una cell cliente (`hola`) conectada a él por un canal. El kernel solo
/// descubre el dispositivo y entrega sus recursos como capacidades.
fn boot_virtio_console(
    report: impl Fn(cell::SpawnError) -> &'static str,
) -> Result<(), &'static str> {
    use nsos_kcore::cspace::Cap;
    let Some(dev) = pci::find(VIRTIO_CONSOLE.0, VIRTIO_CONSOLE.1) else {
        kprintln!("pci: no hay virtio-console; no arranco virtcon");
        return Ok(());
    };
    let (base, len) = dev.io_bar(0).ok_or("virtio-console sin BAR0 de E/S")?;
    dev.enable_io_and_dma();
    kprintln!(
        "pci: virtio-console en {:02x}:{:02x}.{} (puertos {:#x}+{:#x})",
        dev.bus,
        dev.dev,
        dev.func,
        base,
        len
    );
    let ports = Cap {
        object: cell::KObject::IoPorts(alloc::sync::Arc::new(cell::PortRange::Pio { base, len })),
        rights: cell::PORT_RIGHTS,
    };
    let dma = |pages| {
        dev.dma_obj(pages)
            .map(|m| Cap {
                object: cell::KObject::Memory(m),
                rights: cell::DMA_RIGHTS,
            })
            .ok_or("sin memoria contigua para DMA")
    };
    let ring = dma(8)?;
    let buf = dma(1)?;
    let (a, b) = cell::channel_create(nsos_contract::protocols::console::ID);
    let chan = |e| Cap {
        object: cell::KObject::Channel(e),
        rights: cell::ENDPOINT_RIGHTS,
    };
    let virtcon = module("virtcon").ok_or("falta el módulo virtcon")?;
    let hola = module("hola").ok_or("falta el módulo hola")?;
    let mut caps = alloc::vec![ports, ring, buf, chan(a)];
    caps.extend(dev.irq_cap()); // slot 5, si la línea se pudo entregar
    cell::spawn("virtcon", virtcon, caps).map_err(&report)?;
    cell::spawn("hola", hola, alloc::vec![chan(b)]).map_err(&report)?;
    Ok(())
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    cpu::disable_interrupts();
    console::_print_panic(format_args!("\n*** PANIC del kernel: {}\n", info));
    // En QEMU con isa-debug-exit esto termina la VM con código de fallo; en
    // otro entorno simplemente detiene la CPU.
    arch::qemu_exit(arch::QemuExit::Failure)
}
