# Historial de hitos

Lo que se hizo en cada hito, en orden. La lista corta de lo que sigue está
en la [hoja de ruta](hoja-de-ruta.md).

## Hito 3 (hecho)

* GDT + TSS con pila IST para el doble fallo; IDT con 256 stubs y un único
  punto de entrada que devuelve el frame a reanudar (el cambio de contexto
  es "devolver otro frame").
* Allocador de marcos con bitmap (`crates/kcore`, sin `unsafe`, probado
  contra un modelo de referencia en el host).
* Tablas de páginas propias: HHDM sin ejecución, kernel con W^X por sección
  (text R-X, rodata R--, data RW-), NX y CR0.WP activos.
* Heap del kernel de 8 MiB con allocador seguro frente a interrupciones.
* APIC local con timer periódico a 100 Hz calibrado con el PIT; PIC 8259
  deshabilitado.
* Scheduler round-robin apropiativo de hilos de kernel; `yield` por
  interrupción de software; liberación diferida de pilas de hilos muertos.
* `ktest`: tests dentro del kernel en QEMU, más un test negativo que
  comprueba que escribir en `.rodata` produce #PF.

## Hito 4 (hecho)

* Espacio de direcciones por cell: mitad baja propia, mitad alta del kernel
  compartida (tablas de nivel 3 preasignadas) y sin bit USER.
* Entrada a anillo 3 y syscalls con `syscall`; vuelta con `iretq`. Las
  syscalls corren sin interrupciones (kernel no apropiable).
* CSpace por cell (`crates/kcore::cspace`, con tests de handles viejos,
  falsificados, atenuación y operaciones atómicas).
* Canales con colas acotadas, bloqueo real (hilos `Blocked` + `wake`) y
  transferencia atómica de capacidades: se mueven solo si el envío ocurre.
* Validador ELF en `crates/kcore::elf` (W^X, rangos de usuario, sin
  solapes) y carga de cells desde módulos de Limine.
* Copias kernel↔cell siempre por traducción de páginas con bit USER
  (`usercopy`): una cell no puede hacer que el kernel toque memoria ajena.
* Excepciones en anillo 3: se termina la cell, se cierran sus capacidades
  (los peers ven `PeerClosed`) y se libera su memoria.
* Cells de ejemplo: `ping`, `pong` (eco, transferencia de canal, benchmark)
  e `intruso` (8 abusos bloqueados y lectura del kernel atrapada por la MMU).

Pendiente, para hitos siguientes: `wait` multi-handle (hito 12), `channel_call` (hito 13),
`mem_create` (zero-copy entre cells; hecho en el hito 7), `cell_spawn` desde una cell
(supervisor), `Irq` para drivers.

## Hito 5 (hecho)

* Objetos `Memory` (marcos contiguos, a cero) e `IoPorts` (rango de
  puertos). Syscalls `mem_map`, `mem_info` (la dirección física solo con
  `CONTROL`, para DMA), `ioport_read` y `ioport_write` (desplazamiento
  relativo al rango concedido; nunca un puerto fuera de él).
* Enumeración PCI mínima en el kernel (`kernel/src/pci.rs`): encuentra la
  consola virtio (`1af4:1003`), habilita E/S y bus master y entrega BAR0
  como `IoPorts`.
* Cell `virtcon`: driver virtio-console (PCI legacy) en anillo 3. Configura
  la cola de transmisión, atiende `WRITE` por un canal y responde `WRITTEN`.
  Sin interrupciones por ahora: sondea el anillo "used" cediendo la CPU.
* Cell `hola`: escribe tres líneas a través del driver. El test de humo
  exige que el texto aparezca en la consola virtio de QEMU (un archivo) y
  que ambas cells terminen con 0 (al cerrarse `hola`, `virtcon` ve
  `PeerClosed` y termina).

## Hito 6 (hecho)

* Objetos `Image` (imagen ELF, derecho `EXEC`) y `Cell` (derecho
  `CONTROL` para matarla, `WAIT` para esperarla).
* Syscalls `cell_spawn` (mueve las capacidades a la hija, que las recibe en
  los slots `1..=n`), `cell_kill` y `cell_status` (bloqueante o
  `NONBLOCK`).
* `cell_kill` no destruye la cell desde otro hilo: marca el pedido y
  despierta a la cell. Sus esperas en el kernel abandonan y, al volver a
  anillo 3, `trap::dispatch` la desvía a un trampolín en anillo 0 que la
  termina desde su propio hilo (igual que `exit`). Funciona tanto si está
  bloqueada en una syscall como si gira en anillo 3.
* Cell `init` (supervisor): reinicia `fragil` (falla con #PF, luego con
  pánico, y al tercer intento sale bien) con un canal nuevo por intento, y
  mata a `dormilona` bloqueada y girando. Mientras tanto `ping`/`pong` y
  el driver siguen corriendo. Los tests en QEMU verifican la secuencia de
  terminaciones y que no se pierde memoria.

## Hito 7 (hecho)

* Syscall `mem_create(size, 0)`: memoria nueva, a cero, con
  `READ | WRITE | DUPLICATE | GRANT` (sin `CONTROL`: no revela direcciones
  físicas). Tope de 1 MiB por objeto.
* Protocolo de la sección 8 del ABI, en user-space:
  1. `init` arranca `contador-v2` **sin** capacidades de servicio.
  2. Envía `UPGRADE_PREPARE` a `contador-v1`, que deja de atender, escribe
     su estado (formato `CNT1`) en un objeto `Memory` y responde
     `UPGRADE_STATE` adjuntando el objeto y el extremo de su cliente.
  3. `init` reenvía ambas capacidades a la nueva con `UPGRADE_RESTORE`. La
     nueva valida el estado sin escribirlo y responde:
     * `UPGRADE_ACCEPT`: `init` manda `UPGRADE_COMMIT` a la v1, que termina;
       la nueva migra el estado a `CNT2` y sigue atendiendo al mismo extremo.
     * `UPGRADE_REJECT [mem, ep]`: `init` devuelve todo a la v1 con
       `UPGRADE_ROLLBACK`; la v1 relee su contador de `mem` y retoma.
* El test hace primero un intento con `contador-roto` (rechaza: rollback) y
  después con `contador-v2` (acepta).
* Verificación formal: `verification/lean/Nsos/Upgrade.lean` modela el
  protocolo y demuestra que el cliente ve `1, 2, …, n` sin saltos con
  cualquier intercalado de pedidos, rechazos y aceptaciones, y que solo
  atiende quien tiene estado y canal. El modelo se escribió antes que el
  código del rollback.
* El `cliente` nunca se reconecta: su extremo es el mismo y el pedido que
  quedó encolado durante el cambio viaja con el extremo del servidor. El
  test exige que el contador avance de a uno, sin saltos ni repeticiones,
  con al menos 5 respuestas de cada versión.
* Limitaciones:
  * El rollback cubre el rechazo explícito y, desde que el supervisor
    guarda un respaldo (estado escribible y copia del extremo), también la
    caída de la versión nueva antes de decidir. Una caída después de
    aceptar sigue cerrando el extremo del cliente.
  * Mover una capacidad `Memory` ya revoca los mapeos de quien la tenía
    (`Mem.step_iso`); la v1 vuelve a mapear el estado al retomar.
    (`mem_unmap` llegó en el hito 13.)
  * La v1 sondea dos canales porque todavía no hay `wait` multi-handle.

## Hito 8 (hecho)

* `intruso` prueba 27 abusos. A los 8 de antes suma las syscalls de memoria,
  puertos y cells: tamaños y flags inválidos, mapear sobre el kernel o sobre
  su código, W+X, desalinear, tipos de objeto equivocados, ver direcciones
  físicas sin `CONTROL`, escribir con una capacidad de solo lectura, mover
  una capacidad sin `GRANT`, `cell_spawn`/`cell_kill`/`cell_status` sin
  derechos. Para probar derechos se fabrica sus propios objetos y los atenúa.
* `caos` hace 50 000 syscalls con números y argumentos pseudoaleatorios
  (semilla fija). El kernel tiene que devolver un resultado válido o un error
  del ABI en cada una, y seguir: ktest exige que `caos` termine con 0 y que
  no se pierda memoria. Corre a la vez que las demás cells.
* Fuzzing en host: el del validador ELF ahora hace 50 000 mutaciones de las
  cabeceras y verifica todas las reglas de carga sobre lo aceptado (W^X,
  rangos, sin solapes, entrada en un segmento ejecutable); se suma uno para
  `CellStatus`.
