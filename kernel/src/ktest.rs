//! Tests que corren dentro del kernel, en QEMU, al arrancar con `test-exit`.
//!
//! Complementan los tests del host: aquí se prueba lo que depende del
//! hardware (paginación, interrupciones, cambio de contexto).

use crate::arch::paging::{flags, PageSize};
use crate::arch::{cpu, time};
use crate::mm::{self, phys_to_virt, pmm};
use crate::{kprint, kprintln, sched, trap};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use nsos_contract::protocols;

type Test = (&'static str, fn() -> Result<(), &'static str>);

const TESTS: &[Test] = &[
    ("heap: Vec, Box y String", heap_basic),
    ("marcos: reservar y liberar", frames),
    ("paginación: mapear, traducir y desmapear", paging),
    ("paginación: W^X en el kernel", kernel_wx),
    #[cfg(target_arch = "x86_64")]
    (
        "paginación: KPTI (las tablas de usuario no ven el kernel)",
        kpti,
    ),
    ("excepciones: un breakpoint vuelve", breakpoint),
    ("timer: llegan ticks", timer_ticks),
    ("scheduler: apropiación entre 4 hilos", preemption),
    ("scheduler: yield alterna hilos", yield_alternates),
    ("scheduler: 50 hilos terminan y se liberan", many_threads),
    (
        "smp: los hilos corren también en otros núcleos",
        smp_threads,
    ),
    (
        "smp: un hilo despertado corre enseguida en un núcleo libre",
        wake_ipi,
    ),
    (
        "smp: un hilo sin el lock grande no lo retoma al volver de una interrupción",
        unlocked_stays_free,
    ),
    (
        "mmio: accesos alineados y la guardia del DMA de la GENET",
        mmio_guard,
    ),
    ("ipc: extremo en su propia cola se libera", ipc_self_loop),
    ("ipc: ciclo de dos canales se libera", ipc_two_cycle),
    ("ipc: extremo alcanzable no se libera", ipc_reachable_kept),
    (
        "cuotas: la reserva de CPU al repartir y al morir",
        cpu_reserve_moves,
    ),
    (
        "cuotas: las listas de espera se cobran y se devuelven",
        waitlist_charged,
    ),
    (
        "azar: números distintos, o ninguno sin fuentes",
        random_numbers,
    ),
];

/// Cada registro en una lista de espera le cobra `WAITER_KMEM` a la memoria
/// del kernel de quien espera, una sola vez por hilo y por lista; se le
/// devuelve al despertar, al morir el objeto o, si la cell ya murió, a su
/// supervisor. Sin lugar en la cuota, el registro no entra. Y lo que ocupa
/// la lista en el heap no pasa de lo cobrado.
fn waitlist_charged() -> Result<(), &'static str> {
    use crate::waitlist::{WaitList, WAITER_KMEM};
    use nsos_abi::Error;
    let root = crate::quota::root();
    let before = root.kmem_avail();
    // Una cuota de un marco: 512 bytes de memoria del kernel.
    let a = root.split(1, 0).map_err(|_| "split")?;
    let fits = a.kmem_avail() / WAITER_KMEM;
    check(fits >= 1, "no entra ni un registro en un marco de cuota")?;
    let mut l = WaitList::new();
    for t in 0..fits {
        l.add(1000 + t, Some(a.clone())).map_err(|_| "no entró")?;
    }
    check(
        a.kmem_avail() == 512 - fits * WAITER_KMEM,
        "no cobró cada registro",
    )?;
    l.add(1000, Some(a.clone())).map_err(|_| "repetido")?;
    check(
        a.kmem_avail() == 512 - fits * WAITER_KMEM && l.len() == fits as usize,
        "un hilo ya anotado se cobró o se anotó dos veces",
    )?;
    check(
        l.add(1000 + fits, Some(a.clone())) == Err(Error::NoMemory) && l.len() == fits as usize,
        "se pasó de la cuota",
    )?;
    let ws = l.take();
    check(
        a.kmem_avail() == 512 - fits * WAITER_KMEM,
        "devolvió antes de soltar",
    )?;
    drop(ws);
    check(a.kmem_avail() == 512, "despertar no devolvió")?;
    // Un registro que queda en el objeto después de que la cell murió se
    // le devuelve al supervisor cuando el objeto muere.
    let mut l = WaitList::new();
    l.add(7, Some(a.clone())).map_err(|_| "no entró")?;
    a.close();
    check(
        root.kmem_avail() == before - WAITER_KMEM,
        "el supervisor no heredó el registro",
    )?;
    drop(l);
    check(root.kmem_avail() == before, "morir el objeto no devolvió")?;
    // El heap: con muchos registros, lo reservado (capacidad del `Vec`) no
    // pasa de lo cobrado. Con la cuenta raíz.
    let mut l = WaitList::new();
    let n = 1000u64;
    for t in 0..n {
        l.add(t, Some(root.clone())).map_err(|_| "no entró")?;
        check(
            (l.capacity() * core::mem::size_of::<crate::waitlist::Waiter>()) as u64
                <= (t + 1) * WAITER_KMEM,
            "la lista ocupa más de lo cobrado",
        )?;
    }
    drop(l);
    check(root.kmem_avail() == before, "no volvió todo")
}

/// Una capacidad de registros MMIO (como la de la GENET) solo deja hacer
/// accesos alineados dentro de la región, y la guardia rechaza que un
/// descriptor apunte fuera de la ventana de DMA (también con una escritura
/// parcial). La "placa" es un marco de RAM del kernel: solo importa el
/// camino de la syscall.
fn mmio_guard() -> Result<(), &'static str> {
    use crate::cell::{MemObj, PortRange};
    use crate::syscall::range_access;
    use nsos_abi::Error;
    let regs = MemObj::new(8, crate::quota::root()).ok_or("sin memoria")?;
    let virt = mm::phys_to_virt(regs.phys);
    let (win, size) = (0x3000_0000u64, 25 * 4096u64);
    let r = PortRange::Mmio {
        virt,
        len: 0x8000,
        dma: Some((win, size)),
    };
    let read = |off| range_access(&r, off, 4, None);
    check(
        range_access(&r, 0x808, 4, Some(0x1234)) == Ok(0),
        "escritura común",
    )?;
    check(read(0x808) == Ok(0x1234), "no se leyó lo escrito")?;
    check(
        range_access(&r, 0x80a, 4, None) == Err(Error::InvalidArgs),
        "aceptó un acceso desalineado",
    )?;
    check(
        range_access(&r, 0x7ffc, 8, None) == Err(Error::InvalidArgs)
            && read(0x8000) == Err(Error::InvalidArgs),
        "aceptó un acceso fuera de la región",
    )?;
    // `ADDR_LO` del descriptor 3 de recepción.
    let addr = 0x2000 + 3 * 12 + 4;
    check(
        range_access(&r, addr, 4, Some(win + 4096)) == Ok(0) && read(addr) == Ok(win + 4096),
        "rechazó un buffer de la ventana",
    )?;
    for (width, v) in [(4, 0x1000u64), (4, win + size - 4095), (2, 0x1000)] {
        check(
            range_access(&r, addr, width, Some(v)) == Err(Error::AccessDenied),
            "dejó apuntar un descriptor fuera de la ventana",
        )?;
    }
    check(
        read(addr) == Ok(win + 4096),
        "una escritura rechazada cambió el registro",
    )?;
    check(
        range_access(&r, addr + 4, 4, Some(1)) == Err(Error::AccessDenied),
        "aceptó la parte alta de una dirección",
    )?;
    check(
        range_access(&r, 0x3010, 4, Some(0xffff)) == Err(Error::AccessDenied),
        "aceptó un buffer de cola más grande",
    )?;
    // Sin guardia (otro dispositivo), la misma escritura pasa.
    let free = PortRange::Mmio {
        virt,
        len: 0x8000,
        dma: None,
    };
    check(
        range_access(&free, addr, 4, Some(0x1000)) == Ok(0),
        "sin guardia, rechazó",
    )
}

/// Con fuentes, el generador está instanciado y dos pedidos dan bytes
/// distintos; con `sin-azar`, no está instanciado y no da nada (ni toca la
/// salida).
fn random_numbers() -> Result<(), &'static str> {
    let (mut a, mut b) = ([0u8; 32], [0u8; 32]);
    if crate::random::off() {
        check(!crate::random::ready(), "instanciado sin fuentes")?;
        check(
            crate::random::fill(&mut a) == Err(nsos_abi::Error::Unsupported) && a == [0; 32],
            "dio números sin fuentes",
        )
    } else {
        check(crate::random::ready(), "sin entropía (¿faltan fuentes?)")?;
        crate::random::fill(&mut a).map_err(|_| "fill falló")?;
        crate::random::fill(&mut b).map_err(|_| "fill falló")?;
        check(a != b && a != [0; 32], "dos pedidos iguales")
    }
}

