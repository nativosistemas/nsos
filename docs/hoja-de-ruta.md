# Hoja de ruta

Cada hito se entrega como un PR con tests y documentación.

| # | Hito | Estado |
|---|---|---|
| 1 | Especificar ABI de IPC y modelo de capacidades | ✅ `docs/abi-ipc-capacidades.md`, `crates/abi` |
| 2 | Imagen booteable mínima: Limine + kernel que imprime por serial (BIOS y UEFI) | ✅ |
| 3 | Allocador físico/virtual, paginación, GDT/IDT, scheduler básico | ✅ 9 tests en QEMU + 7 en host |
| 4 | IPC seguro (canales + transferencia de capacidades) y creación de cells | ✅ ping/pong/intruso en anillo 3 |
| 5 | "hello cell" y driver virtio de consola como cell | ✅ `virtcon` (driver) + `hola` (cliente) |
| 6 | Fault containment: matar/reiniciar una cell sin tumbar el kernel | ✅ supervisor `init` que reinicia `fragil` y mata `dormilona` |
| 7 | Actualización en vivo de una cell | ✅ `contador-v1` → `contador-v2` sin cortar al `cliente`, con rollback |
| 8 | Tests de aislamiento y benchmark de IPC | ✅ `intruso` (27 abusos), fuzzer `caos`, `bench` con resumen en la CI |
| 9 | Documentar límites de `unsafe` y modelo de amenazas | ✅ `docs/amenazas.md`, auditoría `tools/audit-unsafe.sh`, SMEP/SMAP |
| 10 | Fase 2: migración de cells entre dos instancias QEMU | ✅ `contador` se muda de A a B sin cortar al `cliente`, con rollback (ahora por un enlace autenticado sobre virtio-net) |
| 11 | Almacenamiento propio: driver virtio-blk y almacén de objetos con copy-on-write y capacidades | ✅ `virtblk`, `almacen`, `crates/store`; ver [almacenamiento.md](almacenamiento.md) |
| 12 | `wait` multi-handle e interrupciones para drivers | ✅ `wait` (modelo `Wait.lean`, `espera`), `Irq`/`irq_ack` (modelo `Irq.lean`); `virtcon`, `virtblk` y `virtnet` duermen en `IRQ_PENDING` |
| 13 | `channel_call` y `mem_unmap`: el ABI v1 completo | ✅ `Sys.call_inv`, `Mem.unmap_removes`; `cliente` y `bench` usan `channel_call`; `desmapeo` |

## Criterios de aceptación del MVP

- [x] Arranca en QEMU x86_64.
- [x] Kernel mínimo sin GC.
- [x] Al menos 3 cells aisladas comunicándose por IPC (`init` con `fragil`, `ping`/`pong`, `hola`/`virtcon`).
- [x] Un driver en user-space (`virtcon`).
- [x] Un fallo de cell no afecta al kernel (la cell se termina, se libera su memoria y un supervisor puede reiniciarla).
- [x] Actualización en vivo de una cell sin reinicio (protocolo de supervisor con rollback, modelado en Lean).
- [x] `unsafe` confinado y documentado (lint obligatorio, registro en `docs/unsafe.md` y auditoría automática en la CI).
- [x] Benchmarks básicos de IPC y arranque (cell `bench` en una corrida aparte; la CI publica la tabla en el resumen de cada PR).

## Próximos hitos

En orden de prioridad según el [modelo de amenazas](amenazas.md). El detalle
de lo ya hecho está en el [historial](historial.md).

1. Raspberry Pi 4: probar en la placa (guía en
   [`raspberry-pi.md`](raspberry-pi.md)), también la Ethernet (el driver
   `genet` ya está, ver [red.md](red.md), pero solo se probó contra un modelo
   de la placa) y, después, el PCIe de la Pi (USB). La Pi 5 después.
2. Red: SSH desde la consola ([ssh.md](ssh.md)), DHCP y DNS
   ([red.md](red.md)) y las claves de los servidores (`known_hosts`, en el
   almacén) ya andan. Sigue lo que queda abierto en el punto 18 del
   [modelo de amenazas](amenazas.md).
3. SMP: el kernel corre en un núcleo a la vez (un lock grande, ver
   [historial](historial.md)); un hilo despertado ya no espera el próximo
   tick de un núcleo libre (avisos entre núcleos), las interrupciones de
   dispositivos se reparten entre núcleos, y el trabajo lento (la consola,
   `mem_create`, la búsqueda de marcos contiguos) ya no tiene el lock
   grande ni las interrupciones apagadas mucho tiempo (locks más finos).
   Las mejoras planeadas están hechas; lo que queda del lock grande está en
   el punto 9 del [modelo de amenazas](amenazas.md).

## Riesgos

* **Spectre**: no confiar solo en el lenguaje; MMU por cell siempre.
* **`unsafe`**: lint `undocumented_unsafe_blocks` en deny, registro en
  `docs/unsafe.md`, auditoría por PR.
* **Hardware**: empezar solo con virtio en QEMU.
* **Live update**: primero por cell (protocolo de supervisor), no kernel.