* Benchmarks: la bandera de arranque `bench` corre solo la cell `bench`
  (kernel en release) y mide ida y vuelta de IPC, ciclo de vida de una cell y
  `mem_create` + `mem_map`; el arranque lo mide el kernel. La CI agrega la
  tabla al resumen del job (`tools/bench-summary.sh`). Valores en este
  contenedor (QEMU TCG, sin KVM): arranque 15,7 ms, IPC 23,8 µs, ciclo de
  vida 447 µs, memoria 66 µs.

## Hito 9 (hecho)

* `docs/amenazas.md`: activos, adversario (una cell con código nativo
  cualquiera), qué se garantiza con qué mecanismo y con qué prueba, y 8
  huecos conocidos ordenados por gravedad (canales laterales sin KPTI, DMA
  sin IOMMU, mapeos que sobreviven a mover un `Memory`, DoS sin cuotas,
  consola falsificable, caída de la versión nueva en una actualización,
  arranque sin firmas, un solo núcleo).
* `tools/audit-unsafe.sh` (en `make lint` y en la CI): cada archivo con
  `unsafe` tiene que estar en `docs/unsafe.md` y al revés; `abi` y `kcore`
  con `forbid(unsafe_code)`, cada cell con `deny(unsafe_code)`.
* SMEP y SMAP activados si la CPU los tiene. La entrada de syscalls y de
  interrupciones limpia `AC`. QEMU corre con `-cpu max`. La prueba negativa
  `test-smap-fault` lee una página de usuario desde el kernel y espera #PF.
  El kernel no necesitó cambios: ya copiaba todo por el HHDM.

## Hito 10 (hecho)

* Dos QEMU unidas por el segundo puerto serie (COM2) de cada una, con un
  socket Unix (`tools/migrate-test.sh`, parte de `make smoke`). El kernel
  arranca en modo `migrar-origen` o `migrar-destino` y solo entrega a la
  cell `enlace` el rango de puertos de COM2.
* El protocolo es el de la actualización en vivo: para `origen` el enlace
  es la versión nueva. Primero pide `contador-roto` en B, que rechaza:
  rollback en A y la v1 retoma. Después pide `contador-v2`, que acepta: la
  v1 termina y el enlace de A reenvía los pedidos del `cliente` por el
  cable. El `cliente` es el mismo del hito 7 y verifica que el contador no
  salta.
* Verificación formal: `verification/lean/Nsos/Migration.lean`, escrito
  antes que el código. Demuestra que el cliente ve el contador sin saltos,
  que nunca atienden las dos máquinas a la vez y que un rechazo remoto no
  puede dañar el estado local (B solo recibe una copia).
* Hallazgo al probarlo: limpiar la FIFO del UART al iniciarlo perdía el
  primer byte si la otra máquina ya había mandado algo. El enlace deja la
  FIFO apagada y QEMU retiene lo que llega.
* Solo con BIOS: OVMF usa los puertos serie como consola y con UEFI los
  firmwares se escriben entre sí por COM2.
* Límites (ver `docs/amenazas.md`): el cable no está autenticado, las
  capacidades no cruzan de máquina y se migra un servicio cuyo estado cabe
  en 32 bytes (lo que define el formato del contador).

## Después del backlog

* Hecho: revocar mapeos al mover un `Memory` (PR #15, modelo
  `verification/lean/Nsos/Memory.lean` y Kani sobre la paginación).
* Hecho: enlace autenticado entre máquinas sobre virtio-net (ver abajo).
* En curso: rollback cuando la versión nueva se cae (no solo cuando
  rechaza), extendiendo `Upgrade.lean`.
* Regla para todo trabajo nuevo: evaluar la verificación formal desde el
  diseño (ver [`CONTRIBUTING.md`](../CONTRIBUTING.md)).

## Enlace autenticado (hecho)

* Modelo primero: `verification/lean/Nsos/Link.lean`. Contra un adversario
  que controla la red (descarta, reordena, repite, refleja e inyecta), lo
  que el receptor entrega es un prefijo de lo que mandó la otra punta en la
  sesión actual: nada falsificado, nada repetido, todo en orden. Cuatro
  mutaciones (sin MAC, sin sesión, sin dirección, secuencia `≤`) rompen la
  demostración.
* `crates/link` (sin `unsafe`, en el host): SHA-256 y HMAC-SHA256 propios
  con vectores FIPS 180-4 y RFC 4231; sesión con un nonce aleatorio
  (`rdrand`) de cada punta; tramas con dirección, secuencia y etiqueta de
  128 bits; tests de ataques (cada bit alterado, repetición, reorden,
  reflejo, otra sesión, otra clave) y Kani sobre el parser.
* Cell `virtnet`: driver virtio-net legacy en user-space (difusión con un
  EtherType propio); no participa de la autenticación.
* `enlace` usa la red en lugar de COM2; el kernel le da la clave
  (`enlace.key` en la ISO) y el rol en un `Memory` de solo lectura.
* Prueba negativa en QEMU (`tools/migrate-test.sh --clave-distinta`): con
  otra clave, B descarta todo, no arranca ninguna versión y A hace rollback.
* Ahora también corre con UEFI (OVMF ya no se mete en el enlace).

## Hito 11: almacenamiento propio (hecho)

* Cell `virtblk`: driver virtio-blk legacy en user-space con un protocolo
  genérico de bloques (`INFO`, `READ`, `WRITE`, `FLUSH`) y un búfer
  compartido para DMA. Sirve igual para el almacén y para una futura cell
  lectora de FAT32.
* `crates/store`: objetos con dueño, nombre y versión; escritura
  copy-on-write con dos ranuras de superbloque y SHA-256 de todo el árbol;
  versión esperada (compare-and-swap); nunca formatea un disco ajeno.
* Cell `almacen`: monta el disco y da acceso por capacidades (una raíz por
  dueño, un extremo de canal por objeto abierto, copias de solo lectura).
* Verificación primero: `verification/lean/Nsos/Store.lean` (consistencia
  ante caídas y aislamiento entre dueños), tests en el host con cada
  combinación de escrituras rotas, Kani sobre el decodificador y el mapa de
  bloques libres.
* Prueba en QEMU (`make smoke-almacen`): caída simulada, `kill -9` a QEMU
  en momentos al azar y un disco FAT que no se toca.

## Hito 12: `wait` multi-handle e interrupciones (hecho)

Primera parte (hecha): la syscall `wait`.

* Modelo primero: `verification/lean/Nsos/Wait.lean`. Modela el recorrido
  del kernel paso a paso (marcar bloqueado, registrar y mirar cada ítem bajo
  su lock, ceder la CPU), intercalado con cualquier activación y apagado de
  señales y con despertares arbitrarios (`cell_kill`, plazos). Demuestra
  `no_lost_wakeup`: un hilo dormido con un ítem listo ya está despierto.
  Cuatro mutaciones rompen la demostración: marcar bloqueado al final del
  recorrido en vez de al principio, que activar una señal despierte solo al
  primero de la lista, que el recorrido no se despierte a sí mismo si un
  ítem ya está listo y que registre solo la primera señal pedida.
* `nsos_kcore::wait` (sin `unsafe`): qué señales emite cada tipo, validación
  de ítems, señales de un canal y de una cell, y el plazo. Kani:
  `check_item_any`, `channel_signals_any`, `deadline_any`.
* Kernel: `Endpoint::watch` y `Cell::watch_exit` (paso `scan` del modelo),
  plazos en el scheduler (`sched::wake_at`), y `unrecv` ahora despierta a
  quienes esperan `READABLE` (el modelo exige que toda activación despierte).
* Cells: `espera` prueba la semántica (plazo 0, plazo que vence a tiempo,
  `READABLE`, `WRITABLE` con la cola del peer llena y vaciándose,
  `PEER_CLOSED`, varios ítems); `contador-v1` duerme en `wait` sobre sus dos
  canales en lugar de sondearlos; `init` espera `CELL_EXITED` con `wait` y
  mata a una `dormilona` dormida en `wait`; `intruso` suma 11 abusos (38 en
  total); `caos` ahora llama a `wait` con plazo 0.

Segunda parte (hecha): capacidad `Irq` e `irq_ack`.

* Modelo primero: `verification/lean/Nsos/Irq.lean`. Una línea por nivel con
  un dispositivo arbitrario, el kernel (enmascarar al entregar, `irq_ack` del
  dueño, reclamar y soltar). Demuestra `no_storm` (sin `irq_ack` no vuelve a
  llegar), `no_lost_irq` (con la línea activa, o hay `IRQ_PENDING` o puede
  llegar), `ack_needs_owner`, `unowned_silent` y `claim_exclusive`. Cuatro
  mutaciones rompen la demostración: entregar sin enmascarar, que `irq_ack`
  desenmascare sin borrar `IRQ_PENDING`, que lo borre sin desenmascarar y
  soltar la línea sin enmascararla.