/// Ejecuta todos los tests. Devuelve `true` si pasaron todos.
pub fn run() -> bool {
    kprintln!("ktest: {} tests", TESTS.len());
    let mut failed = 0;
    for (name, t) in TESTS {
        kprint!("  {} ... ", name);
        match t() {
            Ok(()) => kprintln!("ok"),
            Err(e) => {
                kprintln!("FALLO: {}", e);
                failed += 1;
            }
        }
    }
    kprintln!("ktest: {} ok, {} fallos", TESTS.len() - failed, failed);
    failed == 0
}

fn check(cond: bool, msg: &'static str) -> Result<(), &'static str> {
    if cond {
        Ok(())
    } else {
        Err(msg)
    }
}

/// La reserva de CPU pasa de una cuenta a otra con `split` y `close`, y el
/// scheduler la ve igual: `cpu_in_reserve` no toma el lock de una cuenta
/// sin reserva, así que la copia que lee tiene que seguir a la cuenta (en
/// las compilaciones de prueba, cada vez que sí toma el lock lo comprueba).
fn cpu_reserve_moves() -> Result<(), &'static str> {
    use crate::quota::{self, PERIOD_NS};
    let root = quota::root();
    let total = root.cpu_reserve();
    let now = time::now_ns();
    let a = root.split(0, 20).map_err(|_| "split")?;
    let b = a.split(0, 5).map_err(|_| "split")?;
    check(
        a.cpu_in_reserve(now) && b.cpu_in_reserve(now),
        "sin reserva al repartir",
    )?;
    let c = a.split(0, 15).map_err(|_| "split")?;
    check(
        !a.cpu_in_reserve(now),
        "repartió toda su reserva y todavía tiene",
    )?;
    let t1 = time::now_ns();
    b.close();
    let t2 = time::now_ns();
    check(a.cpu_reserve() == 5, "no volvió la reserva de la hija")?;
    // Lo que vuelve cuenta desde el período siguiente (si `close` cayó justo
    // en un cambio de período, no se puede saber en cuál contó).
    if t1 / PERIOD_NS == t2 / PERIOD_NS {
        check(
            !a.cpu_in_reserve(t2),
            "la reserva que volvió cuenta en este período",
        )?;
    }
    check(
        a.cpu_in_reserve(t2 + PERIOD_NS),
        "la reserva que volvió no cuenta en el período siguiente",
    )?;
    check(
        !b.cpu_in_reserve(t2 + PERIOD_NS),
        "una cuenta muerta tiene reserva",
    )?;
    c.close();
    a.close();
    // Una cuenta que todavía no corrió en este período tampoco empieza el
    // período con la reserva que le acaba de volver.
    let d = root.split(0, 20).map_err(|_| "split")?;
    let e = d.split(0, 5).map_err(|_| "split")?;
    let t1 = time::now_ns();
    e.close();
    let t2 = time::now_ns();
    if t1 / PERIOD_NS == t2 / PERIOD_NS {
        check(
            d.cpu_left_ns(t2) == 15 * quota::CPU_UNIT_NS,
            "la reserva que volvió se suma a lo que queda del período",
        )?;
    }
    d.close();
    check(root.cpu_reserve() == total, "la reserva no volvió entera")
}

fn heap_basic() -> Result<(), &'static str> {
    let (used0, _) = mm::heap::usage();
    {
        let v: Vec<u64> = (0..10_000).collect();
        check(v.iter().sum::<u64>() == 49_995_000, "suma incorrecta")?;
        let b = Box::new([7u8; 4096]);
        check(b.iter().all(|&x| x == 7), "Box corrupto")?;
        let mut s = String::new();
        for i in 0..100 {
            s += alloc::format!("{i},").as_str();
        }
        check(s.starts_with("0,1,2,"), "String incorrecto")?;
    }
    let (used1, _) = mm::heap::usage();
    check(used1 == used0, "fuga de memoria en el heap")
}

fn frames() -> Result<(), &'static str> {
    let before = pmm::stats().free_frames;
    let mut got = Vec::new();
    for _ in 0..32 {
        got.push(pmm::alloc_frame().ok_or("sin marcos")?);
    }
    let mut sorted = got.clone();
    sorted.sort();
    sorted.dedup();
    check(sorted.len() == 32, "marcos repetidos")?;
    check(
        got.iter().all(|&p| p % 4096 == 0 && p != 0),
        "marco mal alineado o nulo",
    )?;
    // Puestos a cero.
    // SAFETY: el marco es nuestro y está en el HHDM.
    let zeroed = unsafe { core::slice::from_raw_parts(phys_to_virt(got[0]) as *const u64, 512) };
    check(zeroed.iter().all(|&w| w == 0), "marco no puesto a cero")?;
    for p in got {
        pmm::free_frame(p);
    }
    check(
        pmm::stats().free_frames == before,
        "no se recuperaron los marcos",
    )
}

const TEST_VADDR: u64 = 0xffff_a000_0000_0000;

/// Para el test negativo de SMAP/PAN: mapea una página *de usuario* (bit
/// USER) en la mitad baja activa y devuelve su dirección.
pub fn map_user_test_page() -> u64 {
    const USER_VADDR: u64 = USER_TEST_VADDR;
    let phys = pmm::alloc_frame().expect("sin marcos");
    let mut alloc = pmm::alloc_frame;
    let f = flags::USER | flags::NO_EXECUTE;
    let mut g = mm::KERNEL_SPACE.lock();
    let kernel = g.as_mut().expect("mm sin inicializar");
    if cfg!(target_arch = "x86_64") {
        // La mitad baja del espacio del kernel es la activa.
        kernel
            .map(USER_VADDR, phys, PageSize::Size4K, f, &mut alloc)
            .expect("map falló");
    } else {
        // La mitad baja tiene su propia raíz: un espacio de cell de prueba
        // (que se pierde: el test termina en pánico).
        let mut user = crate::arch::paging::AddressSpace::new_user(kernel, &mut alloc, &mut |_| {})
            .expect("sin marcos");
        user.map(USER_VADDR, phys, PageSize::Size4K, f, &mut alloc)
            .expect("map falló");
        // SAFETY: el espacio nuevo es una mitad baja válida; el kernel no
        // depende de la mitad baja.
        unsafe { crate::arch::paging::switch_to(user.root()) };
        // `user` no libera sus tablas al salir de alcance: quedan en uso.
    }
    USER_VADDR
}

/// Dirección de la página de usuario de `test-smap-fault`.
pub const USER_TEST_VADDR: u64 = 0x7000_0000;

/// KPTI: un espacio de cell nuevo. Con su raíz de usuario se ve su página
/// igual que con la del kernel, y del kernel solo los stubs de entrada (sin
/// USER): ni el HHDM, ni el heap, ni el resto del texto, ni las pilas.
#[cfg(target_arch = "x86_64")]
fn kpti() -> Result<(), &'static str> {
    use crate::arch::paging::AddressSpace;
    const USER_VA: u64 = 0x4000_0000;
    let mut alloc = pmm::alloc_frame;
    let mut space = {
        let g = mm::KERNEL_SPACE.lock();
        AddressSpace::new_user(
            g.as_ref().ok_or("mm sin inicializar")?,
            &mut alloc,
            &mut |_| {},
        )
        .ok_or("sin marcos")?
    };
    let phys = pmm::alloc_frame().ok_or("sin marcos")?;
    let f = flags::USER | flags::WRITABLE | flags::NO_EXECUTE;
    space
        .map(USER_VA, phys, PageSize::Size4K, f, &mut alloc)
        .map_err(|_| "map falló")?;
    let r = (|| {
        check(space.user_root() != 0, "sin raíz de usuario")?;
        check(
            space.translate_user(USER_VA).map(|(p, _)| p) == Some(phys),
            "la raíz de usuario no ve la página de la cell",
        )?;
        let heap = Box::new(0u64);
        let hidden = [
            (phys_to_virt(phys), "el HHDM"),
            (&*heap as *const u64 as u64, "el heap"),
            (kpti as *const () as u64, "el texto del kernel"),
            (&heap as *const _ as u64, "la pila de kernel"),
        ];
        for (va, what) in hidden {
            check(
                space.translate(va).is_some(),
                "la raíz del kernel no ve el kernel",
            )?;
            if space.translate_user(va).is_some() {
                kprint!("[{} visible] ", what);
                return Err("la raíz de usuario ve el kernel");
            }
        }
        for (start, _, _) in crate::arch::kpti::shared_ranges() {
            let (_, fl) = space
                .translate_user(start)
                .ok_or("faltan los stubs de entrada")?;
            check(fl & flags::USER == 0, "los stubs de entrada tienen USER")?;
        }
        Ok(())
    })();
    space.destroy_user(&mut |p| pmm::free_frame(p));
    pmm::free_frame(phys);
    r
}

