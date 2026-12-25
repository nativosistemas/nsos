# Modelo de amenazas

Qué protege nsos, contra quién, con qué mecanismo y qué **no** protege. Es
un prototipo de investigación en QEMU: la lista de lo que falta es parte del
resultado, no una nota al pie.

## Activos y adversario

**Activos**: la integridad y confidencialidad de la memoria del kernel y de
cada cell, las capacidades de cada cell (quién puede hablar con quién y qué
puede hacer), y la disponibilidad del kernel.

**Adversario principal**: una cell arbitraria, con código nativo cualquiera
(no necesariamente escrito en Rust seguro: la imagen ELF puede venir de
cualquier compilador o estar hecha a mano). Puede hacer cualquier syscall con
cualquier argumento, en cualquier orden, desde cualquier estado.

**Fuera del modelo** (por ahora): el bootloader y las imágenes que carga
(se confía en ellos), el hardware y el hipervisor, y un atacante con acceso
físico.

## Qué se garantiza y cómo

| Propiedad | Mecanismo | Evidencia |
|---|---|---|
| Una cell no lee ni escribe memoria del kernel ni de otra cell | Tablas de páginas propias por cell; la mitad alta sin bit USER; W^X en kernel y cells; `mem_unmap` solo quita un objeto entero mapeado por la cell | `intruso` (lectura del kernel → #PF), `fragil`, `desmapeo` (página desmapeada → #PF, y 9 rangos rechazados); ktest de W^X; Lean: `Mem.step_iso`, `Mem.never_maps_foreign`, `Mem.unmap_removes`, `Mem.unmap_only_shrinks`; Kani: `map_then_translate`, `user_range_stays_low`, `unmap_target_exact`; el allocador de marcos nunca entrega un marco ocupado ni libera uno libre (`alloc_any`, `free_any`, `last_used_any`, `next_start_any`, `mark_any`, `alloc_contiguous_small`), así que dos cells no comparten un marco por error del allocador |
| Las cells están selladas: una cell solo ejecuta el código de su imagen ELF; no genera código ni toca el código de otra | Las páginas ejecutables salen solo de `cell::spawn` (segmentos del ELF: nunca W+X, sin solaparse, debajo de la pila de usuario, un marco nuevo por página). `EXEC` no es un derecho de un objeto `Memory` y `mem_map` lo rechaza (`kcore::paging::map_request`), así que todo objeto se mapea NX: W^X vale por marco, no solo por mapeo. No hay syscall que cree una imagen ni que cambie permisos | Lean: `Mem.step_sealed`, `Mem.exec_is_own_code`, `Mem.code_never_writable`, `Mem.obj_never_exec`; contraejemplo `Mem.exec_obj_breaks` (el `mem_map` de antes: el mismo objeto RW y RX); 3 mutaciones lo rompen. Kani: `map_request_never_exec`; del validador ELF, `segment_any` (nunca W+X, en páginas de usuario, datos dentro del archivo), `overlaps_any_sound` (sin solapes) y `check_entry_any` (7 mutaciones las rompen). QEMU: `sellada` (pedir RX o RWX, también con una copia de la capacidad, se rechaza; saltar a una página que escribió → #PF o instruction abort; si el kernel la mapeara sin NX, ejecuta lo que escribió y ktest falla); `intruso`: `mem_map` RX y RWX; fuzz `elf`: lo que acepta `elf::parse` cumple esas reglas |
| El kernel no puede ser engañado para tocar memoria ajena en nombre de una cell | `usercopy` traduce cada página con las tablas de la cell y exige USER (y WRITABLE); nunca desreferencia punteros de usuario | `intruso`: punteros al kernel y a código propio; `caos`: 50 000 syscalls al azar; fuzz `msg`: `Message::from_bytes` sobre cualquier mensaje |
| …y eso lo hace cumplir la CPU | **SMAP**: el kernel no puede acceder a páginas de usuario; **SMEP**: no puede ejecutarlas. `AC` se limpia en cada entrada (SFMASK y `clac`). En ARM64: **PAN** (se repone en cada excepción) y **PXN** en toda página de cell | `test-smap-fault`: una lectura directa del kernel a una página de usuario termina en #PF (en ARM64, en un permission fault) |
| En ARM64, lo que ve el kernel es lo que hace cumplir la MMU | Codec entre entradas neutras y descriptores ARM64 (`kcore::paging_arm64`); `TCR_EL1` con permisos jerárquicos y sin PBHA; `SCTLR_EL1.WXN` | Kani: `codec_roundtrip`, `hw_agrees_with_view`, `map_then_hw` contra un modelo de la MMU escrito desde el manual (4 mutaciones las rompen); `intruso`, `fragil` y `test-wx-fault` en QEMU `virt` |
| Una cell sin la capacidad `Clock` no mide tiempos con más resolución que 1 ms con el reloj del kernel ni con el de la CPU | `clock_monotonic` sin capacidad redondea hacia abajo a un múltiplo de `CLOCK_COARSE_NS` (`kcore::clock::coarse`); con una capacidad `Clock` con `READ` da nanosegundos, y cualquier otro handle es un error. El kernel crea esas capacidades solo al arrancar, para las cells que miden tiempos finos (`puntual`, `bench`). El contador de la CPU no se lee desde una cell: CR4.TSD en x86_64 (`rdtsc` → #GP) y `CNTKCTL_EL1` = 0 en ARM64 | Lean: `ClockModel.coarse_le`, `coarse_mod`, `coarse_mono`, `coarse_same_granule`, `coarse_whole_granules`, `fine_needs_clock`. Tests en el host de `kcore::clock` (Kani no termina con el resto de 64 bits). QEMU: `reloj` (con la capacidad, nanosegundos; una copia sin `READ`, `AccessDenied`; leer el contador → #GP o excepción de registro de sistema); `intruso` (sin capacidad, múltiplos de 1 ms; handles inválidos, de otro tipo o sin `READ`, error) |
| Una cell no frena el scheduler ni toca hardware de la CPU | x86_64: anillo 3 (sin `cli`, sin puertos fuera de `IoPorts`). ARM64: `SCTLR_EL1.UMA` = 0 (no enmascara IRQ), `CNTKCTL_EL1` = 0 (no toca timers), FP/SIMD deshabilitado | `dormilona` girando es terminada; `caos` |
| Un dispositivo solo hace DMA a los objetos que el kernel creó para él (x86_64 con VT-d; ARM64 con SMMUv3) | Un dominio del IOMMU por dispositivo, con los objetos de DMA que el kernel le asigna al entregárselos a su driver (la dirección física es la de DMA); el dominio guarda una referencia, así que un objeto no se libera mientras el dispositivo lo alcance, y al soltarlo se quita del dominio y se vacía la IOTLB antes de liberarlo. La DMAR de ACPI se lee con `kcore::acpi`, que no confía en el firmware | Lean: `IommuModel.dma_only_own`, `run_dma_only_own` (nunca el kernel, un marco libre, uno de una cell, uno de `mem_create` ni uno de otro dispositivo; 4 mutaciones la rompen). Kani: `entries_any`, `index_any` (formato de las tablas de VT-d), `rsdp_any`, `table_any`, `next_item_any`, `endpoint_any`. Fuzz `acpi`. QEMU (`intel-iommu` y `edu`): el DMA entre sus objetos funciona, leer y escribir memoria del kernel queda bloqueado (con el fallo registrado), un objeto soltado deja de alcanzarse y sus marcos vuelven (6 mutaciones lo rompen) |
| Un dispositivo no dispara interrupciones: solo el IOAPIC, con los vectores de sus líneas (x86_64, con remapeo de interrupciones de VT-d) | Remapeo prendido con `CFI` apagado (el formato compatible, que trae el vector en el mensaje, se bloquea); la tabla solo tiene una entrada por línea del IOAPIC, con el IOAPIC como único origen (`SVT`), y el IOAPIC manda mensajes remapeables. Las invalidaciones van por la cola de invalidación | Lean: `IntRemapModel.only_ioapic`, `device_silent`, `vector_in_range` (nunca una excepción ni el vector de las syscalls; 4 mutaciones las rompen). Kani: `irte_any`, `ioapic_remapped_any`. QEMU (`intremap=on`): un índice sin entrada queda bloqueado, la MSI de `edu` con el índice de una línea del IOAPIC queda bloqueada por el origen, y el arranque completo recibe las interrupciones del IOAPIC por la tabla (3 mutaciones lo rompen) |
| En ARM64, un dispositivo no dispara interrupciones por MSI ni alcanza memoria fuera de su dominio (SMMUv3) | Una tabla de streams lineal con todas las entradas inválidas (el SMMU aborta todo) y, por dispositivo con objetos, una entrada que traduce por la etapa 1 con un descriptor de contexto propio (ASID) y tablas del mismo formato que las de la CPU, armadas con el `AddressSpace` verificado; el dispositivo accede como EL0. Al soltar un objeto: se quita, se invalida por ASID y recién ahí se libera. El doorbell de MSI no está en ningún dominio | Lean: `IommuModel.dma_only_own` (el mismo modelo). Kani: `ste_any`, `cd_any`, `queue_any`, `sid_map_any`, y `hw_agrees_with_view` para las tablas. QEMU (`-M virt,iommu=smmuv3` y `edu`): DMA entre sus objetos sí, memoria del kernel no, un objeto soltado no, y una MSI al doorbell del GICv2m no; el arranque completo con el SMMU (4 mutaciones lo rompen) |
| Solo la cell de la consola lee lo que se teclea, y solo ella escribe en la consola sin el prefijo `[nombre]` | El teclado (el puerto serie) va por un canal con el contrato `terminal`, cuyo otro extremo el kernel le da solo a la cell `consola`; lo que manda una cell por `debug_log` sale siempre con su nombre adelante, y solo lo que llega por la terminal sale tal cual. El kernel manda las teclas sin esperar (si la cola está llena, las descarta) y descarta lo que llega fuera de protocolo | Lean: `Contract.terminal_is_stream` (las propiedades de los flujos) y el modelo de capacidades (`no_forging`). `contract_model`: la tabla de Rust es la del modelo. QEMU (`tools/terminal-test.py`, x86_64 y ARM64): se teclean comandos, se borran letras y la salida no lleva prefijo; escribirla con prefijo o cambiar la tabla lo hace fallar |
| Solo una cell con un canal de la cell `red` usa la red, y una conexión solo la usa quien tiene su canal | `red` es la única cell con el canal del driver (`virtnet`, o `genet` en la Raspberry Pi 4; flujo `eth`); pedir conexiones (y resolver nombres) es el contrato `tcp`, y cada conexión es un canal `tcp_data` propio. Las tramas viajan en pedazos con número y etiqueta: una trama con un pedazo perdido se descarta entera, nunca se mezcla con otra | Lean: `Contract.tcp_check` (un pedido por vez; sin esperar la respuesta, o con una respuesta de dos destinos, falla), `eth_is_stream`, `tcpData_is_stream` y el modelo de capacidades (`no_forging`). Kani: `frag::lossy_any` (con un canal que pierde pedazos cualesquiera, cada trama que sale es una de las enviadas; 2 mutaciones la rompen), `roundtrip_any`. Fuzz `tcpip` y `frag`. QEMU (`terminal-test.py`): la consola se conecta por TCP a un servidor del host y recibe una respuesta de varios segmentos; sin el canal `tcp`, «no hay red». DHCP y DNS no son una garantía: ver el punto 19 |
| Nadie fabrica ni amplía capacidades | Handles con generación; derechos que solo se atenúan; `GRANT` para moverlas | Lean: `no_forging`, `run_no_amplification`, `send_requires_grant`, `stale_handle_never_revives`; Kani sobre `kcore`; `intruso` |
| Ningún mensaje de un canal se pierde, se duplica ni se desordena, ninguna cola pasa de su límite y nadie queda dormido esperando algo que ya pasó | La lógica de colas de un canal está en `kcore::channel` (sin `unsafe`): un método por paso del modelo `Sys`, bajo el lock del canal. Cada cola es un anillo de `QUEUE_LIMIT` lugares que se reserva (y se cobra) al crear el canal: encolar nunca pide memoria. `recv` toma el CSpace antes que el canal (como `send`) y saca el mensaje solo si sus capacidades entraron. Cada extremo guarda una lista de quienes esperan; un envío, un `recv` o un cierre los despierta a todos | Lean: `Sys.step_msgInv`, `step_fate_final`, `step_wakeInv`, `run_inv`, `gc_keeps_reachable`, `step_no_leak`. Trazas derivadas del modelo (`ipc_model`): 81 escenarios de varias cells repetidos sobre la `CSpace`, `kcore::channel` y `kcore::ipc_gc` reales, con el mismo resultado y el mismo estado en cada paso. Kani: `send_any`, `recv_any`, `wait_any`, `close_any`. La unión con el scheduler y el conteo de referencias no entran en las trazas (ver `verification/lean/README.md`) |
| Una interrupción va solo al driver de su línea, no satura la CPU y no se pierde | Una línea, un dueño (`IrqClaims`); la capacidad `Irq` sin `GRANT` ni `DUPLICATE`; el kernel enmascara al entregar y solo `irq_ack` con `CONTROL` desenmascara; al morir el dueño la línea queda enmascarada | Lean: `IrqModel.no_storm`, `no_lost_irq`, `ack_needs_owner`, `unowned_silent`, `claim_exclusive` (4 mutaciones las rompen); Kani: `claims_exclusive`, `intx_any`; `virtcon` intenta copiar y mandar su `Irq`; `intruso`: `irq_ack` sin capacidad, de un canal y de una memoria; ktest y los tests de migración y almacén exigen interrupciones reales |
| Una cell solo toca el hardware que se le dio | `IoPorts` con desplazamientos relativos al rango; sin acceso a puertos fuera de él. En ARM64 el kernel asigna él mismo los BAR de E/S, y el acceso pasa por la ventana de E/S mapeada. Un rango de registros de memoria (la GENET de la Pi 4) se usa igual, con accesos de 1, 2 o 4 bytes alineados, que hace el kernel: la cell no mapea los registros | `intruso`: puertos sin capacidad, con objetos de otro tipo. Kani: `io_ranges_disjoint` (dos rangos asignados nunca se solapan y caben en la ventana), `pio_access_in_range` (el acceso cae entero en el rango y en la ventana) y `mmio_access_in_range` (lo mismo con registros de memoria); ktest `mmio: accesos alineados y la guardia del DMA de la GENET` |
| En la Raspberry Pi 4 (sin IOMMU), la Ethernet solo hace DMA a la memoria que el kernel creó para ella | El kernel revisa cada escritura de `genet` a los registros de la placa (`kcore::dmaguard`): solo de 32 bits; la dirección de un descriptor solo si deja 4 KiB dentro de la memoria de DMA de la cell (que tiene una página de margen) y la parte alta en 0; el tamaño de búfer de una cola solo hasta 2 KiB. La placa solo toma direcciones de DMA de los descriptores. Esa memoria no se libera nunca (la placa podría seguir escribiéndola después de que la cell muera) | Kani: `guard_any` (con cualquier escritura), `every_descriptor_addr` (los 512 descriptores pasan por la guardia); tests en el host; ktest `mmio: ...` (direcciones fuera, de 16 bits, parte alta y tamaño de búfer rechazados, sin tocar el registro). Que la placa solo use esas direcciones sale de los drivers de Linux, U-Boot y NetBSD: no se probó en la placa |
| Un device tree roto o malicioso no rompe el kernel ni lo hace mapear memoria propia o de una cell como dispositivo (ARM64) | Lector sin índices sin verificar (`kcore::fdt`); toda región de dispositivo (UART, GIC, ECAM, ventana de E/S) se descarta si, redondeada a páginas, toca alguna región no reservada del mapa de memoria (`platform::mmio_allowed`) | Kani: `token_any`, `new_any`, `read_cells_any`, `reg_entry_any`, `translate_any` (sin pánicos, cada token avanza: todo recorrido termina), `mmio_never_touches_ram`, `ecam_addr_in_region`; tests en el host con cada byte de un árbol alterado, cada truncamiento y miles de árboles al azar (el iterador de nodos no entra en Kani); fuzz `fdt`: abrir y recorrer cualquier blob |
| Un servidor SSH hostil alcanza, como mucho, la cell `ssh`; la clave del servidor se acepta antes de mandar la contraseña, solo si es la que la persona aceptó para esa máquina (o la acepta ahora, viendo la huella), y una clave cambiada nunca se acepta; la contraseña no se muestra | El cliente SSH (`crates/ssh`, sobre `sunset`) corre en una cell propia con cuatro capacidades: su terminal (cuya otra punta es la consola), la conexión TCP ya abierta, la configuración de solo lectura y el canal `hostkey` con la consola; no tiene el canal de pedidos de `red`, ni la terminal de verdad, ni el almacén. La consola le pasa el teclado sin esperar, como el kernel a ella. La cell manda el SHA-256 de la clave por `hostkey` y espera; decide la consola, con su tabla de claves conocidas (`known_hosts`, guardada en el almacén): conocida sigue, nueva pregunta en la terminal de la consola mostrando la huella y se guarda solo con un sí, cambiada avisa con las dos huellas y corta sin preguntar (solo `olvidar` la saca). La contraseña se lee sin eco y su búfer se pone en cero | Lean: `KnownHosts.accept_sound`, `known_only_same_key`, `check_snd`, `accept_then_known`, `entry_origin`, `no_silent_change` (2 mutaciones las rompen); `Contract.hostkey_check` (sin esperar la respuesta, falla); el modelo de capacidades (`no_forging`) y los flujos `terminal` y `tcp_data`. Kani: `base64_any`, `escape_any`, `lookup_insert`, `lookup_insert_other`, `lookup_remove`, `lookup_remove_other`, `classify_matches`, `decode_short`, `decode_one`. Tests en el host contra un servidor de `sunset`; fuzz `ssh`. QEMU (`tools/ssh-test.py`, x86_64 y ARM64, servidor paramiko, con disco): con `n` el servidor no ve intentos y se vuelve a preguntar, con `s` no se pregunta más (tampoco después de reiniciar), una clave cambiada se rechaza sin preguntar y sin que el servidor vea intentos, `olvidar` la deja preguntar otra vez; la huella es la de su clave, la contraseña no aparece en pantalla, `~.` corta y la consola sigue viva; aceptar sin preguntar, aceptar o preguntar con una clave cambiada, guardar una rechazada, ignorar `~.` o mostrar la contraseña lo hacen fallar |
| La syscall `random` nunca da números de un generador sin entropía suficiente, ni escribe fuera del buffer de la cell | HMAC_DRBG (`kcore::drbg`) instanciado solo con 256 bits acreditados de fuentes de hardware (como mucho 8 por byte); sin eso, `Unsupported`; la salida pasa por `usercopy` | Vectores del NIST (480); Kani: `unseeded_gives_nothing`, `generate_limits`, `entropy_any`; ktest y `intruso` (números distintos, puntero al kernel, largo de más); arranque con `sin-azar` en `make smoke`/`smoke-arm`: ninguna cell recibe números |
| Un fallo de una cell no afecta al kernel ni a las demás | Excepción en anillo 3 → se termina la cell, se cierran sus capacidades y se libera su memoria | `fragil`, `intruso`; ktest verifica que no se pierden marcos |
| Una cell no deja sin memoria a otra, ni sin heap al kernel | Cuota por supervisor (`kernel/src/quota.rs`), con dos recursos que siguen las mismas reglas: los marcos y la memoria del kernel (512 B de heap por marco de cuota; el heap es una novena parte de la RAM libre). Lo que el kernel gasta por una cell (pila de kernel, CSpace, mensajes encolados, canales, mapeos, cada registro en una lista de espera de `wait`) se cobra a la segunda. Cada marco de una cell (imagen, pila, tablas, objetos `Memory`) se cobra a su cuota; `cell_spawn` separa la de la hija de la cuota de quien la crea; al morir, lo disponible vuelve al supervisor y lo que sigue en uso pasa a ser suyo. Los marcos libres alcanzan siempre para todas las cuotas disponibles | Lean: `QuotaModel.step_inv`, `no_starvation`, `run_conserves` (3 mutaciones lo rompen). Kani: `charge_any`, `refund_any`, `split_any`, `absorb_any` (`kcore::quota` hace exactamente los pasos del modelo). QEMU: `glotona` pide objetos de 1 MiB hasta `NoMemory` y se frena en su cuota (sin cuotas se lleva 215 MiB); `charlatana` encola mensajes a sí misma hasta `NoMemory` y se frena en su memoria del kernel (678 mensajes; sin cobrarlos, 12 928); ktest comprueba que las dos cuotas vuelven enteras a la cuenta del kernel, y que los registros en listas de espera se cobran, se frenan en la cuota con `NoMemory` y se devuelven al despertar (también los que quedan en un objeto después de que su cell murió) |
| Una cell con reserva de CPU la recibe, hagan lo que hagan las demás | Reserva por supervisor en unidades de 10 ms por segundo (`quota::Account`): `cell_spawn` la separa de la de quien la crea y vuelve al morir, así que las reservas nunca suman más que el período (el kernel se guarda 10 unidades). El scheduler mide lo que corre cada cell en cada cambio de contexto y le da la CPU primero a quien todavía tiene reserva en el período; lo que sobra se reparte en round-robin | Lean: `CpuModel.reserved` (si las reservas suman como mucho el período, quien quiere correr todo el período recibe toda su reserva, elija lo que elija el scheduler entre las que tienen reserva; 3 mutaciones lo rompen); el reparto de reservas es una instancia de `QuotaModel`. Kani: `spawn_quota_any`. QEMU: `puntual` con 40 unidades corre más del 34 % del tiempo con 6 `acaparadora` girando (unas 540 milésimas; sin reservas, unas 125); ktest `cuotas: la reserva de CPU al repartir y al morir`: la reserva que vuelve al morir una hija cuenta recién desde el período siguiente, y el scheduler ve la reserva de cada cuenta aunque no tome su lock (4 mutaciones lo rompen) |
| Una cell colgada se puede terminar, y toda cell creada tiene quien la termine | `cell_kill` con `CONTROL`; la cell muere desde su hilo, nunca a mitad de una syscall. `cell_spawn` reserva el lugar de la capacidad `Cell` antes de crear la hija (`CSpace::reserve`), así que nunca queda una hija sin supervisor | `dormilona` (bloqueada, girando y dormida en `wait`); Kani: `reserve_any`, `insert_reserved_any`, `reserved_after_*` (después de cualquier operación, la reserva sigue teniendo lugar) |
| `wait` no deja a una cell dormida con un evento que le interesa, y solo observa lo que puede | El hilo se marca bloqueado **antes** de registrarse y mirar cada ítem bajo el lock de su objeto; quien activa una señal despierta a todos los registrados; cada handle necesita `WAIT` y señales que su tipo emita | Lean: `WaitModel.no_lost_wakeup`, `run_no_lost_wakeup` (4 mutaciones la rompen); Kani: `check_item_any`, `channel_signals_any`, `deadline_any`; `espera`, `init` y `contador-v1` en QEMU; `intruso`: 11 abusos de `wait`; `caos` |
| Un servicio se actualiza sin que el cliente note saltos | Protocolo de supervisor con rollback, escrito con los contratos `handover` y `restore`; la versión nueva solo recibe el estado como `Mem<RO>` (sin `WRITE`, comprobado al recibir) | Lean: `Upgrade.client_sees_consecutive`, `UpgradeContract.upgrade_contract_safe` (el modelo sigue los contratos; 8 mutaciones lo rompen); Kani: `restore_decode_any`; test en QEMU con rechazo, caída y aceptación |
| Un servicio se muda a otra máquina sin que el cliente note saltos, y un rechazo remoto no daña el estado local | El enlace manda una *copia* del estado; la decisión vuelve por la red; rollback local | Lean: `Migration.client_sees_consecutive`, `one_server`, `rollback_resumes`; `tools/migrate-test.sh` con dos QEMU |
| Nadie sin la clave inyecta, altera, repite, reordena ni refleja mensajes entre máquinas | HMAC-SHA256 por trama con clave de sesión (clave compartida + nonce de cada punta), dirección y secuencia exacta (`crates/link`) | Lean: `Link.delivered_prefix`, `no_forgery`, `no_replay`, `in_order` (4 mutaciones las rompen); vectores RFC 4231 y tests de ataques; Kani sobre el parser; `migrate-test.sh --clave-distinta`: un impostor no recibe nada y el servicio no sale de A; fuzz `link`: con un atacante en el medio que cambia, repite y pierde tramas, se acepta exactamente lo intacto y en orden |
| Una caída (corte de luz, `kill -9` a QEMU) en cualquier momento de una escritura al almacén deja el objeto viejo o el nuevo, nunca una mezcla | Copy-on-write: datos y tabla nuevos en bloques libres, superbloque con secuencia + 1 en la otra ranura, SHA-256 de todo el árbol; al montar se borra una ranura de una escritura sin terminar (`crates/store`) | Lean: `Store.crash_safe`, `commit_good`, `mount_good`, `crash_then_mount` (4 contraejemplos con `decide` muestran por qué hace falta cada regla); tests en el host con todas las combinaciones de escrituras hechas, no hechas o rotas; `tools/store-test.sh`: caída simulada y `kill -9` en momentos al azar; fuzz `store`: un disco con bytes cambiados no hace entrar en pánico al almacén ni le hace devolver datos que no coinciden con su hash |
| Un dueño no toca los objetos de otro; una copia de solo lectura no escribe | El dueño sale de la raíz por la que llega el pedido (el contrato `store_root` no tiene campo de dueño en `Open`); cada objeto abierto es un extremo de canal propio (capacidad); `DUP_RO` siempre quita la escritura | Lean: `Store.rw_handle_from_owner`, `change_needs_owner`, `untouched_without_owner` (2 mutaciones las rompen); `curioso` en `tools/store-test.sh` |
| El almacén no pisa un disco que no es suyo | Solo formatea si las dos ranuras están a cero o son superbloques suyos a medias | Test en el host con un sector de arranque FAT; `tools/store-test.sh`: el disco ajeno queda idéntico byte a byte |
| Una cell con contratos tipados no manda fuera de protocolo, y lo que recibe fuera de protocolo no la saca de su estado ni le deja capacidades ocupando slots | `contract!`: un tipo por estado (`send` consume el canal), decodificación según el estado; lo que no corresponde se descarta, se sueltan sus capacidades y el canal vuelve en el mismo estado. Al compilar, `check` exige estados de una sola dirección, determinismo y una cota de mensajes en vuelo que entre en la cola del kernel | Lean: `Contract.contract_safe` (sin mensajes inesperados, sin bloqueo de protocolo, nada pendiente al terminar, colas acotadas) para dos puntas que cumplen; contraejemplos `mixed_breaks`, `nondet_breaks`, `loop_unbounded`; 6 mutaciones lo rompen; `contract_model`: la `const fn` de Rust da lo mismo que el modelo en 412 contratos y las tablas son las del modelo; Kani: `decode_any`, `restore_decode_any`, `roundtrip_echo`, `roundtrip_endpoint`, `check_any`; `ping` le manda 4 mensajes fuera de protocolo a `pong` en QEMU |
| No se filtran extremos de canal en ciclos | Recolector `ipc_gc` | Lean: `step_no_leak`; ktest de ciclos |
| El `unsafe` del kernel está acotado y justificado | Lints `undocumented_unsafe_blocks`, `forbid(unsafe_code)` en `abi`/`kcore`/`link`/`store`/`contract`/`genet`, `deny` en cells, registro | `tools/audit-unsafe.sh` en la CI |

## Qué **no** se garantiza

Ordenado por gravedad para el objetivo del proyecto (aislamiento).

1. **Canales laterales de microarquitectura.** Contra Meltdown, en x86_64
   hay KPTI (`arch/x86_64/kpti.rs`): mientras una cell corre en anillo 3,
   sus tablas de páginas solo mapean del kernel los stubs de entrada y
   salida, la GDT, la IDT, la TSS y sus pilas (secciones `.kpti_text` y
   `.kpti_data`); ni el HHDM, ni el heap, ni el resto del texto. El stub de
   entrada carga las tablas del kernel antes de tocar su pila, y el de
   salida vuelve a las de usuario; el kernel ya no usa páginas globales.
   ktest lo comprueba de dos formas: las tablas de usuario de un espacio de
   cell no ven el HHDM, el heap, el texto ni la pila del kernel (copiar la
   mitad alta entera lo hace fallar), y cada entrada desde anillo 3 llega
   con la raíz de usuario de la cell (si el stub de salida no la carga,
   falla). Cuesta: sin PCID, cada cambio de tablas vacía la TLB (el IPC de
   ida y vuelta pasa de unos 40 a unos 75 µs en QEMU sin KVM). Con una CPU
   que tenga PCID (salvo con la bandera `nopcid`), cada cell recibe dos
   identificadores de TLB (`kcore::asid`, Kani `switch_is_safe`: si no se
   vacía, la TLB solo tiene traducciones de esa raíz y vigentes) y entrar o
   salir del kernel no vacía nada. QEMU sin KVM no emula PCID: lo prueba el
   job `kvm` de la CI, que corre `make smoke` con KVM y exige que el kernel
   lo use (en su primera corrida, 5 246 257 entradas desde anillo 3, todas
   con la raíz de usuario). En ARM64 no hay KPTI:
   el kernel está en `TTBR1_EL1`, siempre activo, y los núcleos que usamos
   (Cortex-A76 en QEMU, A72 en la Raspberry Pi 4) no son vulnerables a
   Meltdown. Contra Spectre v1, cada valor que viene de una cell y se
   usa después de un control está cubierto: barrera de especulación
   (`lfence`; en ARM64, `dsb nsh; isb`) después de decodificar el número de
   syscall, después de validar las páginas de `usercopy` (antes de copiar
   por el HHDM), después de validar el rango de `mem_map` y el acceso de
   `ioport`; y acotado sin ramas (`kcore::nospec`, Kani: `index_any`,
   `bound_any`) el índice del CSpace y los tamaños de `cell_spawn` y
   `wait`. Los mensajes (`payload`, `cap_slice`) se acotan con `min`. Lo
   que queda: no hay retpolines ni IBRS (Spectre v2), y el compilador
   podría, en teoría, volver a poner una rama en un índice enmascarado.
   Medir tiempos finos pide un derecho (*resuelto en parte*): sin la
   capacidad `Clock`, `clock_monotonic` da múltiplos de 1 ms, y ninguna
   cell lee el contador de la CPU (ver la tabla de arriba). Lo que queda:
   el reloj grueso no impide medir, solo lo hace más lento. Una cell puede
   contar vueltas de un bucle entre dos cambios de grano y calibrar así su
   propio reloj; con SMP, dos cells de un mismo dueño en dos núcleos
   pueden hacer que una cuente mientras la otra mide, y dos cells en
   núcleos vecinos comparten cachés (L2/L3), un canal más que con un
   núcleo solo. Los plazos de `wait` y de `channel_call` se cumplen con
   resolución del timer del kernel, así que despertarse a tiempo también
   da información. No hay ruido (*jitter*) en el reloj grueso.
2. **DMA de los dispositivos.** *Resuelto en x86_64 con VT-d*: cada
   dispositivo tiene un dominio en el IOMMU con solo los objetos `Memory`
   que el kernel creó para él (ver la tabla de arriba). Lo que queda:
   * **ARM64**: *resuelto con SMMUv3*, con el mismo diseño (ver la tabla
     de arriba). En ARM las MSI son escrituras en el doorbell del
     controlador de interrupciones y pasan por las mismas tablas: como el
     kernel no lo mapea en ningún dominio, ningún dispositivo dispara
     interrupciones por MSI. Lo que queda: una placa sin SMMU (la
     **Raspberry Pi 4** no tiene uno delante de sus dispositivos PCIe y
     USB), donde el kernel avisa y el DMA queda sin restricciones (salvo el
     de la Ethernet, que pasa por la guardia de la tabla de arriba; si la
     GENET tuviera otro registro con una dirección de DMA que no conocemos,
     la guardia no lo vería); y la
     tabla de streams solo cubre los streams 0 a 255 (el bus 0 de PCI en
     QEMU `virt`); un dispositivo con otro stream queda sin DMA.
   * **Máquinas sin IOMMU** (o cuyo firmware no publica la tabla DMAR): el
     kernel lo dice al arrancar y el DMA queda sin restricciones.
   * **virtio legado en QEMU**: QEMU no pasa por el IOMMU el DMA de los
     dispositivos virtio en modo legado (los drivers de nsos usan ese modo).
     En hardware real todo dispositivo pasa por el IOMMU; la prueba usa el
     dispositivo `edu`, que sí pasa. *Mitigación futura*: drivers virtio
     modernos con `VIRTIO_F_ACCESS_PLATFORM`.
   * **Interrupciones**: *resuelto donde la unidad tiene remapeo de
     interrupciones* (ver la tabla de arriba). Una escritura en el rango de
     MSI (`0xFEE00000`) es una interrupción y no pasa por las tablas del
     dominio: sin remapeo, el dispositivo de un driver podía disparar
     cualquier vector (una excepción, que tira el kernel; `0x80`, una
     syscall falsa; la línea de otro driver). Si la unidad no tiene
     remapeo, o la DMAR no dice el origen del IOAPIC, el kernel lo avisa y
     sigue sin él. En QEMU, dos partes no se pueden probar: su IOMMU no
     implementa `CFI` (deja pasar siempre el formato compatible) y el DMA
     de `edu` no lleva origen (no se verifica `SVT` en esas escrituras); la
     verificación de origen se prueba con la MSI de `edu`.
   * **RMRR y puentes**: el kernel no lee las regiones RMRR (memoria que el
     firmware pide para USB o gráficos), así que esos dispositivos quedan
     sin DMA al prender el IOMMU, y toma de cada unidad solo los
     dispositivos que cuelgan directamente de su bus; los que están detrás
     de un puente usan la unidad que cubre todo el segmento.
3. **Mapeos que sobreviven a mover una capacidad `Memory`.** *Resuelto*:
   un mapeo vale mientras la cell tenga una capacidad al objeto con los
   derechos del mapeo. Al enviarla, pasarla a una cell hija o soltarla, el
   kernel quita el mapeo (`Cell::revoke_mappings`). Demostrado en
   `Mem.step_iso` y `Mem.send_revokes` (verification/lean). Desde el hito
   13, `mem_unmap` suelta un mapeo sin soltar la capacidad (`Mem.unmap_removes`;
   la cell `desmapeo` comprueba que leer la página desmapeada es un #PF).
4. **Agotamiento de recursos (DoS).** La memoria de las cells tiene
   *cuotas por supervisor* (resuelto en parte): todo marco que el kernel
   reserva para una cell (imagen, pila, tablas de páginas, objetos `Memory`)
   se cobra a su cuota, y `cell_spawn` le da a la hija una cuota que sale de
   la de quien la crea. Una cell ya no puede dejar sin marcos a otra
   (`QuotaModel.no_starvation`; ver la tabla de arriba). La memoria del
   kernel que gasta una cell también: su pila de kernel, su CSpace
   (reservada entera), los mensajes que encola, los canales y los mapeos se
   cobran a su cuota de memoria del kernel (512 B por marco de cuota), así
   que ninguna cell agota el heap del kernel. Desde que cada registro en
   una lista de espera de `wait` (de un extremo de canal, de una cell, de
   una línea de interrupción) también se cobra (`waitlist::WAITER_KMEM`,
   lo devuelve el despertar), si la cuota no alcanza `wait` y las syscalls
   que duermen devuelven `NoMemory` sin dormir (`WaitModel.fail`). La lista
   de la consola no se cobra: tiene a lo sumo un registro por hilo, se
   vacía cada vez que la consola escribe en el UART y la cubre lo fijo de cada cell (`CELL_KMEM`). Lo que
   queda: las reservas fijas del kernel
   (`KERNEL_RESERVE`, 8 MiB de marcos, y `KERNEL_KMEM_RESERVE`, 3 MiB de
   heap). Crear cells no tiene otro límite que la cuota. La CPU tiene
   *reservas por supervisor*: una cell con reserva recibe al menos esa
   parte de cada segundo aunque las demás giren sin parar (ver la tabla);
   las cells sin reserva se reparten lo que sobra en round-robin. Lo que
   queda: la reserva se mide por período de un segundo, así que una cell
   con reserva puede esperar hasta casi un segundo para correr si las
   demás con reserva la gastan antes (no hay plazos de tiempo real), y el
   kernel atiende interrupciones y syscalls con las interrupciones
   apagadas (punto 16). `wait` no agrega un vector nuevo: cada objeto
   anota a lo sumo un registro por hilo y por lista, cobrado a la cell que
   espera, y el scheduler un plazo por hilo.
5. **La consola es compartida y falsificable.** `debug_log` antepone el
   nombre de la cell solo al inicio de cada escritura; una cell puede
   escribir un salto de línea y luego texto que parezca venir de otra.
   *Mitigación futura*: prefijar cada línea o pasar la consola a una cell
   con canal propio.
6. **Caída de la versión nueva durante una actualización.** *Resuelto*
   antes de que decida: el supervisor le da el estado de solo lectura y
   guarda una copia de los extremos, así que si se cae hace rollback y los
   clientes no notan nada (`Upgrade.crash_rolls_back`). Si se cae después
   de aceptar, los clientes ven `PEER_CLOSED` y corresponde reiniciarla.
7. **El enlace entre máquinas autentica pero no cifra ni insiste.** Los
   datos (el estado migrado, los pedidos) viajan en claro. Los `HELLO` no
   están autenticados y no hay retransmisión: quien controle la red puede
   impedir la sesión o cortar el enlace (negación de servicio), pero no
   hacer aceptar nada. La clave compartida va en la imagen ISO (`enlace.key`):
   quien lea la imagen la tiene (ver punto 8). La máquina de destino confía
   en el estado que recibe de una punta autenticada: lo valida el servicio
   (número mágico), no el sistema. El enlace de origen conserva un mapeo de
   solo lectura del estado tras un rechazo. *Mitigación futura*: cifrado
   autenticado (AEAD), claves por máquina con intercambio Diffie-Hellman y
   un derecho específico para migrar.
8. **Arranque sin verificación.** Limine carga el kernel y las cells sin
   comprobar firmas; quien pueda cambiar la imagen ISO controla el sistema.
   Al menos la imagen se arma con un Limine fijo: `build-image.sh` usa un
   commit concreto y falla si la copia local no coincide. En la Raspberry
   Pi 4 se suma el firmware UEFI de pftf, también de confianza:
   `build-rpi4.sh` fija la versión y compara el SHA-256 si se le da
   (`RPI4_UEFI_SHA256`); si no, lo imprime.
9. **Varios núcleos con un lock grande.** El kernel corre en un núcleo a
   la vez (`kernel/src/smp.rs`), así que las invariantes de un núcleo
   siguen valiendo; lo que es por núcleo (pila de entrada y variables de
   KPTI, TSS, lugares de PCID) vive en la página de cada uno. Lo que
   queda: (a) mientras un núcleo está en el kernel, los demás esperan
   para entrar: una cell que hace muchas syscalls, o un hilo del kernel
   con trabajo largo (arrancar cells), frena las syscalls de las cells de
   los otros núcleos, y una reserva de CPU asegura tiempo de CPU pero no
   acceso al kernel (el hilo de la consola escribe en el UART, y
   `mem_create` pone a cero los marcos, sin el lock para no sumar a esto,
   y lo vuelven a soltar si una interrupción los toma en el medio; la
   búsqueda de marcos contiguos va por tramos de 64 comienzos, sin tener
   apagadas las interrupciones de un núcleo más que un tramo; y un núcleo
   que recibe el lock de vuelta con un tick pendiente lo tiene hasta el
   tick siguiente, para que su hilo corra);
   (b) `kill` sobre una cell que corre en otro núcleo surte efecto en su
   próxima entrada al kernel o su próximo tick (a lo sumo una porción de
   tiempo): los avisos entre núcleos (IPI) van solo a núcleos ociosos,
   para que tomen enseguida un hilo despertado. Una cell que despierta
   hilos sin parar puede hacer que el kernel mande avisos, pero solo a
   núcleos que no hacen nada y como mucho uno por hilo listo
   (`nsos_kcore::sched::kicks`, Kani: `kicks_are_sound`), así que no le
   quita CPU a nadie; (c) el kernel supone que el contador de tiempo (TSC o el
   generic timer) está sincronizado entre núcleos, y en una máquina
   donde no lo esté los plazos se miden mal; (d) las interrupciones de
   dispositivos se reparten entre núcleos: cada línea va a un solo
   núcleo, el que menos líneas atendía cuando se le entregó al driver
   (`nsos_kcore::irq::IrqSpread`, Kani: `spread_picks_least`), y queda ahí
   hasta que se suelta. El núcleo que la recibe entra al kernel como con
   cualquier interrupción (toma el lock grande), así que el protocolo de
   `Irq.lean` no cambia. Una cell no elige el núcleo de su línea. Si se
   sueltan líneas, el reparto puede quedar desparejo hasta las próximas.
   `nosmp` arranca con uno solo.
10. **ARM64 sin PAN (Raspberry Pi 4).** El Cortex-A72 es ARMv8.0: no tiene
   PAN, así que, como en un x86 sin SMAP, la CPU no impide que un bug del
   kernel lea o escriba una página de cell directamente. El diseño no lo
   hace (`usercopy` copia por el HHDM) y PXN sigue impidiendo ejecutarlas.
   El arranque lo informa y `test-smap-fault` falla, como debe, en esa CPU.
11. **ARM64: el device tree es de confianza en lo que no se valida.** El
   kernel comprueba que las regiones de dispositivo no toquen la RAM y que
   el blob no lo haga entrar en pánico, pero cree en *qué* hay en cada
   dirección (que el PL011 sea un PL011, que la región ECAM sea PCI). Un
   firmware malo puede igual describir mal la máquina (negación de
   servicio) o esconder memoria marcándola como reservada. La semilla
   `/chosen/rng-seed` también viene del firmware y el kernel la cuenta como
   entropía (ver el punto 17): si el firmware la repitiera entre
   arranques y no hubiera otra fuente, los números se repetirían.

12. **Almacenamiento: el disco y el almacén son de confianza.** Los hashes
   detectan daños y escrituras a medias, pero no a alguien que reescribe el
   disco a propósito (puede armar un árbol válido con otros datos), y los
   datos van en claro. La cell `almacen` ve todos los objetos de todos los
   dueños, y el driver con DMA puede tocar cualquier memoria (punto 2). No
   hay cuotas: un dueño puede llenar el disco o los 30 objetos (negación de
   servicio para los demás). Una copia de solo lectura que se entregó no se
   puede revocar (dura hasta que quien la tiene la cierra). Las raíces las
   reparte el kernel al arrancar, por orden. *Mitigación futura*: MAC con
   una clave del almacén (o cifrado autenticado por objeto), cuotas por
   dueño, revocación de handles y un supervisor que cree las raíces.

13. **Interrupciones: líneas compartidas y firmware de confianza.** Con
   INTx, dos dispositivos pueden compartir una línea. El kernel se la da solo
   al primer driver; el otro sondea y le pide a su dispositivo que no
   interrumpa, pero un driver comprometido puede reactivar las interrupciones
   de su dispositivo y despertar al dueño de la línea de más (o hacer que se
   vuelva a disparar sin parar si nunca apaga su dispositivo): negación de
   servicio para ese driver, nunca acceso. Qué línea usa cada dispositivo lo
   dice el firmware (`Interrupt Line` en x86_64, `interrupt-map` del device
   tree en ARM64) y el IOAPIC se supone en `0xFEC00000`; un firmware malo
   puede cruzar líneas (otra vez negación de servicio). *Mitigación futura*:
   MSI/MSI-X (una interrupción por dispositivo, sin compartir) y leer el
   enrutamiento de ACPI.

14. **Los contratos de canal no los hace cumplir el kernel.** El kernel solo
   conoce mensajes con etiqueta: una cell sin contrato (cualquier ELF) puede
   mandar cualquier cosa por un canal. La cell tipada lo descarta y sigue,
   pero los teoremas de `Contract.lean` suponen que las dos puntas cumplen:
   una punta que no lee puede llenar la cola de la otra y bloquear su
   `send` (negación de servicio para ese canal, nunca acceso).
   **Reetiquetar un canal ya no se puede** (etapa 5): cada canal guarda el
   contrato que declaró quien lo creó (`channel_create(out, contrato)`) y
   ninguna syscall lo cambia (`Sys.step_contract_fixed`, `run_contract_fixed`
   en `ContractId.lean`), así que un extremo que se recibe como contrato X
   (`Chan::open`, o un `Endpoint` dentro de un mensaje) fue creado
   declarando X: nadie puede hacer pasar un handle del almacén por un canal
   de `note`. Lo que queda: quien crea un canal declara el contrato que
   quiera y puede después hablarlo mal (el número identifica, no
   autentica), y el estado de un extremo recibido no se comprueba (se
   confía en que viaja en el estado del tipo). El identificador es un hash
   de 63 bits del nombre y la tabla del contrato: dos contratos distintos
   solo se confunden si el hash choca. *Mitigación futura*: `send` con
   plazo.

15. **Inundar la red ya no bloquea a `virtnet`** (*resuelto*). Entregaba
   cada trama al enlace con un `send` bloqueante y el enlace le mandaba
   paquetes también bloqueando: alguien que pudiera poner tramas en la red
   (sin la clave) llenaba la cola del enlace mientras este atendía al
   cliente, y los dos quedaban esperándose (`Contract.stream_unbounded`
   muestra por qué un flujo no tiene cota). Ahora `virtnet` entrega con
   `try_send` y descarta lo que no entra. Lo que queda es negación de
   servicio de la red misma: tramas legítimas descartadas mientras dure la
   inundación, que el enlace ya trata como pérdida. No hay prueba en QEMU
   que inunde la red; lo cubren el modelo, el test
   `net_try_send_drops_when_full` y Kani (`try_send_any`).
16. **Latencia en el peor caso: syscalls largas con interrupciones
   apagadas.** Toda syscall corre con interrupciones deshabilitadas (el
   kernel no es apropiable dentro de una syscall). `debug_log` escribía
   hasta 1024 bytes esperando al UART byte a byte: en hardware real a
   115200 baudios, unos 89 ms sin atender interrupciones ni cambiar de hilo.
   *Resuelto para la consola*: `debug_log` y los mensajes del kernel se
   copian enteros a un búfer de 64 KiB (`kcore::ring`, Kani:
   `push_all_any`, `pop_into_any`), y el hilo `consola` los escribe en el
   UART de a 16 bytes con las interrupciones apagadas solo mientras escribe
   cada pedazo (unos 1,4 ms en hardware real). Si el búfer se llena, la
   cell que escribe espera dormida. ktest comprueba que durante `debug_log`
   no sale ningún byte por el UART (la cell `parlanchina` escribe líneas de
   1024 bytes; si `debug_log` escribiera en el UART, como antes, salen
   1038). Lo que queda: si el búfer se llena con mensajes del *kernel*, el
   kernel lo vacía ahí mismo (no espera); `cap_drop` y cada `send` con
   capacidades corren el recolector `ipc_gc`, que recorre todos los
   extremos con mensajes en vuelo; y no hay una cota medida de la latencia
   de cada syscall (en QEMU el reloj incluye pausas del host, así que
   `bench: debug_log_max_us` es solo un dato). No rompe el aislamiento de
   memoria ni de capacidades.

17. **Números al azar: se confía en las fuentes de hardware.** La syscall
    `random` sale de un HMAC_DRBG con SHA-256 (`kcore::drbg`, probado contra
    los 480 vectores del NIST) que el kernel instancia con entropía de
    `rdseed`/`rdrand`, `RNDR`, la semilla del firmware o el generador RNG200
    de la Raspberry Pi. El kernel cree lo que esas fuentes dicen: un generador de CPU con una
    puerta trasera, o un firmware que repite la semilla, haría los números
    predecibles. El contador de la CPU se mezcla pero no suma. Lo que sí se
    garantiza: sin 256 bits acreditados no hay números (`Unsupported`, nunca
    uno débil; Kani `unseeded_gives_nothing`, `entropy_any`; el arranque con
    `sin-azar` lo comprueba en QEMU), cada byte de fuente acredita como mucho
    8 bits, y el generador se resiembra cada 2^20 pedidos. Lo que falta: el
    estado del generador vive en la memoria del kernel (quien lee el kernel
    predice los números, igual que con cualquier otro secreto suyo) y no se
    mezcla entropía nueva entre resiembras (tiempos de interrupciones, por
    ejemplo).

18. **SSH: la primera conexión y `sunset` de confianza.** La consola
    recuerda la clave de cada servidor aceptado (`known_hosts`, en el
    almacén) y corta si cambia; pero la primera vez que se conecta a una
    máquina, la defensa contra alguien en el medio es que la persona
    compare la huella (como en OpenSSH). Sin disco, las claves valen hasta
    que se apague. La clave la calcula la cell `ssh` a partir de lo que
    manda el servidor: si un servidor hostil la rompiera antes del
    intercambio de claves, podría mandarle a la consola el SHA-256 de una
    clave conocida; lo que no puede es agregar o cambiar una clave sin que
    la persona vea la huella y diga que sí. El almacén no cifra: quien
    tenga el disco lee y cambia las claves. Las máquinas se identifican
    por el nombre escrito, no por la dirección. La pila SSH
    (`sunset`) y su criptografía (`curve25519-dalek`, `chacha20`, `aes`,
    `sha2`) no están verificadas aquí; si un servidor hostil rompiera esa
    pila, alcanza la cell `ssh` (su conexión y su terminal), no el resto. La
    criptografía corre sin SIMD y sin garantías de tiempo constante más allá
    de las de esas bibliotecas. Solo contraseña; la contraseña pasa por la
    consola (que relaya el teclado) y por la cell `ssh`.

19. **DHCP y DNS sin autenticar.** `red` toma la dirección, la puerta de
    enlace y el servidor DNS de quien conteste por DHCP, y la dirección de
    un nombre de quien conteste por DNS (sin DNSSEC). Quien esté en la
    misma red puede dar una configuración falsa o adelantarse al servidor
    con una respuesta falsa, y así llevar las conexiones por nombre (o
    todas, con una puerta de enlace falsa) a otra máquina. Lo que lo hace
    más difícil: la respuesta de DNS solo se toma del servidor al que se
    preguntó, al puerto y con el identificador de la consulta, que salen
    de la syscall `random` (también los números de secuencia de TCP); el
    prefijo que da DHCP se limita a 32. Con `ip=` y `dns=` en la línea
    del kernel, la configuración es fija y no se toma de DHCP (queda el
    riesgo de una respuesta de DNS falsa). Lo que lo descubre, para SSH, es
    la huella de la clave del servidor (punto 18). Una conexión `tcp` sin
    cifrar no tiene esa defensa. No rompe el aislamiento entre cells: la
    configuración vive en `red`.

## Supuestos de confianza

* El kernel (con su `unsafe` registrado) es correcto en lo que no está
  demostrado. Lo demostrado en Lean es el *modelo*; el puente con el código
  son las trazas derivadas del modelo y las pruebas de Kani sobre `kcore`.
* Los drivers con DMA son de confianza donde no hay IOMMU (ver punto 2);
  en la Raspberry Pi 4, el kernel revisa las direcciones de DMA de `genet`.
* El firmware dice qué línea de interrupción usa cada dispositivo (ver
  punto 13).
* El firmware (UEFI y su device tree) es de confianza en lo que no se
  valida (ver punto 11).
* La pila SSH `sunset` y sus bibliotecas de criptografía hacen lo que
  dicen (ver punto 18).
* La primera vez que la consola ve la clave de un servidor SSH, quien la
  usa la compara con la huella que conoce por otro lado; desde ahí, el
  disco del almacén guarda bien esa huella (ver puntos 12 y 18).
* Quien contesta por DHCP y DNS en la red dice la verdad, salvo para SSH,
  donde manda la huella (ver punto 19).
* El supervisor `init` recibe las imágenes del kernel y decide qué crear:
  quien controle `init` controla qué corre.

## Cómo se mantiene al día

Cada PR que cambie un mecanismo de aislamiento (capacidades, IPC, memoria,
cells, actualización) debe:

1. decir en una sección "Verificación formal" si necesita modelo (Lean) o
   pruebas sobre el código (Kani), y por qué;
2. actualizar este documento si cambia lo que se garantiza o se descubre un
   hueco nuevo;
3. pasar `tools/audit-unsafe.sh` (en `make lint` y en la CI).