* `nsos_kcore::irq` (sin `unsafe`): registro de líneas reclamadas, entrada
  del IOAPIC y lectura del `interrupt-map` de PCI. Kani: `claims_exclusive`
  e `intx_any`; dos mutaciones las rompen (reclamar sin mirar si ya tiene
  dueño, aceptar SPI fuera de rango).
* Kernel: `irq.rs` (objeto `Irq`, `on_irq`, `irq_ack`), IOAPIC en x86_64
  (`arch/x86_64/ioapic.rs`, vectores 48 en adelante), SPI por nivel en el
  GIC; `Device::irq_cap` entrega la línea al driver en el slot 5.
* Drivers: `virtcon`, `virtblk` y `virtnet` duermen en `IRQ_PENDING` (el de
  red, en `wait` sobre su canal y la línea a la vez); sin línea, sondean como
  antes y le piden al dispositivo que no interrumpa. `virtcon` comprueba
  que su `Irq` no se copia ni se manda a otra cell.
* Pruebas: ktest exige que `virtcon` reciba interrupciones;
  `migrate-test.sh` y `store-test.sh`, que `virtnet` y `virtblk` también
  (en x86_64 y en ARM64); `intruso` suma 4 abusos de `irq_ack` y `wait`
  (42 en total).

## Hito 13: `channel_call` y `mem_unmap` (hecho)

Con esto no queda ninguna syscall del ABI v1 que devuelva `Unsupported`.

* Verificación: `mem_unmap` es una sucesión de pasos `unmap` que el modelo
  de memoria ya tenía (y cubre `Mem.step_iso`); se agregan
  `Mem.unmap_removes` (no queda ningún mapeo en esa página) y
  `Mem.unmap_only_shrinks` (no agrega mapeos ni toca capacidades, otras
  cells ni marcos). Dos mutaciones las rompen: invertir el filtro (quitar
  todo menos esa página) y que `unmap` además vacíe las capacidades.
  `channel_call` no agrega pasos: es un `send` seguido de un `recv` en el
  mismo extremo (`Sys.call_inv`, a partir de `run_inv`); no hay paso nuevo
  que mutar. En el código, `nsos_kcore::paging::unmap_target` elige el
  mapeo (Kani: `unmap_target_exact`; aceptar un objeto más grande que el
  rango la rompe).
* Kernel: `Cell::unmap_memory` (primero las tablas, después suelta el
  objeto); `channel_send` y `channel_recv` ahora comparten `send_msg` y
  `recv_msg` con plazo, y `channel_call` los compone. Al implementarla
  apareció un caso: adjuntar el propio extremo al pedido lo sacaba del
  CSpace mientras el kernel seguía esperando la respuesta en él; se rechaza.
* Cells: `cliente` hace cada pedido con `channel_call`; `bench` mide
  `ipc_call_ns` (en este contenedor, 50 µs contra 53 µs de `send` + `recv`)
  y desmapea en vez de usar una dirección nueva por vuelta; `espera` prueba
  la semántica de `channel_call`; la cell nueva `desmapeo` prueba
  `mem_unmap` y termina con #PF al leer la página desmapeada; `intruso` suma
  3 abusos de `channel_call` (45 en total).

Después: *handoff* directo al servidor en `channel_call`, cuotas por cell.

## Contratos de canal tipados (en curso)

Ver [`contratos.md`](contratos.md). Los protocolos dejan de ser constantes
sueltas: un contrato es un autómata que la macro `contract!` convierte en
un tipo por estado, y se comprueba al compilar.

* Etapa 1 (hecha): modelo primero (`Nsos/Contract.lean`: sin mensajes
  inesperados, sin bloqueo de protocolo, nada pendiente al terminar, colas
  acotadas; 3 contraejemplos y 6 mutaciones), crate `nsos-contract` con el
  mismo control como `const fn` (comparado con el modelo en 406
  contratos), Kani sobre el decodificador, y `ping`/`pong` migrados con
  una prueba negativa en QEMU. El control encontró que el protocolo viejo
  de `ping`/`pong` no tenía cota.
* Etapa 2 (hecha): actualización en vivo y migración con los contratos
  `counter`, `handover` y `restore`; el estado viaja a la versión nueva
  como `Mem<RO>`. Modelo: `UpgradeContract.lean` demuestra que cada paso
  de `Upgrade.lean` es un paso de los contratos (8 mutaciones lo rompen).
* Etapa 3 (hecha): almacén con `store_root`, `store_obj` y
  `store_share`; el búfer vuelve en toda respuesta por tipo. Modelo:
  `StoreContract.lean`. Las etiquetas pasaron a exigirse distintas por
  estado.
* Etapa 4 (hecha): drivers y enlace con `console`, `block` y el flujo
  `net` (forma `stream` de la macro, `try_send`); el modelo de flujos
  mostró un bloqueo mutuo posible entre `virtnet` y `enlace`, que se
  corrigió. Modelo: `MigrationContract.lean`.
* Etapa 5 (hecha): el kernel guarda el contrato de cada canal
  (`channel_create(out, contrato)`, `channel_contract`) y no lo deja
  cambiar (`ContractId.lean`, 2 mutaciones); `open` y `Endpoint` lo
  exigen. `intruso` suma 3 abusos y `ping` le manda a `pong` un canal de
  otro contrato.

## Cells selladas (hecho)

Como los SIPs de Singularity, una cell solo ejecuta el código de su imagen
ELF: no genera código ni toca el de otra cell. Antes se cumplía de hecho
(ninguna capacidad de memoria tenía `EXEC`), pero nada lo garantizaba y
`mem_map` controlaba W^X por mapeo, no por objeto: con un solo cambio de
derechos, el mismo objeto podía quedar RW y RX a la vez.

* Modelo primero: `Mem.step_sealed`, `Mem.exec_is_own_code`,
  `Mem.code_never_writable` y el contraejemplo `Mem.exec_obj_breaks`
  (`Nsos/Memory.lean`; 3 mutaciones lo rompen).
* `EXEC` deja de ser un derecho de `Memory` y `mem_map` lo rechaza
  (`kcore::paging::map_request`, Kani `map_request_never_exec`); todo
  objeto se mapea NX.
* Prueba negativa en QEMU (x86_64 y ARM64): la cell `sellada` escribe un
  `ret` en su memoria y salta ahí; el kernel la termina por #PF o
  instruction abort en esa dirección. Con la mutación de mapear la memoria
  sin NX, la cell ejecuta el `ret`, vuelve y ktest falla.
* Si algún día hace falta un JIT, tiene que ser un derecho nuevo y explícito,
  con W^X por objeto (nunca mapeado escribible en ningún lado mientras sea
  ejecutable) y su propio modelo.

## ARM64 (en curso)

* Paso 1 (hecho): QEMU `virt` aarch64. Kernel en EL1 y cells en EL0 con la
  misma lógica genérica (capa `arch` con `TrapFrame`, paginación, timer).
  Limine sobre UEFI, GICv2, generic timer, PL011, `svc` para syscalls.
* Verificación primero: codec de descriptores ARM64 sobre el recorrido de
  tablas existente, con Kani contra un modelo de la MMU (lo que ve el
  kernel es lo que hace cumplir la MMU); 4 mutaciones lo rompen.
* Pruebas negativas en QEMU: W^X del kernel y PAN.
* Paso 2 (hecho): device tree y PCI por ECAM. El kernel lee la máquina del
  device tree (lector verificado con Kani: sin pánicos con cualquier blob)
  y descarta toda región de dispositivo que toque la RAM; asigna los BAR de
  E/S con un asignador verificado (rangos disjuntos). Consola virtio,
  almacén y migración corren en ARM64 igual que en x86_64.
* Paso 3: Raspberry Pi 4 y 5 (firmware UEFI, controlador PCIe propio de la
  Pi, FAT32 para la SD). Ver [`arm64.md`](arm64.md).

## Cuotas de memoria por supervisor (hecho)

Cerraba el hueco más grande frente al adversario definido: una cell podía
dejar sin memoria a todas las demás.

* Modelo primero: `Nsos/Quota.lean`. Los marcos libres son la suma de las
  cuotas disponibles de las cells vivas (`step_inv`), así que una cell con
  cuota siempre consigue memoria haga lo que haga el resto
  (`no_starvation`), y ningún marco se pierde (`run_conserves`). Tres
  mutaciones lo rompen.
* `kcore::quota` hace exactamente los pasos del modelo (Kani:
  `charge_any`, `refund_any`, `split_any`, `absorb_any`). El kernel tiene
  una cuenta por cell (`kernel/src/quota.rs`) y cobra imagen, pila, tablas
  y `mem_create`; `cell_spawn` recibe la cuota de la hija.