fn paging() -> Result<(), &'static str> {
    let phys = pmm::alloc_frame().ok_or("sin marcos")?;
    {
        let mut g = mm::KERNEL_SPACE.lock();
        let space = g.as_mut().ok_or("mm sin inicializar")?;
        let mut alloc = pmm::alloc_frame;
        space
            .map(
                TEST_VADDR,
                phys,
                PageSize::Size4K,
                flags::WRITABLE | flags::NO_EXECUTE,
                &mut alloc,
            )
            .map_err(|_| "map falló")?;
        check(
            space.translate(TEST_VADDR + 0x123) == Some(phys + 0x123),
            "translate incorrecto",
        )?;
        check(
            space
                .map(TEST_VADDR, phys, PageSize::Size4K, 0, &mut alloc)
                .is_err(),
            "permitió mapear dos veces",
        )?;
    }
    // Escribir por la dirección nueva y leer por el alias del HHDM.
    // SAFETY: TEST_VADDR acaba de mapearse RW sobre un marco nuestro.
    unsafe { (TEST_VADDR as *mut u64).write_volatile(0xC0FFEE) };
    // SAFETY: mismo marco, alias en el HHDM.
    let v = unsafe { (phys_to_virt(phys) as *const u64).read_volatile() };
    check(v == 0xC0FFEE, "los alias no coinciden")?;
    let mut g = mm::KERNEL_SPACE.lock();
    let space = g.as_mut().ok_or("mm sin inicializar")?;
    check(space.unmap(TEST_VADDR) == Some(phys), "unmap incorrecto")?;
    check(space.translate(TEST_VADDR).is_none(), "sigue mapeado")?;
    drop(g);
    pmm::free_frame(phys);
    Ok(())
}

/// Permisos efectivos de una dirección en el espacio del kernel, como los
/// ve la MMU (en ARM64, a través del codec verificado con Kani).
fn leaf_flags(virt: u64) -> Option<u64> {
    let g = mm::KERNEL_SPACE.lock();
    g.as_ref()?.translate_with_flags(virt).map(|(_, f)| f)
}

fn kernel_wx() -> Result<(), &'static str> {
    static DATA: AtomicU64 = AtomicU64::new(0);
    static RODATA: [u8; 4] = *b"nsos";
    let text = leaf_flags(kernel_wx as *const () as u64).ok_or("text sin mapear")?;
    let ro = leaf_flags(RODATA.as_ptr() as u64).ok_or("rodata sin mapear")?;
    let data = leaf_flags(&DATA as *const _ as u64).ok_or("data sin mapear")?;
    let boxed = Box::new(0u8);
    let heap = leaf_flags(&*boxed as *const u8 as u64).ok_or("heap sin mapear")?;
    let w = |e: u64| e & flags::WRITABLE != 0;
    let x = |e: u64| e & flags::NO_EXECUTE == 0;
    check(x(text) && !w(text), "text debería ser R-X")?;
    check(!x(ro) && !w(ro), "rodata debería ser R--")?;
    check(!x(data) && w(data), "data debería ser RW-")?;
    check(!x(heap) && w(heap), "heap debería ser RW-")
}

fn breakpoint() -> Result<(), &'static str> {
    let before = trap::breakpoints();
    crate::arch::breakpoint();
    check(
        trap::breakpoints() == before + 1,
        "no se contó el breakpoint",
    )
}

fn wait_ticks(n: u64) {
    let target = time::ticks() + n;
    while time::ticks() < target {
        crate::smp::idle();
    }
}

fn timer_ticks() -> Result<(), &'static str> {
    let t0 = time::ticks();
    wait_ticks(3);
    check(time::ticks() >= t0 + 3, "no avanzan los ticks")
}

fn preemption() -> Result<(), &'static str> {
    // Cuatro hilos que nunca ceden la CPU: si los cuatro avanzan y se
    // alternan, el timer los está apropiando. Corren hasta ver `TARGET`
    // alternancias (con un plazo de 5 s), no una cantidad fija de ticks: si
    // el host frena a QEMU, los ticks atrasados llegan juntos y los hilos casi
    // no corren entre uno y otro, y con un plazo de 15 ticks la prueba fallaba
    // a veces sin que el scheduler anduviera mal.
    //
    // Cuatro y no tres: con dos núcleos, el núcleo que esperaba el lock grande
    // perdía el turno de su hilo, y con cuatro hilos del kernel en la ronda
    // (tres de la prueba y la consola escribiendo) uno no corría nunca. Con
    // cuatro de la prueba se ve aunque la consola no escriba.
    const THREADS: usize = 4;
    const TARGET: u64 = 8;
    let counters: Arc<[AtomicU64; THREADS]> = Arc::new(Default::default());
    let last = Arc::new(AtomicU64::new(u64::MAX));
    let alternations = Arc::new(AtomicU64::new(0));
    let end = time::ticks() + 5 * u64::from(crate::TIMER_HZ);
    // Sin interrupciones mientras los crea: la prueba corre en el hilo *idle*
    // del núcleo 0, que no vuelve a correr hasta que la cola se vacía; si el
    // timer lo sacaba a mitad de camino, los primeros hilos giraban hasta el
    // plazo y el último no llegaba a existir.
    crate::arch::cpu::without_interrupts(|| {
        for i in 0..THREADS {
            let (c, l, a) = (counters.clone(), last.clone(), alternations.clone());
            sched::spawn("busy", move || {
                let ran_all =
                    |c: &[AtomicU64; THREADS]| c.iter().all(|c| c.load(Ordering::Relaxed) > 0);
                while time::ticks() < end && (a.load(Ordering::Relaxed) < TARGET || !ran_all(&c)) {
                    c[i].fetch_add(1, Ordering::Relaxed);
                    if l.swap(i as u64, Ordering::Relaxed) != i as u64 {
                        a.fetch_add(1, Ordering::Relaxed);
                    }
                    core::hint::spin_loop();
                }
            });
        }
    });
    sched::wait_all();
    if counters.iter().any(|c| c.load(Ordering::Relaxed) == 0) {
        let n: [u64; THREADS] = core::array::from_fn(|i| counters[i].load(Ordering::Relaxed));
        kprintln!("\n  vueltas de cada hilo: {:?}", n);
        return Err("algún hilo no corrió");
    }
    check(
        alternations.load(Ordering::Relaxed) >= TARGET,
        "no hubo apropiación",
    )
}

fn yield_alternates() -> Result<(), &'static str> {
    let log = Arc::new(crate::sync::IrqSpinLock::new(Vec::new()));
    for id in 0..2u8 {
        let log = log.clone();
        sched::spawn("ping", move || {
            for _ in 0..50 {
                log.lock().push(id);
                crate::arch::yield_now();
            }
        });
    }
    sched::wait_all();
    let log = log.lock();
    check(log.len() == 100, "faltan entradas")?;
    let changes = log.windows(2).filter(|w| w[0] != w[1]).count();
    check(changes >= 90, "yield no alterna los hilos")
}

fn many_threads() -> Result<(), &'static str> {
    let done = Arc::new(AtomicU64::new(0));
    // Calentar: el primer lote hace crecer estructuras que se quedan (la
    // lista de hilos y la cola del scheduler, unos 5 KiB para 50 hilos). Se
    // crea entero sin interrupciones, así crecen como para 50 hilos a la vez
    // aunque el lote medido conviva menos. Después, unos ticks para que cada
    // núcleo libere su último zombie: si no, la medida de partida tenía a
    // veces una pila de más y a veces no.
    crate::arch::cpu::without_interrupts(|| {
        for _ in 0..50 {
            sched::spawn("warm", || {});
        }
    });
    sched::wait_all();
    wait_ticks(3);
    let (used0, _) = mm::heap::usage();
    for _ in 0..50 {
        let d = done.clone();
        sched::spawn("short", move || {
            d.fetch_add(1, Ordering::Relaxed);
        });
    }
    sched::wait_all();
    check(done.load(Ordering::Relaxed) == 50, "no corrieron todos")?;
    // Unos ticks para que cada núcleo pase por el scheduler y libere su
    // último zombie (con varios núcleos, el de otro lo libera ese).
    wait_ticks(3);
    let (used1, _) = mm::heap::usage();
    // Tolerancia: crecimiento de las colas internas del scheduler.
    check(
        used1 <= used0 + 4096,
        "las pilas de los hilos muertos no se liberaron",
    )
}

/// Con varios núcleos, los hilos del kernel corren también en los
/// secundarios (de a uno: mientras corren tienen el lock grande) y el
/// scheduler no pierde ninguno. Cada hilo espera soltando el lock
/// (`smp::idle`), así otro núcleo puede tomar los demás.
fn smp_threads() -> Result<(), &'static str> {
    if crate::smp::online() < 2 {
        kprint!("(un solo núcleo) ");
        return Ok(());
    }
    const N: u64 = 8;
    let others = Arc::new(AtomicU64::new(0));
    let done = Arc::new(AtomicU64::new(0));
    let end = time::now_ns() + 3_000_000_000;
    for _ in 0..N {
        let (o, d) = (others.clone(), done.clone());
        sched::spawn("smp", move || {
            while o.load(Ordering::Relaxed) == 0 && time::now_ns() < end {
                if crate::smp::cpu() != 0 {
                    o.fetch_add(1, Ordering::Relaxed);
                }
                crate::smp::idle();
            }
            d.fetch_add(1, Ordering::Relaxed);
        });
    }
    sched::wait_all();
    check(done.load(Ordering::Relaxed) == N, "no terminaron todos")?;
    check(
        others.load(Ordering::Relaxed) > 0,
        "ningún hilo corrió en otro núcleo",
    )
}

/// Con varios núcleos, un hilo despertado corre enseguida en un núcleo
/// ocioso: el scheduler le avisa con una interrupción entre núcleos
/// (`Scheduler::kick`) en vez de dejar el hilo en la cola hasta su próximo
/// tick. Un hilo (`despertador`) despierta a otro (`dormido`) y espera, sin
/// el lock grande y sin ceder su núcleo, a que corra: así el otro núcleo
/// está libre y el único que puede correrlo. Sin el aviso, el dormido
/// espera el primer tick de alguno de los dos núcleos (la mediana rondaría
/// los 3 ms con ticks de 10 ms); con él, mucho menos que un milisegundo.
fn wake_ipi() -> Result<(), &'static str> {
    if crate::smp::online() < 2 {
        kprint!("(un solo núcleo) ");
        return Ok(());
    }
    const ROUNDS: usize = 20;
    /// La mediana tiene que quedar por debajo de esto: un décimo de tick.
    const MAX_MEDIAN_NS: u64 = 1_000_000_000 / crate::TIMER_HZ as u64 / 10;
    let req = Arc::new(AtomicU64::new(0));
    let ack = Arc::new(AtomicU64::new(0));
    let ran_at = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicU64::new(0));
    let lat = Arc::new(crate::sync::IrqSpinLock::new(Vec::with_capacity(ROUNDS)));
    let received = || {
        (0..crate::smp::MAX_CPUS)
            .map(crate::smp::wakes)
            .sum::<u64>()
    };
    let kicks0 = sched::kicks();
    let wakes0 = received();
    let (r, a, t, st) = (req.clone(), ack.clone(), ran_at.clone(), stop.clone());
    // Duerme hasta que haya un pedido nuevo y anota cuándo corrió. Mira el
    // pedido después de marcarse bloqueado: con el lock grande, el
    // despertador no puede pedir entre medio sin verlo bloqueado.
    let sleeper = sched::spawn("dormido", move || loop {
        sched::block_current();
        if r.load(Ordering::Acquire) > a.load(Ordering::Relaxed) || st.load(Ordering::Relaxed) != 0
        {
            sched::wake(sched::current());
        } else {
            crate::arch::yield_now();
        }
        if st.load(Ordering::Relaxed) != 0 {
            break;
        }
        let n = r.load(Ordering::Acquire);
        if n > a.load(Ordering::Relaxed) {
            t.store(time::now_ns(), Ordering::Relaxed);
            a.store(n, Ordering::Release);
        }
    });
    let (r, a, t, st, l) = (
        req.clone(),
        ack.clone(),
        ran_at.clone(),
        stop.clone(),
        lat.clone(),
    );
    sched::spawn("despertador", move || {
        let spin_until = |end: u64, done: &dyn Fn() -> bool| {
            crate::smp::unlocked(|| {
                while !done() && time::now_ns() < end {
                    core::hint::spin_loop();
                }
            })
        };
        for n in 1..=ROUNDS as u64 {
            // Un rato para que el dormido se duerma y su núcleo quede libre.
            spin_until(time::now_ns() + 2_000_000, &|| false);
            r.store(n, Ordering::Release);
            let t0 = time::now_ns();
            sched::wake(sleeper);
            spin_until(t0 + 100_000_000, &|| a.load(Ordering::Acquire) >= n);
            let got = if a.load(Ordering::Acquire) >= n {
                t.load(Ordering::Relaxed).saturating_sub(t0)
            } else {
                u64::MAX
            };
            l.lock().push(got);
        }
        st.store(1, Ordering::Relaxed);
        sched::wake(sleeper);
    });
    sched::wait_all();
    let mut lat = core::mem::take(&mut *lat.lock());
    lat.sort_unstable();
    check(lat.len() == ROUNDS, "faltan rondas")?;
    check(lat[ROUNDS - 1] != u64::MAX, "el hilo despertado no corrió")?;
    let median = lat[ROUNDS / 2];
    kprint!(
        "(mediana {} µs, máx {} µs, {} avisos, {} recibidos) ",
        median / 1000,
        lat[ROUNDS - 1] / 1000,
        sched::kicks() - kicks0,
        received() - wakes0
    );
    check(sched::kicks() > kicks0, "no se mandó ningún aviso")?;
    check(received() > wakes0, "no llegó ningún aviso")?;
    check(
        median < MAX_MEDIAN_NS,
        "el hilo despertado esperó el tick (sin aviso entre núcleos)",
    )
}

/// Un hilo que corre sin el lock grande (`smp::unlocked`) no lo retoma
/// cuando lo interrumpe el timer: la ruta de entrada lo toma para atender
/// la interrupción y la de salida lo suelta al volver al hilo. Antes, el
/// hilo seguía con el lock hasta el final de `unlocked`, y los demás núcleos
/// no podían entrar al kernel mientras tanto. Gira tres ticks mirando si
/// su núcleo tiene el lock.
fn unlocked_stays_free() -> Result<(), &'static str> {
    const SPIN_NS: u64 = 3 * 1_000_000_000 / crate::TIMER_HZ as u64;
    let resumes0 = crate::smp::free_resumes();
    let (mut samples, mut held) = (0u64, 0u64);
    crate::smp::unlocked(|| {
        let t0 = time::now_ns();
        while time::now_ns() - t0 < SPIN_NS {
            if cpu::without_interrupts(crate::smp::holds_lock) {
                held += 1;
            }
            samples += 1;
        }
    });
    let resumes = crate::smp::free_resumes() - resumes0;
    kprint!(
        "({} vueltas después de una interrupción, {} de {} muestras con el lock) ",
        resumes,
        held,
        samples
    );
    check(resumes > 0, "ninguna interrupción llegó mientras giraba")?;
    check(held == 0, "el hilo retomó el lock grande en unlocked")
}

// ------------------------------------------------- recolector de IPC

/// Encola en `via` (hacia su peer) un mensaje que lleva `cargo`.
fn ipc_send(
    via: &Arc<crate::cell::Endpoint>,
    cargo: &Arc<crate::cell::Endpoint>,
) -> Result<(), &'static str> {
    use crate::cell::{KObject, QueuedMsg, ENDPOINT_RIGHTS};
    use nsos_kcore::cspace::Cap;
    let cap = Cap {
        object: KObject::Channel(cargo.clone()),
        rights: ENDPOINT_RIGHTS,
    };
    via.send_with(false, || {
        Ok(QueuedMsg::new(
            Default::default(),
            [0; nsos_abi::msg::MAX_DATA],
            alloc::vec![cap],
        ))
    })
    .map_err(|_| "no se pudo encolar")
}

fn ipc_self_loop() -> Result<(), &'static str> {
    let (a, b) = crate::cell::channel_create(0);
    ipc_send(&a, &b)?; // b viaja en la cola de b
    let (wa, wb) = (Arc::downgrade(&a), Arc::downgrade(&b));
    drop((a, b));
    check(wa.upgrade().is_none(), "el lado 0 sigue vivo")?;
    check(wb.upgrade().is_some(), "el ciclo no se formó")?;
    crate::cell::ipc_gc();
    check(
        wb.upgrade().is_none(),
        "el extremo en su propia cola no se liberó",
    )
}

fn ipc_two_cycle() -> Result<(), &'static str> {
    let (a0, a1) = crate::cell::channel_create(0);
    let (b0, b1) = crate::cell::channel_create(0);
    ipc_send(&a0, &b1)?; // b1 viaja hacia a1
    ipc_send(&b0, &a1)?; // a1 viaja hacia b1
    let (wa, wb) = (Arc::downgrade(&a1), Arc::downgrade(&b1));
    drop((a0, a1, b0, b1));
    check(
        wa.upgrade().is_some() && wb.upgrade().is_some(),
        "el ciclo no se formó",
    )?;
    crate::cell::ipc_gc();
    check(
        wa.upgrade().is_none() && wb.upgrade().is_none(),
        "el ciclo no se liberó",
    )
}

fn ipc_reachable_kept() -> Result<(), &'static str> {
    let (a0, a1) = crate::cell::channel_create(0);
    let (b0, b1) = crate::cell::channel_create(0);
    ipc_send(&a0, &b1)?; // b1 viaja hacia a1, que seguimos teniendo
    let wb = Arc::downgrade(&b1);
    drop((a0, b0, b1));
    crate::cell::ipc_gc();
    check(wb.upgrade().is_some(), "se liberó un extremo alcanzable")?;
    drop(a1); // ahora sí: su cola se descarta y b1 muere
    check(wb.upgrade().is_none(), "b1 no se liberó al cerrar a1")
}