* Prueba negativa en QEMU: `glotona` pide objetos de 1 MiB hasta
  `NoMemory` y se frena en su cuota; sin cuotas se lleva 215 MiB. ktest
  comprueba además que todas las cuotas vuelven enteras al kernel.

## Memoria del kernel por cell (hecho)

Una cell podía agotar el heap del kernel (8 MiB fijos): llenando las colas
de sus canales (hasta 1024 extremos con 64 mensajes cada uno, unos 20 MiB)
o creando hijas, que cuestan 64 KiB de pila de kernel cada una. Y el
registro de terminaciones y los nombres de hilo crecían sin tope.

* La cuenta de cada cell tiene un segundo recurso con las mismas reglas: la
  memoria del kernel (512 B por marco de cuota). Se cobran la pila de
  kernel y la CSpace de cada cell (reservada entera, nunca crece), cada
  mensaje encolado (a quien lo manda), cada canal y cada mapeo. El heap pasa
  a ser una novena parte de la RAM libre.
* Es otra instancia del modelo de `Nsos/Quota.lean` y usa la misma
  aritmética verificada con Kani (`kcore::quota`).
* Prueba negativa en QEMU: `charlatana` se manda mensajes a sí misma hasta
  `NoMemory` y se frena en 678; sin cobrarlos encola 12 928. ktest comprueba
  que las dos cuotas vuelven enteras al kernel.
* `EXITS` guarda las últimas 1024 terminaciones y el hilo de una cell ya no
  filtra una copia de su nombre.

## Reservas de CPU (hecho)

El scheduler era round-robin puro: una cell podía quedarse con casi toda la
CPU creando hijas que giran, y ninguna tenía garantías.

* Modelo primero: `Nsos/Cpu.lean`. Si las reservas suman como mucho el
  período y el scheduler le da la CPU primero a quien todavía tiene reserva,
  cada cell que quiere correr recibe la suya (`reserved`). Tres mutaciones
  lo rompen. El reparto de las reservas es una instancia de `Quota.lean`.
* La cuenta de cada cell lleva su reserva (unidades de 10 ms por segundo);
  `cell_spawn` la separa de la de quien la crea (en los bits de arriba de
  `quota`, Kani `spawn_quota_any`). El scheduler mide lo que corre cada cell
  en cada cambio de contexto, elige primero a quien tiene reserva y reparte
  lo que sobra en round-robin.
* Prueba en QEMU: `puntual` con 40 unidades corre 626 milésimas del tiempo
  con 6 `acaparadora` girando; sin reservas, 134.

## Consola sin esperar al UART (hecho)

`debug_log` escribía hasta 1024 bytes esperando al UART con las
interrupciones apagadas: unos 89 ms en hardware real a 115200 baudios.

* `debug_log` y los mensajes del kernel se copian enteros a un búfer de
  64 KiB (`kcore::ring`, Kani `push_all_any` y `pop_into_any`), y un hilo del
  kernel (`consola`) los escribe en el UART de a 16 bytes. Si el búfer se
  llena, la cell espera dormida. Antes de apagar QEMU y en un pánico, el
  búfer se vacía entero.
* Prueba en QEMU: `parlanchina` escribe líneas de 1024 bytes y ktest
  comprueba que durante `debug_log` no sale ningún byte por el UART (con la
  escritura directa de antes, 1038).

## Spectre v1: barreras en los valores de las cells (hecho)

* `kcore::nospec` (Kani `index_any` y `bound_any`): índices y tamaños
  acotados sin ramas. Lo usan el CSpace y los tamaños de `cell_spawn` y
  `wait`.
* Barrera de especulación después de validar las páginas de `usercopy`
  (una por copia, entre la validación y la copia), el rango de `mem_map` y
  el acceso de `ioport`. Con la barrera por página, el IPC en ARM64 pasaba
  de unos 54 a 96 µs; con una por copia, queda igual.

## KPTI en x86_64 (hecho)

* Cada cell tiene dos raíces: la del kernel (la de siempre) y la de usuario,
  que comparte la mitad baja y de la alta solo trae `.kpti_text` (stubs de
  entrada y salida) y `.kpti_data` (GDT, TSS, IDT, pila de entrada, pila del
  doble fallo y las variables que leen los stubs). La CPU deja el marco en
  la pila de entrada (`TSS.RSP0`); el stub carga la raíz del kernel y lo
  copia a la pila del hilo. Al volver, al revés. Sin páginas globales.
* ktest: las tablas de usuario no ven el HHDM, el heap, el texto ni la pila
  del kernel (copiar la mitad alta entera lo hace fallar), y las 390 000
  entradas desde anillo 3 de una corrida llegan con la raíz de usuario (no
  cargarla al salir lo hace fallar).
* Sin PCID: el IPC cuesta casi el doble en QEMU.

## PCID para KPTI (hecho)

* `kcore::asid` reparte 8 lugares de dos identificadores (tablas del kernel
  y de usuario) entre las cells que corren. Se vacía un identificador
  cuando su lugar pasa a otra raíz, cuando la raíz se libera y cuando se
  desmapea algo de ella. Kani (`switch_is_safe`) lo demuestra contra un
  modelo de la TLB; dos mutaciones lo rompen.
* QEMU sin KVM no emula PCID. El job `kvm` de la CI habilita `/dev/kvm` en
  el runner y corre `make smoke` con `-cpu host`: en su primera corrida el
  kernel usó PCID y pasó toda la suite (5 246 257 entradas desde anillo 3,
  todas con la raíz de usuario). Desde ahí está prendido por defecto
  (`nopcid` lo apaga).

## Fuzzing en el host (hecho)

* `cargo-fuzz` (libFuzzer con AddressSanitizer) sobre lo que el kernel y
  las cells leen de afuera: el ELF de una cell, el device tree del
  firmware, los mensajes de IPC, las tramas del enlace entre máquinas y el
  disco del almacén. Cada objetivo comprueba más que «no entra en pánico»:
  lo que acepta `elf::parse` cumple las reglas del cargador; un mensaje
  aceptado vuelve a dar los mismos bytes; con un atacante en el medio, el
  enlace acepta exactamente las tramas intactas y en orden; el almacén
  montado sobre un disco con bytes cambiados nunca devuelve datos que no
  coinciden con su hash. Ver [`fuzz/README.md`](../fuzz/README.md).
* Un error sembrado en cada uno (sacar W^X, sacar `validate`, aceptar
  saltos de secuencia, indexar sin verificar el FDT, no comparar el hash
  de los datos) lo encuentra el fuzzer en menos de 10 segundos.
* La CI corre un minuto por objetivo y guarda el corpus entre corridas.
  `caos`, el fuzzer de syscalls dentro de QEMU, ya usaba una semilla
  distinta en cada corrida.

## Scheduler: sin lock para las cells sin reserva (hecho)

* El scheduler tomaba el lock de la cuenta de cada hilo listo que
  revisaba, y el del hilo que salía, aunque la cell no tuviera reserva de
  CPU (la mayoría). Ahora la cuenta guarda una copia atómica de su reserva,
  que solo cambia con el lock tomado: sin reserva, `cpu_in_reserve` y
  `cpu_charge` contestan sin el lock. En QEMU sin KVM, el benchmark de IPC
  no cambia de forma medible (con pocos hilos listos el lock es barato).
* La reserva que vuelve al supervisor cuando muere una hija cuenta recién
  desde el período siguiente, como en `Cpu.lean` (`left` solo baja dentro
  de un período). Antes, una cuenta que todavía no había corrido en el
  período lo empezaba con la reserva de la hija sumada, y la suma de lo que
  quedaba podía pasar del tiempo que quedaba.
* ktest `cuotas: la reserva de CPU al repartir y al morir`. Cuatro
  mutaciones lo rompen: no actualizar la copia al repartir, al morir una
  hija o al crear la cuenta, y no cerrar el período al recibir la reserva.
* Las cells de la prueba se arrancaban desde el hilo idle, que solo corre
  con la cola vacía: con las `acaparadora` girando, el resto esperaba a que
  terminaran las primeras, y `puntual` competía con 4 y no con 6. Ahora las
  arranca un hilo del kernel (también en la demo). Con las 6, `puntual`
  corre unas 540 milésimas; sin reservas, unas 125.

## IOMMU en x86_64 (VT-d) (hecho)