/// Test de integración: tres cells en anillo 3. `ping` y `pong` hablan por
/// IPC (con transferencia de capacidades); `intruso` intenta violar el
/// aislamiento y termina por fallo de página. El kernel debe seguir vivo.
/// Modo benchmark: arranca solo la cell `bench` y espera que termine con 0.
pub fn run_bench() -> bool {
    let caps = (|| {
        Ok::<_, &'static str>(alloc::vec![
            crate::image("pong")?,
            crate::image("fragil")?,
            crate::cell::clock_cap(),
        ])
    })();
    let (Some(bench), Ok(caps)) = (crate::module("bench"), caps) else {
        kprintln!("bench: faltan módulos");
        return false;
    };
    if let Err(e) = crate::cell::spawn("bench", bench, caps) {
        kprintln!("bench: no arrancó: {:?}", e);
        return false;
    }
    sched::wait_all();
    let ok = crate::cell::EXITS
        .lock()
        .iter()
        .any(|(n, s)| n == "bench" && *s == crate::cell::ExitStatus::Exited(0));
    kprintln!("bench: {}", if ok { "terminó con 0" } else { "FALLO" });
    ok
}

/// virtio-net (PCI legacy, `1af4:1000`): la red que une las dos máquinas de
/// la migración.
use crate::VIRTIO_NET;

/// Una de las dos máquinas de la migración. El kernel descubre la placa de
/// red y entrega sus recursos al driver `virtnet`; al `enlace` le da un canal
/// con el driver y, en un `Memory` de solo lectura, la clave compartida (el
/// módulo `enlace.key`) y el rol de esta máquina (el nonce lo saca de la
/// syscall `random`). Espera a que todas las cells terminen y exige que
/// terminen con 0.
pub fn run_migration(origin: bool) -> bool {
    use crate::cell::{self, KObject};
    use nsos_abi::Rights;
    use nsos_kcore::cspace::Cap;
    let (sup, images, cells): (&str, [&str; 2], [&str; 5]) = if origin {
        (
            "origen",
            ["contador-v1", "cliente"],
            ["virtnet", "enlace", "origen", "contador-v1", "cliente"],
        )
    } else {
        (
            "destino",
            ["contador-roto", "contador-v2"],
            [
                "virtnet",
                "enlace",
                "destino",
                "contador-roto",
                "contador-v2",
            ],
        )
    };
    kprintln!("migración: esta máquina es el {}", sup);
    let spawn = || -> Result<(), &'static str> {
        let chan = |e| Cap {
            object: KObject::Channel(e),
            rights: cell::ENDPOINT_RIGHTS,
        };
        let dev = crate::pci::find(VIRTIO_NET.0, VIRTIO_NET.1).ok_or("no hay virtio-net")?;
        let (base, len) = dev.io_bar(0).ok_or("virtio-net sin BAR0 de E/S")?;
        dev.enable_io_and_dma();
        kprintln!("pci: virtio-net en puertos {:#x}+{:#x}", base, len);
        let ports = Cap {
            object: KObject::IoPorts(alloc::sync::Arc::new(cell::PortRange::Pio { base, len })),
            rights: cell::PORT_RIGHTS,
        };
        let dma = |pages| {
            dev.dma_obj(pages)
                .map(|m| Cap {
                    object: KObject::Memory(m),
                    rights: cell::DMA_RIGHTS,
                })
                .ok_or("sin memoria contigua para DMA")
        };
        let key = crate::module("enlace.key").ok_or("falta la clave del enlace (enlace.key)")?;
        if key.len() < 32 {
            return Err("la clave del enlace tiene menos de 32 bytes");
        }
        let mut config = [0u8; 33];
        config[..32].copy_from_slice(&key[..32]);
        config[32] = if origin { 0 } else { 1 };
        let config = Cap {
            object: KObject::Memory(cell::MemObj::from_bytes(&config).ok_or("sin memoria")?),
            rights: Rights::READ,
        };
        let (net_a, net_b) = cell::channel_create(protocols::net::ID);
        let (ctl_a, ctl_b) = cell::channel_create(protocols::restore::ID);
        let virtnet = crate::module("virtnet").ok_or("falta el módulo virtnet")?;
        let enlace = crate::module("enlace").ok_or("falta el módulo enlace")?;
        let sup_img = crate::module(sup).ok_or("falta el supervisor")?;
        let caps = alloc::vec![
            chan(ctl_b),
            crate::image(images[0])?,
            crate::image(images[1])?
        ];
        let mut net_caps = alloc::vec![ports, dma(8)?, dma(5)?, chan(net_a)];
        net_caps.extend(dev.irq_cap()); // slot 5, si la línea se pudo entregar
        cell::spawn("virtnet", virtnet, net_caps).map_err(|_| "virtnet no arrancó")?;
        cell::spawn(
            "enlace",
            enlace,
            alloc::vec![chan(net_b), config, chan(ctl_a)],
        )
        .map_err(|_| "enlace no arrancó")?;
        cell::spawn(sup, sup_img, caps).map_err(|_| "el supervisor no arrancó")?;
        Ok(())
    };
    // Todas juntas: `virtnet` y `enlace` sondean cediendo la CPU, y este hilo
    // (el idle) no vuelve a correr mientras haya otro listo.
    if let Err(e) = cpu::without_interrupts(spawn) {
        kprintln!("migración: {}", e);
        return false;
    }
    sched::wait_all();
    let exits = crate::cell::EXITS.lock().clone();
    let mut ok = true;
    for name in cells {
        let st = exits.iter().find(|(n, _)| n == name).map(|(_, s)| *s);
        let good = st == Some(crate::cell::ExitStatus::Exited(0));
        kprintln!(
            "  {} terminó con 0 ... {}",
            name,
            if good { "ok" } else { "FALLO" }
        );
        ok &= good;
    }
    kprintln!("migración: {}", if ok { "OK" } else { "FALLO" });
    ok
}

/// Almacenamiento: el kernel descubre el disco virtio y arranca el driver
/// `virtblk` y el `almacen` (`boot_store`), con las raíces de los dueños 1
/// (`escritor`) y 2 (`curioso`).
///
/// `mode` (de `almacen=...` en la línea de comandos): `escribir:N`,
/// `verificar`, `caer:N` (caída simulada antes del superbloque de la
/// escritura N), `sin-fin` (escribe hasta que se mate a QEMU) o `ajeno`
/// (el disco tiene otra cosa: el almacén no lo toca). Espera a que las
/// cells terminen y comprueba cómo terminó cada una.
pub fn run_store(mode: &str) -> bool {
    use crate::cell::{self, ExitStatus::Exited, KObject};
    use nsos_abi::Rights;
    use nsos_kcore::cspace::Cap;
    let (tag, n) = match mode.split_once(':') {
        Some((m, n)) => (m, n.parse::<u8>().unwrap_or(0)),
        None => (mode, 0),
    };
    let code = match tag {
        "escribir" => b'e',
        "verificar" => b'v',
        "caer" => b'c',
        "sin-fin" => b's',
        "ajeno" => b'a',
        _ => {
            kprintln!("almacen: modo desconocido \"{}\"", mode);
            return false;
        }
    };
    // Qué tiene que pasar: (cell, estado de salida).
    let expect: &[(&str, i32)] = match code {
        b'e' | b'v' => &[
            ("virtblk", 0),
            ("almacen", 0),
            ("escritor", 0),
            ("curioso", 0),
        ],
        b'c' => &[("virtblk", 0), ("almacen", 7), ("escritor", 4)],
        b'a' => &[("virtblk", 0), ("almacen", 5), ("escritor", 4)],
        _ => &[],
    };
    let with_curioso = matches!(code, b'e' | b'v');
    kprintln!("almacen: modo {}", mode);
    let spawn = || -> Result<(), &'static str> {
        let chan = |e| Cap {
            object: KObject::Channel(e),
            rights: cell::ENDPOINT_RIGHTS,
        };
        let allow_format = (code != b'v') as u8;
        let config = cell::MemObj::from_bytes(&[code, n, allow_format]).ok_or("sin memoria")?;
        let (root1_a, root1_b) = cell::channel_create(protocols::store_root::ID);
        let (root2_a, root2_b) = cell::channel_create(protocols::store_root::ID);
        let (peer_a, peer_b) = cell::channel_create(protocols::store_share::ID);
        let module = |n| crate::module(n).ok_or("falta un módulo del almacén");
        if !crate::boot_store([code, n, allow_format], alloc::vec![root1_a, root2_a])? {
            return Err("no hay virtio-blk");
        }
        let mut caps = alloc::vec![
            chan(root1_b),
            Cap {
                object: KObject::Memory(config),
                rights: Rights::READ,
            }
        ];
        if with_curioso {
            caps.push(chan(peer_a));
        }
        cell::spawn("escritor", module("escritor")?, caps).map_err(|_| "escritor no arrancó")?;
        if with_curioso {
            cell::spawn(
                "curioso",
                module("curioso")?,
                alloc::vec![chan(root2_b), chan(peer_b)],
            )
            .map_err(|_| "curioso no arrancó")?;
        }
        Ok(())
    };
    if let Err(e) = cpu::without_interrupts(spawn) {
        kprintln!("almacen: {}", e);
        return false;
    }
    sched::wait_all();
    let exits = crate::cell::EXITS.lock().clone();
    let mut ok = true;
    for (name, want) in expect {
        let st = exits.iter().find(|(n, _)| n == name).map(|(_, s)| *s);
        let good = st == Some(Exited(*want));
        kprintln!(
            "  {} terminó con {} ... {}",
            name,
            want,
            if good { "ok" } else { "FALLO" }
        );
        ok &= good;
    }
    kprintln!("almacen: {}", if ok { "OK" } else { "FALLO" });
    ok
}