* Modelo primero: `Nsos/Iommu.lean`. Cada dispositivo tiene un dominio con
  los objetos que el kernel creó para él, y una IOTLB aparte.
  `dma_only_own`: lo que el IOMMU deja pasar es un marco de un objeto creado
  para ese dispositivo; nunca del kernel, libre, de una cell, de
  `mem_create` ni de otro dispositivo. Cuatro mutaciones lo rompen.
* ACPI: Limine entrega el RSDP; `kcore::acpi` lee RSDP, RSDT/XSDT y DMAR
  sin confiar en el firmware (Kani y fuzz `acpi`). `kcore::vtd` arma las
  entradas de las tablas de VT-d (Kani).
* El kernel prende la traducción al arrancar con todos los dominios vacíos.
  `pci::Device::dma_obj` crea un objeto de DMA y lo mapea en el dominio del
  dispositivo (con la dirección física como dirección de DMA, así los
  drivers no cambian). Al terminar una cell, los objetos que solo seguían
  vivos por un dominio salen de él, se vacía la IOTLB y recién ahí se
  liberan, junto con las tablas que quedaron vacías.
* Prueba en QEMU (`intel-iommu` y el dispositivo `edu`, caso `iommu` del
  smoke): copiar entre sus objetos funciona, leer y escribir memoria del
  kernel queda bloqueado con el fallo registrado, y un objeto soltado deja
  de alcanzarse. Seis mutaciones la rompen (no prender la traducción,
  contexto en paso directo, no mapear, la hoja en otro nivel, no vaciar la
  IOTLB al soltar, liberar sin quitar del dominio).
* De paso: la sección `.got` quedaba después de `__kernel_end` y el kernel
  no la mapeaba; con la imagen un poco más grande, imprimir números
  grandes antes de cierto punto del arranque terminaba en un fallo de
  página. Ahora va con los datos.

## Remapeo de interrupciones de VT-d (hecho)

* Modelo primero: `Nsos/IntRemap.lean`. Con el formato compatible bloqueado
  y entradas que solo aceptan al IOAPIC de origen, ningún otro dispositivo
  dispara interrupciones, y lo que llega es un vector de las líneas (nunca
  una excepción ni el de las syscalls). Cuatro mutaciones lo rompen.
* Kernel: cola de invalidación (la caché de entradas de remapeo no se
  invalida por registros), tabla de remapeo con una entrada por línea del
  IOAPIC (origen sacado de la DMAR) y el IOAPIC en formato remapeable.
  `kcore::vtd` arma las entradas, los descriptores y el formato del IOAPIC
  (Kani `irte_any`, `ioapic_remapped_any`).
* Prueba en QEMU (`intremap=on`): un índice sin entrada queda bloqueado, la
  MSI de `edu` con el índice de una línea del IOAPIC queda bloqueada por el
  origen, y el arranque completo (caso `boot-iommu`) recibe las
  interrupciones de los drivers por la tabla. Tres mutaciones la rompen. El
  IOMMU de QEMU no implementa `CFI` ni pone el origen en el DMA de `edu`:
  esas dos partes quedan cubiertas por el modelo y Kani.

## SMMUv3 en ARM64 (hecho)

* El mismo diseño y el mismo modelo que VT-d (`Nsos/Iommu.lean`). El SMMU
  sale del device tree (`arm,smmu-v3` y el `iommu-map` del controlador
  PCI, Kani `sid_map_any`). Tabla de streams lineal con todo inválido; por
  dispositivo, un descriptor de contexto con tablas de etapa 1 armadas con
  el `AddressSpace` de ARM64 (el mismo codec verificado contra el modelo de
  la MMU). `kcore::smmu` arma STE, CD y comandos (Kani `ste_any`, `cd_any`,
  `queue_any`).
* En ARM las MSI son escrituras en el doorbell del GIC y pasan por las
  mismas tablas: no hace falta una tabla de remapeo aparte.
* Prueba en QEMU (`-M virt,iommu=smmuv3` y `edu`, casos `iommu` y
  `boot-iommu` de `make smoke-arm`): las mismas que en x86_64 más una MSI
  al doorbell del GICv2m, bloqueada. Cuatro mutaciones la rompen (entrada
  en paso directo, no prender el SMMU, soltar sin invalidar, mapear el
  doorbell); la última muestra que con el doorbell mapeado la MSI sí
  llega.
* La Raspberry Pi 4 no tiene SMMU delante de sus dispositivos: ahí el DMA
  sigue sin restricciones.

## Raspberry Pi 4: preparación (hecho)

* `make rpi4` (`tools/build-rpi4.sh`) arma la SD: el firmware UEFI de
  pftf/RPi4 (versión fija, SHA-256 comprobado si se da), Limine y nsos, como
  carpeta y como imagen con MBR. Se asegura de que `config.txt` tenga el
  PL011 en los pines (`enable_uart=1`, `dtoverlay=miniuart-bt`).
* Caché de instrucciones en ARM64: al cargar el código de una cell, el
  kernel ahora limpia la caché de datos y vacía la de instrucciones. QEMU no
  lo simula; en la Pi, sin esto, una cell podía ejecutar código viejo.
* La consola: el kernel saltea los PL011 con `status = "disabled"`.
  Probado contra el device tree real de la Pi 4 (PL011 en `0xfe201000`,
  GIC-400 en `0xff841000`/`0xff842000`, sin PCI genérico ni SMMU) y con una
  prueba de una consola como la de la Pi.
* Guía en [raspberry-pi.md](raspberry-pi.md). Falta la prueba en la placa.

## Consola interactiva (hecho)

* Primer paso hacia SSH desde nsos. Modelo primero: el contrato `terminal`
  es un flujo (`Contract.terminal_is_stream`), así valen las propiedades ya
  demostradas de los flujos; el kernel manda sin esperar y descarta.
* El kernel lee el puerto serie (COM1 en x86_64, el PL011 en ARM64) cada
  10 ms en un hilo y manda lo que llega por el canal `terminal`; escribe tal
  cual lo que la cell le manda. Solo la cell que tiene la terminal lee el
  teclado y escribe sin el prefijo `[nombre]` de `debug_log`.
* Cell `consola`: edición mínima (letras, borrar, Enter) y los comandos
  `ayuda`, `eco`, `tiempo`, `limpiar` y `salir`. Arranca en la demo (la
  Raspberry Pi) y sola con `test-consola`.
* `tools/terminal-test.py` (en `make smoke` y `make smoke-arm`) teclea por el
  serie y comprueba las respuestas. Escribir la salida con prefijo o
  cambiar la tabla del contrato lo hace fallar.
* De paso: el test negativo de PAN (`test-smap-fault` en ARM64) cambiaba la
  mitad baja y después imprimía; si en el medio el scheduler pasaba a otro
  hilo del kernel, al volver la mitad baja era otra y la lectura daba «no
  presente» en vez del fallo de PAN (falló una vez). Ahora mapea y lee con
  las interrupciones apagadas.
* También: `store-test.sh` leía la última versión confirmada del log de un
  QEMU muerto con `kill -9`, y a veces la última línea quedaba cortada
  («versión 13» de «versión 1313»); con KVM la prueba falló así una vez.
  Ahora solo cuenta líneas completas (terminadas en `\r`).

## TCP/IP en una cell (hecho)

* Segundo paso hacia SSH. Modelo primero: contratos `eth` y `tcp_data`
  (flujos) y `tcp` (un pedido por vez, cota 1) en `Contract.lean`.
* `virtnet` gana un modo crudo (flujo `eth`), elegido por el contrato del
  canal de su cliente. Las tramas viajan en pedazos con número y etiqueta
  (`nsos_link::frag`): la primera versión solo marcaba primero y último, y
  la prueba unitaria mostró que perder un pedazo del medio armaba una trama
  corrupta; la segunda, solo con número, Kani mostró que podía pegar el
  principio de una trama al final de la siguiente. Con número y etiqueta,
  `lossy_any` pasa y las dos mutaciones la rompen.
* Al principio las tramas eran de 224 bytes (un mensaje), confiando en el
  MSS que anuncia la pila; la prueba mostró que la red de usuario de QEMU
  no lo respeta y manda segmentos de 618 bytes. Por eso los pedazos.
* Cell `red` (pila de `crates/tcpip`, smoltcp sin heap): conexiones
  salientes, manda a sus clientes sin esperar y sin perder. Comando `tcp` en
  la consola. Ver [red.md](red.md).

## Números al azar (hecho)

* Tercer paso hacia SSH (las claves de sesión necesitan números que nadie
  pueda adivinar). Syscall nueva `random` (número 4): hasta 256 bytes por
  llamada; `nsos_rt::random_bytes` y `random_u64` la usan en las dos
  arquitecturas (antes `random_u64` era `rdrand` en x86_64 y nada en ARM64).
* Generador: HMAC_DRBG con SHA-256 (NIST SP 800-90A) en `kcore::drbg`,
  probado contra los 480 vectores del NIST. Kani demuestra que sin
  instanciar no entrega nada ni toca la salida (`unseeded_gives_nothing`),
  que después de 2^20 pedidos exige resembrar (`generate_limits`) y que la
  cuenta de entropía nunca acredita más de 8 bits por byte (`entropy_any`).
  Cinco mutaciones (sacar cada control) las hacen fallar.
* Fuentes: `rdseed` y `rdrand` en x86_64; en ARM64, `RNDR` si la CPU lo
  tiene, la semilla del firmware y el RNG200 de la Raspberry Pi 4 (sin
  probar en la placa). Sin 256 bits, `random` devuelve `Unsupported`; el
  arranque con `sin-azar` lo comprueba en `make smoke` y `make smoke-arm`.
* El nonce del enlace entre máquinas sale ahora de `random`: el kernel ya
  no le pasa una semilla en la configuración (`arch::nonce_seed` se fue).
* De paso: con SHA-256 simbólico Kani no termina (una mutación corrió 11
  minutos con 4,5 GB). Para Kani, el HMAC es uno de juguete
  (`cfg(kani)`): lo que demuestra son las reglas del generador, y el HMAC
  de verdad lo prueban los vectores.

## SSH desde la consola (hecho)

* Último paso de la línea «SSH desde una consola de nsos»: `ssh
  usuario@ip [puerto]` en la consola ([ssh.md](ssh.md)).
* `crates/ssh`: la sesión del cliente sobre `sunset` 0.6 (sin heap, sin E/S
  propia): huella SHA-256 de la clave del servidor (como `ssh-keygen -lf`)
  que se pregunta cada vez, contraseña sin eco (tres intentos, el búfer a
  cero), shell con terminal y el escape `~.`. Probada en el host contra un
  servidor de sunset en memoria; Kani `base64_any` y `escape_any` (cuatro
  mutaciones); fuzz `ssh`.
* Cell `ssh`: corre la sesión con su terminal, la conexión TCP ya abierta y
  la configuración, nada más. La consola pide la conexión a `red`, la
  arranca con la imagen que le da el kernel (slot 3, solo si hay red) y le
  hace de kernel: el teclado sin esperar, lo que escribe tal cual.
* `nsos-rt`: `memory` (búferes grandes en objetos `Memory`, la pila es de
  64 KiB) y el backend `custom` de `getrandom` con la syscall `random`.
* La criptografía de las cells se compila sin SIMD (`tools/cell-rustflags`):
  las cells son *soft-float*, el kernel no guarda registros SSE/NEON, y con
  SIMD rustc además se cae al compilar para `x86_64-unknown-none`.
* `tools/ssh-test.py` (en `make smoke` y `make smoke-arm`): un servidor
  paramiko en el host; clave rechazada, contraseñas malas, la buena con la
  shell y `~.`, y el servidor que cierra. Aceptar la clave sin preguntar,
  ignorar `~.` o mostrar la contraseña lo hacen fallar (también en el host).

## DHCP y DNS (hecho)

* `red` pide la dirección por DHCP cuando la configuración del kernel trae
  `0.0.0.0` (ahora siempre): en QEMU toma 10.0.2.15/24, la puerta de enlace
  y el servidor DNS. Una dirección distinta de cero sigue siendo fija. Los
  pedidos que llegan antes de tener dirección esperan, con su plazo.
* Modelo primero: el contrato `tcp` suma `Resolve` → `Resolved` o
  `Unresolved` (`Contract.tcp`, cota 1, un pedido por vez de la clase que
  sea). Dos mutaciones (`tcpResolveNoWait`: sin esperar la respuesta, sin
  cota; `tcpResolveNondet`: una respuesta con dos destinos) hacen fallar el
  control, también en Rust.
* `crates/tcpip`: los clientes DHCP y DNS de smoltcp (`socket-dhcpv4`,
  `socket-dns`), `Net::resolve`, `lookup`, `cancel_resolve` y `ipv4`, y
  `valid_name`. Probada en el host contra un router de mentira (ARP, DHCP
  y DNS). La semilla de la pila sale ahora de la syscall `random`: antes era
  cero, así que los números de secuencia de TCP y, con DNS, los
  identificadores de las consultas eran previsibles.
* Consola: `dns <nombre> [servidor]`, y `tcp` y `ssh` aceptan nombres.
* `terminal-test.py`: DHCP con el servidor de QEMU y un servidor DNS propio
  en el host (puerto 53, que en la CI se habilita con `sysctl`).
* De paso: el primer intento puso el nombre antes del servidor en
  `Resolve`, y `red` descartaba el pedido sin contestar (un `Bytes` tiene
  que ir al final del mensaje: toma el resto). Lo encontró la prueba en
  QEMU; la consola quedaba esperando. Ver [red.md](red.md).

## Reloj fino como derecho y listas de espera cobradas (hecho)

Dos huecos chicos del [modelo de amenazas](amenazas.md).