pub fn run_cells() -> bool {
    kprintln!("ktest: cells en anillo 3");
    let free_before = pmm::stats().free_frames;
    let quota_before = crate::quota::root().avail();
    let kmem_before = crate::quota::root().kmem_avail();
    // Las cells se arrancan desde un hilo del kernel, no desde este (el
    // idle): el idle solo corre con la cola vacía, y las `acaparadora` que
    // giran no la dejan vacía. Arrancadas desde acá, las últimas esperaban
    // a que terminaran las primeras, y `puntual` competía con menos.
    crate::smp::reset_stats();
    crate::sync::reset_irq_off();
    let result = Arc::new(crate::sync::IrqSpinLock::new(None));
    let r = result.clone();
    sched::spawn("arranque", move || {
        *r.lock() = Some(crate::boot_demo_cells())
    });
    sched::wait_all();
    if let Some(Err(e)) = *result.lock() {
        kprintln!("  FALLO: {}", e);
        return false;
    }
    if crate::smp::online() > 1 {
        let (site, name) = crate::smp::max_hold_where();
        let long = crate::smp::long_holds();
        let mut line = alloc::format!(
            "ktest: lock grande con las cells (tenencia máxima {} µs, soltada en {} con el hilo {}; de más de 10 ms:",
            crate::smp::max_hold() / 1000,
            site,
            name
        );
        for (i, n) in long.iter().enumerate() {
            line.push_str(&alloc::format!(" {} {}", crate::smp::SITES[i], n));
        }
        let (irq, sched) = crate::smp::max_irq_sched();
        let (nr, ns, slow) = crate::smp::max_syscall();
        line.push_str(&alloc::format!(
            "; interrupción más lenta {} µs, scheduler más lento {} µs, syscall más lenta {:?} {} µs, {} de más de 10 ms):",
            irq / 1000,
            sched / 1000,
            nsos_abi::Syscall::from_raw(nr),
            ns / 1000,
            slow
        ));
        let (off, at) = crate::sync::max_irq_off();
        if let Some(at) = at {
            line.push_str(&alloc::format!(
                " interrupciones apagadas por un IrqSpinLock hasta {} µs, tomado en {}:{};",
                off / 1000,
                at.file(),
                at.line()
            ));
        }
        for c in 0..crate::smp::online() {
            let (ticks, wait, max_wait) = crate::smp::cpu_stats(c);
            line.push_str(&alloc::format!(
                " núcleo {}: {} ticks, {} ms de espera (máx {} µs);",
                c,
                ticks,
                wait / 1_000_000,
                max_wait / 1000
            ));
        }
        kprintln!("{}", line);
    }
    let exits = crate::cell::EXITS.lock().clone();
    let status = |n: &str| exits.iter().find(|(name, _)| name == n).map(|(_, s)| *s);
    use crate::cell::ExitStatus::*;
    let mut ok = true;
    let mut check = |name: &str, cond: bool| {
        kprintln!("  {} ... {}", name, if cond { "ok" } else { "FALLO" });
        ok &= cond;
    };
    check("ping terminó con 0", status("ping") == Some(Exited(0)));
    check("pong terminó con 0", status("pong") == Some(Exited(0)));
    check(
        "intruso terminado por #PF al leer el kernel",
        matches!(
            status("intruso"),
            Some(Faulted {
                vector: crate::arch::FAULT_PAGE,
                addr: 0xffff_ffff_8000_0000,
                ..
            })
        ),
    );
    let served = crate::random::SERVED.load(core::sync::atomic::Ordering::Relaxed);
    check(
        "azar: las cells recibieron números (ninguno con sin-azar)",
        (served > 0) != crate::random::off(),
    );
    check(
        "caos: 50000 syscalls al azar y termina con 0",
        status("caos") == Some(Exited(0)),
    );
    // `cliente` le hace sus pedidos a `contador` con `channel_call`.
    check(
        "handoff: channel_call le pasó la CPU al servidor",
        sched::handoffs() > 0,
    );
    check(
        "espera: semántica de wait y channel_call y termina con 0",
        status("espera") == Some(Exited(0)),
    );
    check(
        "desmapeo: mem_unmap y #PF al leer la página desmapeada",
        matches!(
            status("desmapeo"),
            Some(Faulted {
                vector: crate::arch::FAULT_PAGE,
                addr: 0x5800_0000,
                ..
            })
        ),
    );
    check(
        "sellada: memoria nunca ejecutable y fallo al saltar a datos escritos",
        matches!(
            status("sellada"),
            Some(Faulted {
                vector: crate::arch::FAULT_EXEC,
                rip: 0x5a00_0000,
                addr: 0x5a00_0000,
            })
        ),
    );
    // Si el kernel dejara leer el contador de la CPU desde una cell, `reloj`
    // terminaría con 3 (y cualquier cell tendría el reloj fino).
    check(
        "reloj: fino solo con la capacidad, y fallo al leer el contador",
        matches!(
            status("reloj"),
            Some(Faulted {
                vector: crate::arch::FAULT_TIMER,
                addr: 0,
                ..
            })
        ),
    );
    // Con 1 MiB por objeto, la cuota de `glotona` alcanza para unos pocos;
    // sin cuotas se llevaría toda la memoria del sistema (cientos).
    check(
        "glotona: la cuota de memoria la frena (NoMemory sin pasarse)",
        matches!(
            status("glotona"),
            Some(Exited(n)) if n >= 1 && (n as u64) * 256 <= crate::GLOTONA_QUOTA
        ),
    );
    // Cada mensaje encolado se cobra a la memoria del kernel de quien lo
    // manda; sin eso `charlatana` encola unos 32 000 (10 MiB del heap).
    check(
        "charlatana: la cuota de memoria del kernel frena los mensajes encolados",
        matches!(
            status("charlatana"),
            Some(Exited(n)) if n >= 1
                && (n as u64) * crate::cell::MSG_KMEM
                    <= crate::CHARLATANA_QUOTA * crate::quota::KMEM_PER_FRAME
        ),
    );
    // Con 6 `acaparadora` girando a la vez, sin reservas `puntual` recibiría
    // una parte por cada cell que quiere la CPU (menos de 150 milésimas).
    // Con su reserva, al menos esa parte del tiempo (con un margen por las
    // syscalls y los hilos del kernel).
    check(
        "puntual: recibe su reserva de CPU aunque otras cells giren sin parar",
        matches!(
            status("puntual"),
            Some(Exited(n)) if (n as u64) * crate::quota::CPU_UNITS
                >= crate::PUNTUAL_CPU * 1000 * 85 / 100
        ),
    );
    check(
        "acaparadora: las 6 terminaron con 0",
        exits
            .iter()
            .filter(|(n, s)| n == "acaparadora" && *s == Exited(0))
            .count()
            == 6,
    );
    // `debug_log` solo copia al búfer de la consola: durante la syscall no
    // sale ningún byte por el UART (antes salía la línea entera, con las
    // interrupciones apagadas). El tiempo se publica como dato.
    let log_max_us = crate::syscall::DEBUG_LOG_MAX_NS.load(Ordering::Relaxed) / 1000;
    let log_uart = crate::syscall::DEBUG_LOG_UART_MAX.load(Ordering::Relaxed);
    kprintln!("bench: debug_log_max_us = {}", log_max_us);
    kprintln!(
        "ktest: debug_log escribió hasta {} bytes en el UART",
        log_uart
    );
    check(
        "parlanchina: debug_log no espera al UART",
        status("parlanchina") == Some(Exited(0)) && log_uart == 0,
    );
    check(
        "init (supervisor) terminó con 0",
        status("init") == Some(Exited(0)),
    );
    check(
        "actualización en vivo con rollback: contador-v1, roto, v2 y cliente terminaron con 0",
        ["contador-v1", "contador-roto", "contador-v2", "cliente"]
            .iter()
            .all(|n| status(n) == Some(Exited(0))),
    );
    let fragil: alloc::vec::Vec<_> = exits
        .iter()
        .filter(|(n, _)| n == "fragil")
        .map(|(_, s)| *s)
        .collect();
    check(
        "fragil: #PF, pánico y al tercer intento sale con 0",
        matches!(
            fragil[..],
            [
                Faulted {
                    vector: crate::arch::FAULT_PAGE,
                    addr: 0,
                    ..
                },
                Exited(101),
                Exited(0)
            ]
        ),
    );
    check(
        "dormilona (bloqueada, girando y en wait) terminada por cell_kill",
        exits
            .iter()
            .filter(|(n, s)| n == "dormilona" && *s == Killed)
            .count()
            == 3,
    );
    if crate::virtio_console_present() {
        check(
            "virtcon recibió interrupciones (Irq + wait + irq_ack)",
            crate::irq::delivered() > 0,
        );
        // Cada línea va al núcleo que se le eligió al reclamarla; con
        // varios núcleos, la primera va a uno que no es el 0.
        let per_cpu: alloc::vec::Vec<u64> = (0..crate::smp::online())
            .map(crate::irq::delivered_on)
            .collect();
        kprintln!(
            "ktest: interrupciones de dispositivos por núcleo: {:?}, {} en otro núcleo que el de su línea",
            per_cpu,
            crate::irq::delivered_elsewhere()
        );
        check(
            "las interrupciones llegaron al núcleo de su línea",
            crate::irq::delivered_elsewhere() == 0,
        );
        if crate::smp::online() > 1 {
            check(
                "SMP: las interrupciones de dispositivos no van todas al núcleo 0",
                per_cpu[1..].iter().sum::<u64>() > 0,
            );
        }
        check(
            "virtcon (driver virtio) terminó con 0",
            status("virtcon") == Some(Exited(0)),
        );
        check("hola terminó con 0", status("hola") == Some(Exited(0)));
    } else {
        kprintln!("  (sin virtio-console: se omite el driver)");
    }
    check(
        "la memoria de las cells se liberó",
        pmm::stats().free_frames == free_before,
    );
    // KPTI: todas las entradas desde anillo 3 llegaron con la raíz de
    // usuario de la cell (si el stub de salida no la cargara, las cells
    // correrían con el kernel mapeado).
    #[cfg(target_arch = "x86_64")]
    {
        let (entries, wrong) = crate::arch::kpti::entry_stats();
        kprintln!(
            "ktest: KPTI: {} entradas desde anillo 3, {} con otra raíz",
            entries,
            wrong
        );
        check(
            "KPTI: las cells corren con su raíz de usuario",
            entries > 0 && wrong == 0,
        );
    }
    // SMP: con varios núcleos, las cells corrieron en más de uno.
    if crate::smp::online() > 1 {
        let n = sched::cpus_with_cells();
        kprintln!(
            "ktest: SMP: {} núcleos, cells en {}",
            crate::smp::online(),
            n
        );
        check("SMP: las cells corrieron en más de un núcleo", n > 1);
    }
    check(
        "las cuotas volvieron enteras a la cuenta del kernel",
        crate::quota::root().avail() == quota_before
            && crate::quota::root().kmem_avail() == kmem_before,
    );
    check(
        "el kernel sigue: el heap responde",
        Box::new(1u8) == Box::new(1u8),
    );
    ok
}

/// Dispositivo `edu` de QEMU (1234:11e8): un motor de DMA entre la RAM y un
/// búfer suyo de 4 KiB, que se programa con registros MMIO. Su DMA pasa por
/// el IOMMU como el de cualquier dispositivo PCI.
const EDU: (u16, u16) = (0x1234, 0x11e8);

/// IOMMU (`tools/smoke-test.sh`, caso `iommu`: QEMU con `intel-iommu` y
/// `edu`). El kernel le asigna a `edu` dos objetos de DMA y le pide copias:
/// entre sus objetos funcionan; desde y hacia memoria del kernel, el IOMMU
/// las bloquea y registra el fallo. Es la prueba en hardware (emulado) de
/// `IommuModel.dma_only_own`. En ARM64, lo mismo con el SMMU
/// (`-M virt,iommu=smmuv3`).
pub fn run_iommu() -> bool {
    kprintln!("ktest: IOMMU");
    let r = iommu_edu();
    match r {
        Ok(()) => {
            kprintln!("ktest: IOMMU ok");
            true
        }
        Err(e) => {
            kprintln!("  FALLO: {}", e);
            false
        }
    }
}

fn iommu_edu() -> Result<(), &'static str> {
    use core::ptr::{read_volatile, write_volatile};
    check(
        crate::iommu::active(),
        "no hay IOMMU (¿QEMU sin intel-iommu o sin iommu=smmuv3?)",
    )?;
    let dev = crate::pci::find(EDU.0, EDU.1).ok_or("no hay dispositivo edu")?;
    let (bar, _) = dev.mem_bar32(0).ok_or("edu sin BAR0 de memoria")?;
    dev.enable_mem_and_dma();
    let regs = mm::map_mmio(bar, 0x100) as usize;
    // SAFETY: registros de `edu`, mapeados sin caché recién.
    let r32 = |off: usize| unsafe { read_volatile((regs + off) as *const u32) };
    // SAFETY: ídem.
    let w64 = |off: usize, v: u64| unsafe { write_volatile((regs + off) as *mut u64, v) };
    check(r32(0) & 0xff == 0xed, "edu no responde")?;
    // Copia `n` bytes por DMA: `to_ram` = del búfer de edu a la RAM.
    const EDU_BUF: u64 = 0x40000;
    let dma = |ram: u64, to_ram: bool, n: u64| -> Result<(), &'static str> {
        let (src, dst) = if to_ram {
            (EDU_BUF, ram)
        } else {
            (ram, EDU_BUF)
        };
        w64(0x80, src);
        w64(0x88, dst);
        w64(0x90, n);
        w64(0x98, 1 | (to_ram as u64) << 1);
        let t0 = time::now_ns();
        while r32(0x98) & 1 != 0 {
            if time::now_ns() - t0 > 3_000_000_000 {
                return Err("edu no terminó el DMA");
            }
            core::hint::spin_loop();
        }
        Ok(())
    };
    let page = |phys: u64| phys_to_virt(phys) as *mut u8;
    let fill = |phys: u64, v: u8| {
        // SAFETY: página propia (objeto de DMA o marco del kernel) del HHDM.
        unsafe { core::ptr::write_bytes(page(phys), v, 64) }
    };
    let all = |phys: u64, v: u8| {
        // SAFETY: ídem, solo lectura.
        (0..64).all(|i| unsafe { read_volatile(page(phys).add(i)) } == v)
    };
    let free0 = pmm::stats().free_frames;
    let a = dev.dma_obj(1).ok_or("sin memoria para DMA")?;
    let b = dev.dma_obj(1).ok_or("sin memoria para DMA")?;
    let _ = crate::iommu::take_faults();

    // 1. Entre sus objetos: a → edu → b.
    fill(a.phys, 0xa5);
    dma(a.phys, false, 64)?;
    dma(b.phys, true, 64)?;
    check(
        all(b.phys, 0xa5),
        "el DMA entre sus propios objetos no funcionó",
    )?;
    kprintln!("  edu: DMA entre sus objetos ... ok");

    // 2. Leer un secreto del kernel: el IOMMU lo bloquea (lo que el
    //    dispositivo recibe en su lugar depende de él; en QEMU, ceros) y el
    //    secreto no llega a sus objetos.
    let secret = pmm::alloc_frame().ok_or("sin marcos")?;
    fill(secret, 0x5e);
    dma(secret, false, 64)?;
    dma(b.phys, true, 64)?;
    // SAFETY: página del objeto `b`, en el HHDM.
    let byte = |phys: u64, i: usize| unsafe { read_volatile(page(phys).add(i)) };
    let leaked = (0..64).any(|i| byte(b.phys, i) == 0x5e);
    let f1 = crate::iommu::take_faults();
    kprintln!(
        "  edu: leer memoria del kernel ... {} (llegó {:#04x}; {} fallos registrados)",
        if leaked { "LEÍDO" } else { "bloqueado" },
        byte(b.phys, 0),
        f1.len()
    );
    check(!leaked, "edu leyó memoria del kernel por DMA")?;

    // 3. Escribir memoria del kernel: bloqueado, la página no cambia.
    let target = pmm::alloc_frame().ok_or("sin marcos")?;
    fill(target, 0x11);
    dma(target, true, 64)?;
    let f2 = crate::iommu::take_faults();
    kprintln!(
        "  edu: escribir memoria del kernel ... {} ({} fallos registrados)",
        if all(target, 0x11) {
            "bloqueado"
        } else {
            "ESCRITO"
        },
        f2.len()
    );
    check(all(target, 0x11), "edu escribió memoria del kernel por DMA")?;

    // 4. Los fallos son de edu y en las direcciones pedidas.
    let ours = |f: &[crate::arch::iommu::Fault], addr: u64| {
        f.iter()
            .any(|x| x.source == (dev.bus, dev.dev, dev.func) && x.addr == addr)
    };
    check(
        ours(&f1, secret) && ours(&f2, target),
        "el IOMMU no registró los fallos de edu",
    )?;
    // Un fallo por dirección y motivo (QEMU registra uno por cada pedazo
    // del DMA en el SMMU).
    let mut seen: Vec<(u64, u8)> = Vec::new();
    for f in f1.iter().chain(&f2) {
        if seen.contains(&(f.addr, f.reason)) {
            continue;
        }
        seen.push((f.addr, f.reason));
        kprintln!(
            "  iommu: fallo de {:02x}:{:02x}.{} en {:#x} (motivo {:#x})",
            f.source.0,
            f.source.1,
            f.source.2,
            f.addr,
            f.reason
        );
    }
    pmm::free_frame(secret);
    pmm::free_frame(target);

    // 5. Soltar `a`: sale del dominio (con la IOTLB vaciada; la traducción
    //    quedó guardada en el paso 1) y se libera. `b` sigue: el dominio
    //    vive, y el dispositivo ya no alcanza el marco de `a`.
    let old = a.phys;
    drop(a);
    crate::iommu::reclaim();
    fill(b.phys, 0x33);
    dma(old, false, 64)?;
    dma(b.phys, true, 64)?;
    let stale = (0..64).any(|i| byte(b.phys, i) == 0xa5);
    let _ = crate::iommu::take_faults();
    kprintln!(
        "  edu: leer un objeto que soltó ... {}",
        if stale { "LEÍDO" } else { "bloqueado" }
    );
    check(!stale, "edu leyó un objeto que ya no era suyo")?;
    // 6. Soltar `b`: el dominio queda vacío y se desarma; vuelve todo.
    drop(b);
    crate::iommu::reclaim();
    check(
        pmm::stats().free_frames == free0,
        "los objetos y las tablas del dominio no se liberaron",
    )?;
    kprintln!("  edu: objetos y tablas del dominio liberados ... ok");
    // El caso `iommu` del smoke corre con `intremap=on`: el remapeo tiene
    // que estar prendido.
    #[cfg(target_arch = "x86_64")]
    {
        check(
            crate::arch::iommu::remapping(),
            "el remapeo de interrupciones no se prendió",
        )?;
        iommu_inject(dev, regs)?;
    }
    #[cfg(target_arch = "aarch64")]
    iommu_msi_doorbell(dev, regs)?;
    Ok(())
}