* Reloj (punto 1, canales laterales): sin la capacidad `Clock`,
  `clock_monotonic` da el tiempo redondeado hacia abajo a 1 ms
  (`kcore::clock::coarse`); con una capacidad `Clock` con `READ`, en
  nanosegundos; con otro handle, un error. `Clock` es un tipo de objeto
  nuevo (7) que crea solo el kernel al arrancar; lo reciben `puntual` (mide
  huecos de 200 µs) y `bench`. Las demás cells usan `clock_ns` tal cual: sus
  plazos son de milisegundos (`red` cuenta los de TCP, DHCP y DNS en
  milisegundos enteros, así que no cambia nada). El contador de la CPU deja de leerse desde
  las cells: CR4.TSD en x86_64 (`rdtsc` da #GP); en ARM64 ya lo impedía
  `CNTKCTL_EL1` = 0. Modelo `Clock.lean` (monotonía, granos enteros, el
  valor fino solo con la capacidad); Kani no termina con el resto de 64
  bits, así que sobre `u64` lo comprueban tests en el host. La cell `reloj` lo prueba en QEMU (con la
  capacidad, sin `READ`, y leyendo el contador, que la termina); `intruso`,
  los abusos sin capacidad.
* Listas de espera (punto 4): cada registro en la lista de espera de un
  extremo de canal, de una cell o de una línea de interrupción
  (`kernel/src/waitlist.rs`) se cobra a la memoria del kernel de la cell
  que espera, y el despertar lo devuelve (también si la cell ya murió: va a
  su supervisor). Sin cuota, `wait` y las syscalls que duermen devuelven
  `NoMemory` sin dormir: paso nuevo `fail` en `Wait.lean`, con el mismo
  invariante. ktest `cuotas: las listas de espera se cobran y se
  devuelven`.

## *Handoff* en `channel_call` (hecho)

Primera mitad del hito "Handoff y SMP" de la [hoja de ruta](hoja-de-ruta.md).

* Antes, el servidor que despertaba un `channel_call` se ponía al final de
  la cola de listos y el cliente, al bloquearse esperando la respuesta, le
  pasaba la CPU al primero de la cola. Ahora `channel_call` arma un
  *handoff* (`sched::handoff_arm`): el primer hilo que despierta el pedido
  es el destino, y cuando el cliente deja la CPU corre él, aunque no sea el
  primero de la cola.
* El handoff no se salta las reservas de CPU: la elección la hace
  `nsos_kcore::sched::pick`, y un servidor sin reserva no se adelanta a una
  cell que la tiene. Modelo antes del código: `pick` y `tick_pick` en
  `Cpu.lean` (la elección es un paso válido del período, así que
  `reserved` sigue valiendo; mutación: no mirar la reserva del destino).
  Kani sobre el código real: `pick_respects_reserves`, con la misma
  mutación.
* ktest `handoff: channel_call le pasó la CPU al servidor` (`cliente` le
  pide a `contador` con `channel_call`), y la línea final de la prueba
  cuenta los handoffs.

## SMP con un lock grande (hecho)

Segunda mitad del hito "Handoff y SMP" de la [hoja de ruta](hoja-de-ruta.md).

* El kernel arranca los demás núcleos con el pedido MP de Limine (hasta 8;
  `nosmp` usa uno solo). Cada núcleo tiene su hilo *idle*, su timer y su
  lugar en el scheduler (`sched::PerCpu`: hilo actual, zombie, comienzo de
  la porción); la cola de listos es una sola. Las cells corren en paralelo.
* El kernel corre en un núcleo a la vez: un **lock grande** (`kernel/src/smp.rs`,
  un ticket lock con dueño) se toma al entrar al kernel y se suelta solo al
  volver a una cell, **después** de pasar a la pila del hilo elegido, o en
  el hilo *idle* antes de detener el núcleo. Así siguen valiendo todas las
  invariantes de un núcleo (estructuras sin lock propio, interrupciones
  apagadas como exclusión). Las excepciones son trabajo lento que solo toca
  datos con lock propio, y lo hace sin el lock (`smp::unlocked`): el hilo de
  la consola al escribir en el UART, y `mem_create` al buscar y poner a cero
  los marcos. Con el lock tomado frenaban las syscalls de las cells de los
  otros núcleos: la prueba de `puntual` lo mostró en KVM (el UART) y en
  ARM64 emulado (ktest midió `mem_create` de 1 MiB de hasta 185 ms, y 213 de
  más de 10 ms). También lo frenaba la búsqueda de marcos contiguos del
  allocador, con las interrupciones apagadas en su lock: ktest mide el
  tramo más largo con interrupciones apagadas por un `IrqSpinLock` y dónde
  se tomó, y marcaba 140 ms; ahora busca de a palabras (`last_used`).
  La consola, por su lado, escribe hasta 512 bytes antes de volver al lock
  grande: de a 16, en KVM se atrasaba tanto que la prueba del almacén con
  `kill -9` vio el disco 142 versiones por delante del log. Y el contador
  de bytes del UART que usa ktest para ver que `debug_log` no escribe es
  por núcleo: el global contaba lo que la consola escribía en el otro.
  Y un núcleo que vuelve
  a un hilo del kernel le cede el lock a otro que lo espera
  (`nsos_smp_yield`): si no, uno que corría hilos del kernel seguidos no lo
  soltaba nunca (la CI midió esperas de 261 ms). Modelo antes del código: `Smp.lean`
  (`stacks_exclusive`: nunca corren dos núcleos sobre la pila de un mismo
  hilo; `ready_free`: un hilo de la cola no es el actual de ningún núcleo).
  Mutaciones: soltar el lock antes de cambiar de pila, o elegir sin el lock.
* x86_64: un TSS (y una pila de doble fallo) por núcleo, y una página por
  núcleo en `.kpti_data` con las variables de KPTI y su pila de entrada. El
  stub de interrupción la encuentra por el selector de su TSS (`str`), y
  hay un stub de `syscall` por núcleo (sin `swapgs`). PCID: cada núcleo
  tiene sus lugares, y desmapear o liberar una raíz los marca para vaciar
  en todos (`asid::invalidate_all`, `forget_all`; Kani:
  `smp_switch_is_safe`, con la mutación de no marcar los otros núcleos).
* ARM64: el índice del núcleo en `TPIDR_EL1`; cada núcleo carga los
  registros del MMU del BSP antes de tocar su pila, y habilita su interfaz
  del GIC y su timer (PPI 27).
* Las interrupciones de dispositivos siguen yendo al núcleo 0, y los ticks
  que miden el tiempo son los del núcleo 0.
* QEMU corre con `-smp 2` en las dos arquitecturas: el arranque exige `smp:
  2 de 2 núcleos en marcha`, ktest suma `smp: los hilos corren también en
  otros núcleos` y exige que las cells hayan corrido en más de un núcleo; el
  caso `sin-azar` corre con `nosmp`.

## Configuración de red fija y comando `red` (hecho)

* La línea de comandos del kernel acepta `ip=a.b.c.d/n[,puerta]` (sin
  DHCP) y `dns=a.b.c.d` (ese servidor aunque DHCP dé otro). El kernel la
  pasa a `red` en el formato de `nsos_abi::netcfg` (14 bytes, una sola
  codificación por configuración), que reemplaza a los 13 bytes en cero de
  antes. Un valor mal escrito se avisa y no se usa.
* Modelo primero: el contrato `tcp` suma `Info` → `Config` (estado
  `Asking`, cota 1). La mutación `tcpInfoWhileConnecting` (pedir `Info`
  con un `Connect` en vuelo) hace fallar el control, también en Rust; y
  `tcp_check` falla si `Config` vuelve a `Asking` o va a `Resolving`.
* Kani: cuatro pruebas de `netcfg` (ida y vuelta, una sola codificación,
  texto de las direcciones). Tres mutaciones las hacen fallar.
* Consola: `red` muestra la dirección, la puerta de enlace y el servidor
  de nombres, y si vino cada uno por DHCP o es fijo.
* `tools/dns-test.py` (en `make smoke` y `make smoke-arm`): DHCP con
  `dns=`, y `ip=` sin DHCP ni servidor de nombres. Tres mutaciones en el
  kernel y en `red` la hacen fallar. Ver [red.md](red.md).

## `known_hosts` para SSH (hecho)

* La consola guarda la huella SHA-256 de la clave de cada servidor SSH
  (máquina y puerto) en el objeto `known_hosts` del almacén. Una clave
  conocida pasa sin preguntar; una nueva se muestra y se pregunta (s/n); una
  que cambió se rechaza con un aviso y no se pregunta. `claves` lista las
  guardadas y `olvidar <máquina> [puerto]` borra una.
* Modelo primero: `KnownHosts.lean` (`known_only_same_key`: sin preguntar
  solo pasa la misma clave; `accept_sound`, `no_silent_change`: una
  entrada solo cambia porque alguien dijo que sí o la olvidó). Mutaciones:
  aceptar una clave cambiada, preguntar ante una clave cambiada y guardar
  una clave rechazada.
* Contrato `hostkey` (`Check` → `Accept` | `Reject`, cota 1): la cell
  `ssh` pregunta y la consola decide; la cell `ssh` no ve el almacén. La
  mutación `hostkeyNoWait` (mandar otro `Check` sin respuesta) hace
  fallar el control.
* Kani sobre la tabla (`crates/ssh/src/known_hosts.rs`): buscar después de
  agregar o borrar, la clasificación y que `decode` acepte solo lo que
  `encode` produce.
* El almacén ya no gira con `yield`: espera en sus raíces y handles. Sus
  raíces 4 y 5 son opcionales, y el kernel arranca virtio-blk y el almacén
  también con la consola (`boot_store`), con la raíz del dueño 1 para ella.
  Sin disco, la consola sigue y guarda las claves solo en memoria.
* `tools/ssh-test.py` arranca dos veces con el mismo disco: rechazar la
  clave, aceptarla, verla en `claves` después de reiniciar, cambiar la clave
  del servidor (aviso, sin preguntar ni autenticar), `olvidar` y aceptar la
  nueva. Ver [ssh.md](ssh.md).

## Apropiación con dos núcleos (hecho)

* La prueba `scheduler: apropiación` falló una vez en la CI (un hilo no
  corrió en 5 s). Repetida con la consola escribiendo, fallaba casi
  siempre: con cuatro hilos del kernel en dos núcleos (los tres de la
  prueba y la consola), uno no corría nunca. El núcleo que esperaba el lock
  grande en la salida ya había elegido su hilo; al recibir el lock tenía un
  tick pendiente, y el hilo volvía al fondo de la cola sin correr, o el
  núcleo volvía a ceder el lock enseguida. Con el orden fijo de la cola, le
  tocaba siempre al mismo.
* Corrección: si el timer llega apenas después de que el núcleo recibió el
  lock de vuelta en `nsos_smp_yield` (el tick estaba pendiente), el hilo
  vuelve al frente de la cola (`sched::tick`) y esa salida no cede el lock
  (`smp::keep_once`): el hilo corre hasta el tick siguiente. `yield` y las
  demás salidas ceden como antes (una primera versión que no cedía durante
  medio tick rompía la alternancia de `yield` entre dos hilos).
* La prueba usa cuatro hilos (así se ve aunque la consola no escriba) y los
  crea con las interrupciones apagadas: corre en el hilo *idle* del núcleo
  0, y si el timer la sacaba a mitad de camino, el último hilo no llegaba a
  existir antes del plazo.
* `scheduler: 50 hilos terminan y se liberan` medía el heap de partida a
  veces con la pila de un hilo de calentamiento todavía sin liberar, y a
  veces sin ella; y el calentamiento (un hilo) no hacía crecer la lista de
  hilos ni la cola. Ahora calienta con 50 hilos y espera unos ticks antes de
  medir.
* Prueba negativa: sin la corrección, la prueba nueva falla en todas las
  repeticiones en x86_64, con TCG y con KVM (un hilo no corre nunca).

## Avisos entre núcleos (hecho)

Primera de las mejoras de SMP de la [hoja de ruta](hoja-de-ruta.md).

* Antes, un hilo despertado quedaba en la cola hasta que algún núcleo
  pasara por el scheduler: si el que lo despertaba seguía con lo suyo, un
  núcleo ocioso lo tomaba recién en su próximo tick (hasta 10 ms).
* Ahora, cuando quedan hilos listos (al despertar uno, al crear uno, o al
  terminar de elegir con alguno de más en la cola), el scheduler le manda
  una interrupción entre núcleos a un núcleo ocioso (`Scheduler::kick`). En
  x86_64 es una IPI fija del APIC local (vector `0xF0`, al ID que cada
  núcleo anota al prepararse); en ARM64, la SGI 0 del GIC (a la interfaz de
  CPU que cada núcleo lee de `GICD_ITARGETSR0`; `GICC_EOIR` recibe ahora el
  valor entero de `GICC_IAR`, que en una SGI lleva el núcleo que la mandó).
  El núcleo avisado entra al kernel como con cualquier interrupción y pasa
  por el scheduler.
* A quién avisar lo decide `nsos_kcore::sched::kicks` (Kani:
  `kicks_are_sound`): solo núcleos ociosos, ni el propio ni uno ya avisado
  que todavía no pasó por el scheduler, y no más que los hilos listos; si
  hay un núcleo ocioso sin avisar y un hilo sin núcleo avisado, se avisa a
  alguno. El destino de un *handoff* no genera aviso: corre en el núcleo de
  quien lo armó.
* El modelo de `Smp.lean` no cambia: el aviso es una interrupción más, que
  entra por la misma ruta (toma el lock grande antes de elegir).
* ktest suma `smp: un hilo despertado corre enseguida en un núcleo libre`:
  un hilo despierta a otro y espera sin el lock grande ni ceder su núcleo;
  mide cuánto tarda el otro en correr (mediana de 20 rondas, menos de un
  décimo de tick) y que los avisos se mandan y llegan.

## Interrupciones repartidas entre núcleos (hecho)

Segunda de las mejoras de SMP de la [hoja de ruta](hoja-de-ruta.md).

* Antes, todas las líneas de interrupción de dispositivos iban al núcleo 0
  (el IOAPIC al APIC del BSP, el GIC a la interfaz de CPU 0): con varios
  drivers, un solo núcleo entraba al kernel por todas.
* Ahora cada línea va a un solo núcleo, elegido al entregársela a un
  driver (`irq::claim`): entre los núcleos en marcha, el que menos líneas
  atiende y, a igual cantidad, el de índice más alto (la primera línea va
  a un secundario). La cuenta está en `nsos_kcore::irq::IrqSpread` (Kani:
  `spread_picks_least`: el elegido está en marcha y era el de menos
  líneas, solo cambia su cuenta, y soltar la línea la deja como antes).
  La línea queda en su núcleo hasta que se suelta.
* x86_64: la entrada del IOAPIC apunta al ID del APIC local del núcleo
  (el que anota cada núcleo al prepararse); con el remapeo de
  interrupciones del IOMMU, se reescribe la entrada de su tabla
  (`iommu::route_ioapic_pin`). ARM64: `GICD_ITARGETSR` con el bit de la
  interfaz de CPU del núcleo. En los dos casos el destino se fija con la
  línea enmascarada y recién después se habilita.
* El modelo de `Irq.lean` no cambia: el núcleo que recibe la interrupción
  entra al kernel como con cualquier otra (toma el lock grande), así que
  `on_irq`, `irq_ack` y `wait` siguen serializados.
* ktest suma `las interrupciones llegaron al núcleo de su línea` y, con
  varios núcleos, `SMP: las interrupciones de dispositivos no van todas al
  núcleo 0` (la línea de `virtcon` va al núcleo 1), y muestra cuántas
  atendió cada núcleo.

## Locks más finos (hecho)

Última de las mejoras de SMP de la [hoja de ruta](hoja-de-ruta.md). Las
mediciones de ktest (`lock grande con las cells`) mostraban dónde se notaba
el lock grande: un núcleo lo tenía hasta 22-24 ms en x86_64 emulado y hasta
76-86 ms en ARM64 emulado, y la búsqueda de marcos contiguos apagaba las
interrupciones del núcleo hasta 75 ms en ARM64.

* Un hilo en `smp::unlocked` (la consola mientras escribe en el UART,
  `mem_create` mientras busca y pone a cero marcos) soltaba el lock grande,
  pero apenas lo interrumpía el timer la ruta de entrada lo volvía a tomar
  y el hilo seguía con él hasta terminar. Ahora el hilo marca que corre sin
  el lock (por núcleo; el scheduler guarda la marca en el hilo si lo saca
  y la devuelve al núcleo que lo reanuda), y la ruta de salida hacia él lo
  suelta otra vez (`nsos_smp_yield`, sobre la pila del hilo, como pide
  `Smp.lean`; el modelo no cambia).
* La búsqueda de marcos contiguos (`pmm::alloc_contiguous`) va por tramos
  de 64 comienzos (`FrameBitmap::alloc_contiguous_from`, Kani:
  `alloc_contiguous_from_small`) y suelta el lock del allocador, que apaga
  las interrupciones, entre tramo y tramo.
* ktest suma `smp: un hilo sin el lock grande no lo retoma al volver de
  una interrupción`: gira tres ticks dentro de `unlocked` y mira que su
  núcleo no tenga el lock en ninguna muestra.
* En el CI, la tenencia máxima bajó a 17-20 ms en x86_64 emulado y a 14 ms
  en ARM64 emulado, y las interrupciones apagadas por un lock, a menos de
  2,5 ms. Las tenencias largas que quedan se sueltan al ceder el lock en
  el scheduler.

## La Ethernet de la Raspberry Pi 4: el driver `genet` (hecho, sin probar en la placa)

Primer paso del hito de la Raspberry Pi 4. La Pi 4 no tiene PCIe genérico
ni virtio, así que su red necesita un driver para la GENET v5 de Broadcom
(con el PHY BCM54213PE). Detalle en [red.md](red.md).

* El kernel encuentra la GENET en el device tree (`platform::genet`, con
  tests sobre el árbol de la Pi 4) y, sin virtio-net, arranca la cell
  `genet` con los registros, 96 KiB de memoria de DMA sin caché debajo de
  `0xFC000000`, la configuración y la interrupción, y `red` encima como
  siempre.
* `IoPorts` puede ser un rango de registros de memoria: la cell los lee y
  escribe con `ioport_read`/`ioport_write` (alineados, de 1, 2 o 4 bytes;
  Kani `mmio_access_in_range`), y el kernel hace el acceso con barreras.
* Sin IOMMU en la Pi, el kernel revisa cada escritura de la cell a la
  placa: los descriptores solo apuntan a su memoria de DMA y los búferes
  miden hasta 2 KiB (`kcore::dmaguard`, Kani `guard_any` y
  `every_descriptor_addr`, ktest). La memoria de DMA no se libera nunca.
* La lógica del driver está en `crates/genet` (sin `unsafe`) y se prueba en
  el host contra un modelo de la placa y del PHY; Kani: `rx_frame_any`,
  `ring_any`, `config_any`.
* QEMU no emula la GENET, así que lo que falta es la prueba en la placa
  ([raspberry-pi.md](raspberry-pi.md), paso 5).

## Las colas de canal, comprobadas contra el modelo (hecho)

Hasta ahora nada comprobaba que el IPC del kernel siguiera al modelo `Sys`
de Lean: la lógica de colas vivía en `kernel/src/cell.rs`, mezclada con el
scheduler.

* La lógica de colas de un canal pasa a `kcore::channel` (sin `unsafe`, con
  tests en el host y Kani: `send_any`, `recv_any`, `wait_any`,
  `close_any`). El kernel la usa bajo el lock del canal y se queda con lo
  que necesita el scheduler (dormir y despertar hilos). Cada cola es un
  anillo de `QUEUE_LIMIT` lugares que se reserva al crear el canal (ya se
  cobraba en `CHANNEL_KMEM`): antes era un `VecDeque` que crecía al
  encolar, así que un envío podía pedir memoria con el lock tomado.
* `tracegen` genera escenarios del modelo del IPC (`ipc_model.trace`) y el
  test `ipc_model` los repite sobre la `CSpace`, `kcore::channel` y
  `kcore::ipc_gc` reales, paso a paso (ver `verification/lean/README.md`).
* Diferencia encontrada y corregida: `recv` sacaba el mensaje antes de
  saber si sus capacidades entraban en el CSpace del receptor, y si no
  entraban lo devolvía al frente después de soltar el lock. Eso despertaba
  emisores de más y, con varios receptores del mismo extremo, podía pasar
  `QUEUE_LIMIT` o desordenar la cola. Ahora el mensaje se saca solo si
  entró, como en el modelo.