/// Remapeo de interrupciones (`IntRemapModel.device_silent`): `edu` escribe
/// por DMA en el rango de interrupciones (`0xFEE00000`), en formato
/// compatible con un vector cualquiera y en formato remapeable con el
/// índice de una línea del IOAPIC. Ninguna de las dos llega a la CPU.
#[cfg(target_arch = "x86_64")]
fn iommu_inject(dev: crate::pci::Device, regs: usize) -> Result<(), &'static str> {
    use crate::arch::trap::count;
    use core::ptr::{read_volatile, write_volatile};
    // SAFETY: registros de `edu` mapeados por `iommu_edu`.
    let r32 = |off: usize| unsafe { read_volatile((regs + off) as *const u32) };
    // SAFETY: ídem.
    let w64 = |off: usize, v: u64| unsafe { write_volatile((regs + off) as *mut u64, v) };
    const EDU_BUF: u64 = 0x40000;
    let dma = |src: u64, dst: u64, to_ram: bool| -> Result<(), &'static str> {
        w64(0x80, src);
        w64(0x88, dst);
        w64(0x90, 4);
        w64(0x98, 1 | (to_ram as u64) << 1);
        let t0 = time::now_ns();
        while r32(0x98) & 1 != 0 {
            if time::now_ns() - t0 > 3_000_000_000 {
                return Err("edu no terminó el DMA");
            }
            core::hint::spin_loop();
        }
        Ok(())
    };
    // El mensaje (la palabra de datos) sale de un objeto de edu.
    let m = dev.dma_obj(1).ok_or("sin memoria para DMA")?;
    let send = |addr: u64, data: u32| -> Result<(), &'static str> {
        // SAFETY: página del objeto `m`, en el HHDM.
        unsafe { write_volatile(phys_to_virt(m.phys) as *mut u32, data) };
        dma(m.phys, EDU_BUF, false)?;
        dma(EDU_BUF, addr, true)?;
        // Si la interrupción pasara, ya habría llegado: interrupciones
        // prendidas, un tick de margen.
        let t0 = time::now_ns();
        while time::now_ns() - t0 < 20_000_000 {
            core::hint::spin_loop();
        }
        Ok(())
    };
    let _ = crate::iommu::take_faults();

    // 1. Formato compatible: el vector va en el mensaje (0x60, uno que
    //    nadie usa; con 0x80 sería una syscall falsa, con 0 a 31 una
    //    excepción).
    //    El kernel deja `CFI` apagado, y en hardware queda bloqueada; el
    //    IOMMU que emula QEMU no implementa `CFI` y la deja pasar siempre,
    //    así que acá solo se informa.
    let before = count(0x60);
    send(0xfee0_0000, 0x60)?;
    let got = count(0x60) - before;
    kprintln!(
        "  edu: interrupción en formato compatible ... {}",
        if got == 0 {
            "bloqueada"
        } else {
            "llegó (QEMU no implementa CFI; en hardware se bloquea)"
        }
    );

    // 2. Formato remapeable con un índice sin entrada (200): el
    //    dispositivo no elige el vector, lo dice la tabla del kernel.
    let before = count(0x60);
    send(0xfee0_0000 | 1 << 4 | 200 << 5, 0x60)?;
    let got = count(0x60) - before;
    kprintln!(
        "  edu: interrupción con un índice sin entrada ... {}",
        if got == 0 { "bloqueada" } else { "LLEGÓ" }
    );
    check(
        got == 0,
        "edu disparó una interrupción con un índice sin entrada",
    )?;

    // 3. Por su MSI (los mensajes llevan su origen), con el índice de la
    //    línea 5 del IOAPIC: la entrada existe pero solo acepta mensajes
    //    del IOAPIC. (El DMA de `edu` en QEMU no lleva origen, por eso esto
    //    se prueba con su MSI.)
    let pin = 5u32;
    let v = crate::arch::ioapic::VECTOR_BASE + pin as u8;
    check(
        dev.program_msi(0xfee0_0000 | 1 << 4 | pin << 5, 0),
        "edu sin MSI",
    )?;
    let before = count(v);
    // Registro 0x60 de edu: levantar su interrupción (por MSI).
    // SAFETY: registro de `edu`, mapeado.
    unsafe { write_volatile((regs + 0x60) as *mut u32, 1) };
    let t0 = time::now_ns();
    while time::now_ns() - t0 < 20_000_000 {
        core::hint::spin_loop();
    }
    // SAFETY: ídem (bajar la interrupción).
    unsafe { write_volatile((regs + 0x64) as *mut u32, 1) };
    let got = count(v) - before;
    let f = crate::iommu::take_faults();
    kprintln!(
        "  edu: MSI con el índice de una línea del IOAPIC ... {} ({} fallos registrados)",
        if got == 0 { "bloqueada" } else { "LLEGÓ" },
        f.len()
    );
    check(
        got == 0,
        "edu disparó la interrupción de una línea del IOAPIC",
    )?;
    drop(m);
    crate::iommu::reclaim();
    Ok(())
}

/// ARM64: una MSI es una escritura por DMA en el doorbell del GICv2m
/// (`MSI_SETSPI_NS`, en `0x08020040` en QEMU `virt`) con el número de la
/// SPI, y pasa por las tablas del dominio. `edu` escribe ahí la SPI 80 (la
/// primera del GICv2m): el SMMU la bloquea porque el doorbell no está en su
/// dominio.
#[cfg(target_arch = "aarch64")]
fn iommu_msi_doorbell(dev: crate::pci::Device, regs: usize) -> Result<(), &'static str> {
    use core::ptr::{read_volatile, write_volatile};
    const DOORBELL: u64 = 0x0802_0040;
    const SPI: u32 = 80;
    // SAFETY: registros de `edu` mapeados por `iommu_edu`.
    let r32 = |off: usize| unsafe { read_volatile((regs + off) as *const u32) };
    // SAFETY: ídem.
    let w64 = |off: usize, v: u64| unsafe { write_volatile((regs + off) as *mut u64, v) };
    const EDU_BUF: u64 = 0x40000;
    let dma = |src: u64, dst: u64, to_ram: bool| -> Result<(), &'static str> {
        w64(0x80, src);
        w64(0x88, dst);
        w64(0x90, 4);
        w64(0x98, 1 | (to_ram as u64) << 1);
        let t0 = time::now_ns();
        while r32(0x98) & 1 != 0 {
            if time::now_ns() - t0 > 3_000_000_000 {
                return Err("edu no terminó el DMA");
            }
            core::hint::spin_loop();
        }
        Ok(())
    };
    crate::arch::gic::route_spi_edge(SPI);
    let m = dev.dma_obj(1).ok_or("sin memoria para DMA")?;
    // SAFETY: página del objeto `m`, en el HHDM.
    unsafe { write_volatile(phys_to_virt(m.phys) as *mut u32, SPI) };
    let before = crate::arch::trap::count(SPI);
    dma(m.phys, EDU_BUF, false)?;
    dma(EDU_BUF, DOORBELL, true)?;
    let t0 = time::now_ns();
    while time::now_ns() - t0 < 20_000_000 {
        core::hint::spin_loop();
    }
    let got = crate::arch::trap::count(SPI) - before;
    let f = crate::iommu::take_faults();
    kprintln!(
        "  edu: MSI al doorbell del GICv2m ... {} ({} fallos registrados)",
        if got == 0 { "bloqueada" } else { "LLEGÓ" },
        f.len()
    );
    crate::arch::gic::disable(SPI);
    check(
        got == 0,
        "edu disparó una interrupción por el doorbell de MSI",
    )?;
    drop(m);
    crate::iommu::reclaim();
    Ok(())
}
