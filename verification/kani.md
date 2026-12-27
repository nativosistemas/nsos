# Pruebas de Kani sobre el código Rust

[Kani](https://github.com/model-checking/kani) verifica el código Rust real
(no un modelo) con model checking acotado: explora **todas** las entradas
posibles dentro de unos límites y demuestra que no hay panics, overflows,
índices fuera de rango ni fallas de las aserciones.

Complementa a Lean (`verification/lean`): Lean demuestra propiedades del
diseño sobre un modelo; Kani demuestra que la implementación no rompe en
casos borde.

## Qué se verifica

| Prueba | Archivo | Qué demuestra |
|---|---|---|
| `handle_roundtrip_any` | `crates/abi/src/cap.rs` | Cualquier `(slot, generación)` válido se codifica y decodifica igual. |
| `attenuate_any` | `crates/abi/src/cap.rs` | Atenuar nunca agrega derechos; sin `DUPLICATE` falla. |
| `from_bytes_any_input` | `crates/abi/src/msg.rs` | Cualquier buffer de 256 bytes: sin panics; si es válido, como mucho `MAX_CAPS` handles no nulos y `to_bytes` lo reproduce. |
| `insert_any`, `get_with_any`, `remove_any`, `dup_any`, `remove_all_any`, `insert_all_any`, `clear_any` | `crates/kcore/src/cspace.rs` | Desde **cualquier** CSpace que cumpla los invariantes (generaciones arbitrarias, slots retirados, lista libre en cualquier orden, límites arbitrarios), cada operación con argumentos cualesquiera, incluidos handles fabricados: sin panics ni overflows, mantiene los invariantes (`check_invariants`), y cumple su contrato (un handle quitado deja de valer, `dup` no agrega derechos, `remove_all`/`insert_all` son atómicos, etc.). |
| `reserve_any`, `insert_reserved_any`, `reserved_after_*` | `crates/kcore/src/cspace.rs` | Desde cualquier CSpace, también con reservas pendientes: `reserve` mantiene los invariantes (las vivas más las reservadas no pasan el límite y cada reserva tiene un slot). Desde cualquier CSpace con una reserva pendiente, `insert_reserved` no falla y su handle nombra la capacidad insertada; como toda operación mantiene los invariantes (las pruebas de arriba parten de estados con reservas), por inducción la reserva tiene lugar después de cualquier secuencia. `reserved_after_insert`, `_remove` y `_dup` lo comprueban componiendo la operación. Es lo que usa `cell_spawn` para no dejar una hija sin supervisor. Que `insert` no tenga en cuenta las reservas lo hace fallar. |
| `index_any`, `bound_any` | `crates/kcore/src/nospec.rs` | Contra Spectre v1: `index` da exactamente el índice dentro del rango y 0 fuera, y `bound` el tamaño si no pasa del tope y 0 si pasa, con cualquier valor menor que 2^63 (sin ramas). |
| `index_nospec_any` | `crates/kcore/src/cspace.rs` | El índice enmascarado contra Spectre v1 da exactamente el slot pedido dentro de la tabla y el 0 (siempre vacío) fuera, con cualquier slot de 32 bits y cualquier largo. |
| `cspace_get_any_handle` | `crates/kcore/src/cspace.rs` | `get` con cualquier valor de 32 bits nunca entra en pánico. |
| `cspace_generation_never_wraps` | `crates/kcore/src/cspace.rs` | Un slot en su última generación se retira; el handle viejo no revive. |
| `cspace_new_any_limit` | `crates/kcore/src/cspace.rs` | `CSpace::new` con cualquier límite. |
| `garbage_no_panic_3` | `crates/kcore/src/ipc_gc.rs` | Recolector con cualquier grafo de 3 nodos (ciclos, índices fuera de rango): sin panics. |
| `garbage_spec_2` | `crates/kcore/src/ipc_gc.rs` | Con cualquier grafo de 2 nodos, la respuesta cumple la especificación de `Sys.gc`: lo que alguien tiene no es basura, lo que viaja en la cola de un vivo está vivo, y la basura solo aparece en colas de basura. |
| `send_any` | `crates/kcore/src/channel.rs` | Desde cualquier canal (colas de hasta el límite, en cualquier posición del anillo, extremos cerrados o no, listas de espera cualesquiera), `send` falla sin cambiar nada si el peer cerró, si su cola está llena o si no se pudo armar el mensaje; si no, encola al final y devuelve (y vacía) la lista de quienes reciben en el peer. Ninguna cola pasa del límite. Es el paso `send` de `Sys` en `System.lean`. Las cuatro pruebas de `channel` cubren límites 2 y 3, y colas cuyo comienzo ya dio la vuelta al anillo. Con límite 1, Kani 0.68 ve valores imposibles en el anillo de un lugar; ese caso lo cubren los tests en el host. |
| `recv_any` | `crates/kcore/src/channel.rs` | `recv_with` sin mensajes da `PeerClosed` o `WouldBlock` sin cambiar nada; si el receptor rechaza el mensaje (sus capacidades no entran), nada cambia; si lo acepta, entrega el primero (FIFO) y devuelve (y vacía) la lista de quienes envían hacia ese extremo. |
| `wait_any` | `crates/kcore/src/channel.rs` | `wait_recv` y `wait_send` dan la lista justa exactamente cuando vale la condición de espera del modelo (`waitRecv`: cola vacía y peer abierto; `waitSend`: cola del peer llena y abierta), y no cambian nada más. |
| `close_any` | `crates/kcore/src/channel.rs` | `close` deja el extremo cerrado y con la cola vacía (sus mensajes salen enteros), saca y vacía las cuatro listas de espera del canal y no toca la cola del peer. |
| `walk_any_tables` | `crates/kcore/src/paging.rs` | Con tablas de páginas de contenido cualquiera (incluso corruptas), `map`, `unmap` y `translate` no entran en pánico ni desbordan, y nunca usan un índice fuera de la tabla. |
| `map_then_translate` | `crates/kcore/src/paging.rs` | Mapear cualquier página de la mitad baja: después se traduce a esa física con exactamente los permisos pedidos (USER, WRITABLE, NX), y no se escribe nada en la mitad alta del PML4 ni en las tablas del kernel. |
| `unmap_only_that_page` | `crates/kcore/src/paging.rs` | Con dos páginas mapeadas, `unmap` de cualquier dirección quita solo la página pedida. |
| `parse_data_any`, `parse_hello_any` | `crates/link/src/lib.rs` | Con cualquier trama de hasta 40 bytes, el parser del enlace no entra en pánico; si acepta, la cabecera, los datos y la etiqueta cubren la trama exactamente (sin bytes de más ni de menos). |
| `unmap_target_exact` | `crates/kcore/src/paging.rs` | `mem_unmap` elige un mapeo solo si coincide exactamente en dirección y tamaño (alineado y no vacío), el primero que coincide; si ninguno coincide, no elige nada. |
| `map_request_never_exec` | `crates/kcore/src/paging.rs` | Con cualquier valor de 64 bits, `mem_map` solo acepta `READ` o `READ \| WRITE`: nunca `EXEC` ni bits ajenos, y pide a la capacidad exactamente esos derechos (cells selladas; una mutación que acepta `EXEC` la rompe). |
| `user_range_stays_low` | `crates/kcore/src/paging.rs` | Un rango que acepta `user_range_ok` (lo que exige `mem_map`) no desborda y queda entero en la mitad baja. |
| `codec_roundtrip` | `crates/kcore/src/paging_arm64.rs` | Toda entrada neutra presente se codifica como descriptor ARM64 y se decodifica igual; una no presente queda inválida. |
| `hw_agrees_with_view` | `crates/kcore/src/paging_arm64.rs` | Con tablas cualesquiera escritas por el codec (una entrada arbitraria por nivel), un modelo de la MMU de ARM64 escrito desde el manual y la vista del kernel (`translate_with_flags`) coinciden: misma física, y EL0 lee, escribe y ejecuta exactamente cuando la vista lo permite. EL1 nunca ejecuta una página de cell (PXN, como SMEP), no escribe lo que la vista marca de solo lectura y con PAN no toca páginas de cells. |
| `map_then_hw` | `crates/kcore/src/paging_arm64.rs` | De punta a punta: mapear una página de la mitad baja con `paging::map` sobre el codec deja en la MMU exactamente la física y los permisos pedidos. |
| `token_any` | `crates/kcore/src/fdt.rs` | Leer un token del device tree en cualquier posición de bloques de contenido cualquiera: sin pánicos, y el próximo token empieza al menos 4 bytes más adelante (todo recorrido termina). |
| `new_any` | `crates/kcore/src/fdt.rs` | Abrir cualquier blob: sin pánicos; si se acepta, los bloques de estructura y cadenas caen dentro. |
| `reg_entry_any` | `crates/kcore/src/fdt.rs` | Leer cualquier entrada de un `reg` cualquiera con cualquier cantidad de celdas: sin pánicos ni desbordes. |
| `translate_any` | `crates/kcore/src/fdt.rs` | Traducir una región por un `ranges` cualquiera con cualquier cantidad de celdas: sin pánicos ni desbordes. |
| `read_cells_any` | `crates/kcore/src/fdt.rs` | Leer celdas de cualquier buffer: sin pánicos; solo acepta 0 a 2 celdas que estén enteras. |
| `rsdp_any` | `crates/kcore/src/acpi.rs` | Leer cualquier RSDP de hasta 36 bytes: sin pánicos. |
| `table_any` | `crates/kcore/src/acpi.rs` | Validar cualquier tabla ACPI de hasta 40 bytes: sin pánicos; si se acepta, mide exactamente lo que dice su cabecera y está dentro de los bytes. |
| `next_item_any` | `crates/kcore/src/acpi.rs` | Leer cualquier estructura de la DMAR o dispositivo de un DRHD: sin pánicos; si se acepta, está dentro y el recorrido avanza (termina). |
| `endpoint_any` | `crates/kcore/src/acpi.rs` | Leer cualquier dispositivo de un DRHD: sin pánicos, dispositivo y función en rango. |
| `entries_any` | `crates/kcore/src/vtd.rs` | Las entradas de las tablas de VT-d (raíz, contexto, segundo nivel) tienen solo los bits pedidos: dirección alineada de 52 bits, permisos y dominio, nada en los reservados. |
| `index_any` | `crates/kcore/src/vtd.rs` | Los índices de cada nivel caen en la tabla y reconstruyen la dirección de DMA (dos páginas distintas no comparten hoja). |
| `irte_any` | `crates/kcore/src/vtd.rs` | Una entrada de remapeo de interrupciones es presente, de entrega fija, con el vector, destino y origen pedidos, y siempre verifica el origen entero (`SVT` = 01, `SQ` = 00); nada en los bits reservados. |
| `ioapic_remapped_any` | `crates/kcore/src/vtd.rs` | Una entrada del IOAPIC en formato remapeable lleva el índice entero (16 bits), el bit de formato, el vector y la máscara pedidos, por nivel. |
| `ste_any` | `crates/kcore/src/smmu.rs` | Una entrada de la tabla de streams del SMMU que traduce: válida, configuración de etapa 1 (nunca paso directo), la dirección del descriptor alineada y nada más. |
| `cd_any` | `crates/kcore/src/smmu.rs` | Un descriptor de contexto: válido, 48 bits, gránulo de 4 KiB, aborta y registra los fallos, sin `TTB1`, sin actualizar bits de acceso, con el ASID y la raíz pedidos. |
| `queue_any` | `crates/kcore/src/smmu.rs` | Las colas del SMMU, en cualquier estado posible: nunca llenas y vacías a la vez, y avanzar el productor de una cola no llena la deja no vacía. |
| `sid_map_any` | `crates/kcore/src/platform.rs` | Con cualquier `iommu-map` y cualquier identificador PCI: sin pánicos ni desbordes, y el stream está dentro del rango de la entrada. |
| `lossy_any` | `crates/link/src/frag.rs` | Tramas en pedazos por un canal que pierde pedazos cualesquiera (dos tramas cualesquiera de hasta 6 bytes en pedazos de 2): cada trama que sale es exactamente una de las enviadas, y la que no perdió pedazos sale. |
| `roundtrip_any` | `crates/link/src/frag.rs` | Partir una trama cualquiera y armarla devuelve la misma trama, con la cantidad justa de pedazos. |
| `base64_any` | `crates/ssh/src/fingerprint.rs` | Con cualquier entrada de hasta 3 bytes, la base64 de la huella (RFC 4648, sin relleno) tiene el largo justo, usa solo el alfabeto y se decodifica (con un decodificador escrito aparte) a la misma entrada. |
| `escape_any` | `crates/ssh/src/escape.rs` | Con cualquier secuencia de 4 teclas, el escape del cliente SSH hace lo mismo que la especificación escrita aparte: corta con `~.` al principio de una línea y en ningún otro lugar, y hasta ahí manda exactamente los mismos bytes (`~~` como un `~`, `~` y otra tecla tal cual). Cuatro mutaciones (sacar `~~`, solo `\r` como fin de línea, un largo mal, una máscara mal) las hacen fallar. |
| `unseeded_gives_nothing` | `crates/kcore/src/drbg.rs` | El generador sin instanciar no entrega nada y no toca la salida, aunque se intente resembrarlo (resembrar no instancia). Es la regla de la syscall `random`: sin entropía, un error y no un número débil. |
| `generate_limits` | `crates/kcore/src/drbg.rs` | Instanciado, con cualquier cuenta de pedidos: sale mientras no pasen `RESEED_INTERVAL` pedidos y suma uno; después, ninguno hasta resembrar. (Para Kani el HMAC es uno de juguete; el de verdad lo prueban los vectores del NIST.) |
| `entropy_any` | `crates/kcore/src/drbg.rs` | Con tres agregados de cualquier largo y bits pedidos cualesquiera: nunca se acreditan más de 8 bits por byte guardado, el buffer no pasa de 256 bytes y `ready` es exactamente tener 256 bits. |
| `mmio_never_touches_ram` | `crates/kcore/src/platform.rs` | Si `mmio_allowed` acepta una región de dispositivo, ningún byte de las páginas que mapea el kernel cae en la RAM (dos regiones cualesquiera), y esas páginas cubren el dispositivo. |
| `io_ranges_disjoint` | `crates/kcore/src/platform.rs` | Un paso del asignador de E/S desde cualquier estado alcanzable y con cualquier tamaño: el rango empieza en o después del primer puerto libre, el nuevo primer libre es su fin, está alineado y cabe en la ventana y en 16 bits. Por inducción, todos los rangos que entrega son disjuntos. |
| `io_two_ranges_disjoint` | `crates/kcore/src/platform.rs` | Dos rangos seguidos con tamaños cualesquiera no se solapan (el caso concreto de la inducción). |
| `pio_access_in_range` | `crates/kcore/src/platform.rs` | Un acceso de una cell a sus puertos que acepta `pio_offset` cae entero en su rango y en la ventana de E/S. |
| `mmio_access_in_range` | `crates/kcore/src/platform.rs` | Un acceso de una cell a sus registros de memoria (la GENET de la Pi 4) que acepta `mmio_offset`: de 1, 2 o 4 bytes, alineado y entero dentro de la región. |
| `guard_any` | `crates/kcore/src/dmaguard.rs` | La guardia del DMA de la GENET (la Pi 4 no tiene IOMMU) con cualquier escritura de una cell a sus registros: solo acepta escrituras de 32 bits; la parte baja de la dirección de un descriptor solo si deja `DMA_REACH` bytes dentro de la memoria de DMA de la cell, la alta solo en 0, y el tamaño de búfer de un anillo solo hasta `BUF_MAX`. Así la placa nunca escribe ni lee fuera de esa memoria. |
| `every_descriptor_addr` | `crates/kcore/src/dmaguard.rs` | Toda dirección de cualquiera de los 512 descriptores (recepción y transmisión) pasa por la guardia: una dirección fuera de la memoria de DMA se rechaza en cualquiera de ellos. |
| `rx_frame_any` | `crates/genet/src/lib.rs` | El driver de la GENET con cualquier estado de un descriptor recibido: sin pánicos; si acepta la trama, tiene entre 14 y 1514 bytes y cabe en el búfer después de los 2 de relleno. |
| `ring_any` | `crates/genet/src/lib.rs` | Los índices de los anillos con cualquier productor y consumidor de 16 bits: lo pendiente nunca pasa del tamaño del anillo, avanzar el consumidor de a uno lo baja de a uno, cada posición cae dentro y su búfer cae en la memoria de DMA. |
| `config_any` | `crates/genet/src/lib.rs` | La configuración que el kernel le pasa a la cell de la GENET: cualquier blob de 11 bytes se lee sin pánicos, la dirección del PHY aceptada es menor que 32 y lo aceptado se vuelve a escribir igual. |
| `alloc_any` | `crates/kcore/src/frame_bitmap.rs` | Desde cualquier bitmap de hasta 128 marcos que cumpla el invariante (`free` cuenta los marcos libres; bits y `hint` cualesquiera, también los que sobran al final de la última palabra): `alloc` entrega un marco que estaba libre y dentro del rango, lo marca ocupado y no toca ningún otro; si no entrega nada, no había libres. Dos cells nunca reciben el mismo marco. |
| `free_any` | `crates/kcore/src/frame_bitmap.rs` | `free_frame` con cualquier número de marco: solo libera uno ocupado y dentro del rango; uno libre da `DoubleFree` y uno fuera de rango `OutOfRange`, sin cambiar nada. |
| `alloc_contiguous_0` | `crates/kcore/src/frame_bitmap.rs` | `alloc_contiguous` con `n = 0` o con una alineación que no es potencia de 2 no entrega nada. |
| `last_used_any`, `next_start_any` | `crates/kcore/src/frame_bitmap.rs` | Las piezas del bucle de `alloc_contiguous`. `last_used` (que recorre de a palabras) da el último marco ocupado de cualquier ventana, o ninguno si está entera libre. `next_start` salta a un comienzo alineado, mayor que ese marco, sin saltear ningún comienzo alineado. Todo comienzo que se saltea contiene un marco ocupado, así que el bucle solo devuelve ventanas libres y alineadas. |
| `mark_any` | `crates/kcore/src/frame_bitmap.rs` | Con hasta 128 marcos y cualquier `[start, end)` que recorra hasta 4 marcos (en cualquier lugar, también cruzando el borde entre palabras): `mark` deja exactamente esos marcos (dentro del rango) en el estado pedido, no toca ningún otro y mantiene la cuenta de libres. Lo usan `alloc_contiguous` y las regiones. Es la más lenta de `kcore` (unos 14 minutos). |
| `frames_any` | `crates/kcore/src/frame_bitmap.rs` | Con cualquier dirección y largo de 64 bits: `inner_frames` da exactamente los marcos enteros dentro de la región (`release_region`) y `outer_frames` los que la tocan (`reserve_region`). |
| `alloc_contiguous_small` | `crates/kcore/src/frame_bitmap.rs` | `alloc_contiguous` entero con hasta 8 marcos y cualquier `n` y alineación `<= 8`: entrega marcos que estaban libres, alineados y dentro del rango, y no toca ningún otro. |
| `alloc_contiguous_from_small` | `crates/kcore/src/frame_bitmap.rs` | La búsqueda por tramos (`alloc_contiguous_from`, que usa el kernel para no tener el lock del allocador mucho tiempo) con hasta 8 marcos, cualquier comienzo, `n` y alineación `<= 8` y cualquier presupuesto: si encuentra, entrega marcos que estaban libres, alineados, desde el comienzo pedido y dentro del rango, y no toca ningún otro; si se le acaba el presupuesto, no cambia nada y devuelve un comienzo alineado desde donde seguir, que avanza salvo con presupuesto 0; si no hay lugar, no cambia nada. |
| `new_any` (bitmap) | `crates/kcore/src/frame_bitmap.rs` | `FrameBitmap::new` con cualquier tamaño: todo ocupado, sin libres y con el invariante. |
| `segment_any` | `crates/kcore/src/elf.rs` | Con cualesquiera campos de un `PT_LOAD` y cualquier largo de archivo, sin pánicos ni desbordes. Si se acepta, el segmento cumple todo lo que `cell::spawn` da por cierto para mapearlo y copiarlo sin más controles: páginas enteras, dentro de `[USER_MIN, IMAGE_MAX)` sin desbordar (debajo de la pila de usuario y de su página de guarda), los datos dentro del archivo con `filesz <= memsz`, nunca W+X, permisos iguales a los del ELF, y cada byte del archivo en la dirección que pidió el ELF. |
| `header_any` | `crates/kcore/src/elf.rs` | Validar cualquier cabecera de hasta 64 bytes nunca entra en pánico. |
| `overlaps_any_sound` | `crates/kcore/src/elf.rs` | Si `overlaps_any` dice que un segmento válido no se solapa con los anteriores (hasta dos), es disjunto de cada uno. `push_disjoint` solo agrega con esa respuesta, así que, por inducción, los segmentos de una imagen aceptada son disjuntos y ninguna página se mapea dos veces. |
| `check_entry_any` | `crates/kcore/src/elf.rs` | Si `check_entry` acepta, la entrada cae en un segmento ejecutable. |
| `pick_respects_reserves` | `crates/kcore/src/sched.rs` | La elección del scheduler con *handoff*, con cualquier cola de hasta 5 hilos, cualquier elegibilidad y cualquier destino: elige un hilo de la cola (ninguno solo si está vacía); si alguno tiene reserva, el elegido la tiene (`tick_pick` de `Cpu.lean`); un destino con reserva corre (`pick_hint`); sin handoff, la elección es la de antes (el primero con reserva o el primero de la cola). Darle la CPU al destino sin mirar su reserva la rompe. |
| `kicks_are_sound` | `crates/kcore/src/sched.rs` | A qué núcleos avisar (IPI) que hay hilos listos, con cualquier conjunto de 8 núcleos ociosos y avisados, cualquier núcleo que avisa y hasta 16 hilos listos: solo a núcleos ociosos, ni al propio ni a uno ya avisado, nunca a más que los hilos listos sin núcleo avisado, y a alguno si queda un núcleo ocioso sin avisar y un hilo sin núcleo avisado. No excluir el núcleo propio la rompe. |
| `charge_any`, `refund_any`, `split_any`, `absorb_any` | `crates/kcore/src/quota.rs` | Con cualquier cuenta y cualquier cantidad, cada operación hace exactamente el paso del modelo de Lean (`Nsos/Quota.lean`): `charge` cobra solo dentro de la cuota disponible (`alloc`), `refund` devuelve solo lo usado (`release`), `split` le da a la hija exactamente `q` y se lo descuenta al supervisor (`spawn`), `absorb` suma lo de la hija muerta (`kill`). Ninguna crea ni pierde marcos. Que `charge` acepte un marco de más la hace fallar. |
| `spawn_quota_any` | `crates/abi/src/syscall.rs` | El argumento `quota` de `cell_spawn` (marcos abajo, reserva de CPU arriba): todo par que acepta `spawn_quota` vuelve igual al partirlo, y partir cualquier valor no desborda. |
| `encode_decode_any`, `decode_any` | `crates/abi/src/netcfg.rs` | La configuración de red que el kernel le da a `red`: toda configuración se codifica y se lee igual; lo que `decode` acepta vuelve a dar los mismos bytes (una sola codificación) y nunca tiene prefijo mayor que 32. No exigir ceros en un dato ausente la hace fallar. |
| `ipv4_text_any`, `parse_ipv4_any` | `crates/abi/src/netcfg.rs` | Una dirección escrita y vuelta a leer es la misma; el texto que acepta `parse_ipv4` (`ip=`, `dns=`) tiene una sola forma (sin ceros a la izquierda). Aceptar ceros a la izquierda la hace fallar. |
| `push_all_any`, `pop_into_any` | `crates/kcore/src/ring.rs` | El búfer de la consola, con cualquier contenido y posición: `push_all` guarda todas las partes de un mensaje, en orden y al final, o ninguna (una línea nunca queda cortada ni mezclada); `pop_into` saca los bytes más viejos en orden y deja el resto igual. |
| `switch_is_safe` | `crates/kcore/src/asid.rs` | Los identificadores de TLB (PCID) de KPTI, con cualquier secuencia de cambios de raíz, invalidaciones y raíces liberadas, contra un modelo de la TLB: cuando `switch` dice que no hace falta vaciar un identificador, la TLB de ese lugar solo tiene traducciones de esa misma raíz y vigentes (ninguna de otra cell, ninguna de una página desmapeada). Que `forget` no libere el lugar, o que `switch` no vacíe tras `invalidate`, la hace fallar. |
| `smp_switch_is_safe` | `crates/kcore/src/asid.rs` | Lo mismo con dos núcleos, cada uno con su TLB y sus lugares: cambios de raíz en cualquiera (una raíz cargada en un solo núcleo, como las cells de un hilo), desmapeos desde el núcleo que la tiene cargada (`invalidate_all`) y raíces liberadas (`forget_all`). Que `invalidate_all` no marque los otros núcleos la hace fallar. En el arnés, el núcleo se elige con un `if`: con el índice simbólico (`a[c]`), Kani 0.68 daba un contraejemplo que el arnés, corrido como Rust común con los mismos valores, no tiene. |
| `lookup_insert`, `lookup_insert_other` | `crates/ssh/src/known_hosts.rs` | La tabla de `known_hosts` (dos entradas cualesquiera, máquinas de hasta 2 bytes): si `insert` acepta, buscar esa máquina y puerto da la clave nueva y `classify` dice conocida; buscar otra máquina (distinta sin importar mayúsculas) u otro puerto da lo mismo que antes, aunque `insert` falle. |
| `lookup_remove`, `lookup_remove_other` | `crates/ssh/src/known_hosts.rs` | Después de `remove`, esa máquina no está y las demás dan lo mismo que antes. |
| `classify_matches` | `crates/ssh/src/known_hosts.rs` | `classify` dice lo mismo que `lookup`, como `KnownHosts.classify` en Lean: conocida si la guardada es esa clave, desconocida si no hay ninguna y cambiada (con la vieja, distinta) si hay otra. |
| `decode_short`, `decode_one` | `crates/ssh/src/known_hosts.rs` | Con cualquier contenido del objeto, de hasta una entrada: sin pánicos; lo que `decode` acepta vuelve a dar los mismos bytes con `encode` (una sola codificación). Con un largo más corto que el de una entrada solo se acepta la tabla vacía; el caso de una entrada va con el largo fijo, porque con largo simbólico la prueba no terminaba. |
| `check_item_any` | `crates/kcore/src/wait.rs` | Un ítem de `wait` aceptado pide al menos una señal, todas emitibles por el tipo de su objeto, con `reserved` en 0; memoria, puertos e imágenes nunca se aceptan. |
| `channel_signals_any` | `crates/kcore/src/wait.rs` | Con cualquier estado de canal, las señales son las del tipo y dicen exactamente lo que harían `recv` y `send`: `READABLE` sii hay mensaje, `PEER_CLOSED` sii el peer cerró, `WRITABLE` sii está abierto y su cola tiene lugar. |
| `deadline_any` | `crates/kcore/src/wait.rs` | El plazo de `wait` nunca desborda: con `At(d)`, `d = now + timeout` exacto y no vence antes; si no entra en 64 bits es "sin plazo". |
| `claims_exclusive` | `crates/kcore/src/irq.rs` | Una línea de interrupción reclamada no se vuelve a entregar hasta soltarla, reclamar o soltar otra no la cambia, y las líneas fuera de rango nunca se entregan. |
| `spread_picks_least` | `crates/kcore/src/irq.rs` | Con cualquier reparto previo y cualquier cantidad de núcleos en marcha: la línea nueva va a un núcleo en marcha (el 0 si no hay otro) que era el de menos líneas, solo cambia su cuenta (en una), y soltarla devuelve el reparto de antes. |
| `intx_any` | `crates/kcore/src/irq.rs` | Con cualquier `interrupt-map` de hasta dos entradas y cualquier máscara: sin pánicos, y todo INTID que devuelve la búsqueda es una SPI válida (32 a 1019). |
| `ecam_addr_in_region` | `crates/kcore/src/platform.rs` | La página de configuración de cualquier función PCI cae entera dentro de la región ECAM. |
| `decode_entry_any` | `crates/store/src/layout.rs` | Con cualquier entrada de 128 bytes leída del disco y cualquier tamaño de disco: sin panics ni overflows; si se acepta, el nombre es válido, los datos caen dentro del disco y fuera de las ranuras de superbloque, y codificarla da los mismos bytes. |
| `find_run_is_free` | `crates/store/src/alloc.rs` | Con cualquier mapa de bloques: el rango que devuelve está entero dentro del límite y libre, y después de marcarlo queda usado. Es la condición `Fresh` del modelo de Lean (`Store.crash_safe`). |
| `decode_any` | `crates/contract/src/proofs.rs` | Con cualquier mensaje que deje pasar el kernel (`validate`) y cualquier respuesta de `cap_info`, el servidor de `echo` en `Ready`: sin pánicos; si acepta, la etiqueta es de un mensaje que el cliente puede mandar ahí y se usaron exactamente sus datos y capacidades; si no, el canal vuelve en el mismo estado y se soltaron **todas** las capacidades recibidas. Un `NewChannel` aceptado trae un extremo creado para `note` (`channel_contract`). Quitar el `discard` de la rama de violación la hace fallar; que `is_channel` no compare el contrato, también. |
| `restore_decode_any` | `crates/contract/src/proofs.rs` | Con cualquier mensaje y cualquier respuesta de `cap_info`, la versión nueva en `Start`: sin pánicos; si acepta `Restore`, el estado es un objeto `Memory` con `READ` y **sin** `WRITE`, el extremo es un canal y se usaron exactamente las dos capacidades; si no, se soltaron todas. Ninguna versión nueva tipada recibe el estado escribible. Que `Mem<RO>` no prohíba `WRITE` la hace fallar. |
| `store_reading_decode_any` | `crates/contract/src/proofs.rs` | El cliente del almacén esperando la respuesta a `Read`, con cualquier mensaje y cualquier respuesta de `cap_info`: sin pánicos; si acepta, es `Data` o `FailMem` con exactamente una capacidad, un objeto `Memory` con `READ` y `WRITE` (el búfer de vuelta); si no, se soltaron todas y sigue esperando. Que el decodificador de `Mem` no compruebe tipo y derechos la hace fallar. |
| `try_send_any` | `crates/contract/src/proofs.rs` | `try_send` con cualquier resultado de la syscall: si se mandó, no se soltó nada; con la cola llena, el canal vuelve en el mismo estado y se soltó la capacidad del mensaje; si falló, se soltó también y el canal se cerró. No soltar la capacidad con la cola llena la hace fallar. |
| `roundtrip_echo`, `roundtrip_endpoint` | `crates/contract/src/proofs.rs` | Un `Echo` con cualquier texto y un `NewChannel` con cualquier handle válido se codifican en un mensaje que el kernel acepta y se decodifican igual (nada se trunca). |
| `check_any` | `crates/contract/src/proofs.rs` | Con cualquier tabla de hasta tres transiciones, el control de contratos no entra en pánico, y si acepta, ningún estado mezcla direcciones, cada etiqueta lleva a un solo estado y la cota no supera la cantidad de transiciones. |

`check_invariants` (en `cspace.rs`) también corre en los tests unitarios.

### Mutaciones de ARM64

Para comprobar que las pruebas de `paging_arm64` no pasan por casualidad,
cada una de estas mutaciones del codec las hace fallar: quitar PXN de las
páginas de cells (`hw_agrees_with_view` y `map_then_hw`), no poner
`APTable[0]` en las tablas del kernel, no poner `APTable[1]` en las de
solo lectura, y decodificar NX siempre desde PXN (`hw_agrees_with_view`).

### Mutaciones del allocador de marcos

Cada una hace fallar la prueba indicada: no saltear en `alloc` los bits que
sobran después del último marco (`alloc_any`), quitar el control de
`DoubleFree` (`free_any`), saltar un hueco sin redondear a la alineación
(`next_start_any`) y redondear `release_region` hacia afuera
(`frames_any`).

Los invariantes se cuentan por palabra (`count_ones` sobre máscaras), no
marco a marco: con un recuento marco a marco CBMC pasó los 6 GB en
`free_any`. `alloc_contiguous` entero con 72 marcos se queda sin memoria
aun con `n` y la alineación concretos (CBMC desenrolla el bucle interno en
cada vuelta del externo), por eso se prueba por piezas y entero solo con 8
marcos. El host lo recorre con más marcos en `matches_reference_model`.

### Mutaciones del CSpace

Que `insert` no tenga en cuenta las reservas (el control de antes) hace
fallar `reserved_after_insert`: la reserva se queda sin lugar en el límite
y en los slots. Que `index_nospec` no enmascare el índice hace fallar
`index_nospec_any`; que `nospec::bound` no acote el tamaño hace fallar
`bound_any`.

### Mutación de `wait`

Activar `WRITABLE` aunque el peer esté cerrado (cambiar el `else if` de
`channel_signals` por un `if`) hace fallar `channel_signals_any`.

### Mutación de `mem_unmap`

Aceptar un mapeo más grande que el rango pedido (`l >= len` en vez de
`l == len`, o sea desmapear un objeto entero cuando se pidió una parte) hace
fallar `unmap_target_exact`.

### Mutaciones de las interrupciones

Reclamar una línea sin mirar si ya tiene dueño hace fallar
`claims_exclusive`; aceptar del `interrupt-map` una SPI mayor que 987 (un
INTID fuera de rango) hace fallar `intx_any`.

### Mutaciones de ACPI y VT-d

Cada una hace fallar la prueba indicada: no enmascarar la dirección de una
hoja (`entries_any`), índices de 10 bits en vez de 9 (`index_any`), aceptar
estructuras de largo 0 en la DMAR (`next_item_any`: el recorrido no
avanza), y aceptar una tabla más larga que los bytes que hay
(`table_any`). Una entrada de remapeo sin verificación de origen hace fallar
`irte_any`. Una STE en paso directo (`ste_any`), un CD sin abortar en
fallo (`cd_any`), «llena» sin mirar el bit de vuelta (`queue_any`) y un
`iommu-map` que acepta el identificador justo después del rango
(`sid_map_any`). Armar tramas sin comprobar la etiqueta o el número de pedazo
(`lossy_any`: sin la etiqueta, el principio de una trama se pega al final
de la siguiente; sin el número, se pierde el pedazo del medio y sale igual).

### Mutaciones del device tree y de la plataforma

Cada una hace fallar la prueba indicada: comparar con la RAM la región sin
redondear a páginas (`mmio_never_touches_ram`), no avanzar el primer
puerto libre (`io_ranges_disjoint`, `io_two_ranges_disjoint`), no alinear
el rango (`io_ranges_disjoint`), validar solo el inicio del acceso y no su
fin (`pio_access_in_range`), no exigir que entre la página entera de
configuración (`ecam_addr_in_region`), que `END_NODE` no avance
(`token_any`) y sumar las celdas en 32 bits (`reg_entry_any`).

El iterador de nodos (`Fdt::nodes`) es demasiado grande para Kani (con 12
bytes de bloque CBMC no termina en 10 minutos). Lo que lee pasa entero por
`token`, `reg_entry` y `translate_ranges`, que sí están probados, y los
tests en el host lo recorren con cada byte de un árbol alterado, cada
truncamiento y miles de árboles con bytes al azar (también el DTB real de
QEMU).

### Mutaciones del validador ELF

Cada una hace fallar la prueba indicada: quitar el control W^X,
`filesz <= memsz` o el control de que los datos estén dentro del archivo;
cambiar el tope `IMAGE_MAX` por `USER_MAX` (un segmento podría pisar la
pila); y redondear `memsz` sin sumar el desplazamiento dentro de la
página (`segment_any`); comparar solapes solo por el inicio del segmento
(`overlaps_any_sound`); y aceptar una entrada en un segmento no ejecutable
(`check_entry_any`).

`parse` entero es demasiado grande para Kani: con un archivo simbólico de
120 bytes (cabecera y una cabecera de programa), CBMC se queda sin memoria
con 6 GB. Por eso se divide en `header`, `segment`, `push_disjoint` (con
`overlaps_any`) y `check_entry`, que están probados. Lo que queda es el
bucle sobre la tabla, que lee con aritmética comprobada y no puede entrar
en pánico. El test `pseudo_fuzz_never_panics` lo recorre en el host con
50 000 cabeceras alteradas y comprueba las mismas propiedades sobre la
imagen aceptada.

## Límites

Kani explora estados chicos (CSpace de 3 slots, grafos de 2 o 3 nodos). Los
errores de este tipo de código suelen aparecer ya con tamaños chicos, pero no
es una demostración para cualquier tamaño: eso lo dan las demostraciones de
Lean sobre el modelo, y los tests derivados del modelo conectan ambos.

Para que el verificador termine, el código evita realocaciones de `Vec` en
los caminos verificados (capacidad reservada de antemano) y usa bucles
simples. Si una prueba se queda sin memoria, ese es el primer lugar a mirar.

Tampoco termina con divisiones o restos de 64 bits por una constante que no
es potencia de 2: con `kcore::clock::coarse` (el reloj sin la capacidad
`Clock`, `t − t mod 10⁶`) una sola prueba pasó la hora y media de la CI, y
reescribirla con el recíproco en punto fijo tampoco alcanzó. Sus
propiedades las demuestra Lean (`Nsos/Clock.lean`) para cualquier natural, y
los tests de `clock.rs` las comprueban sobre `u64` con 200 000 valores
repartidos y los bordes.

## Uso

```sh
cargo install --locked kani-verifier --version 0.68.0
cargo kani setup
make kani                       # todas (unos 20 minutos)
cd crates/kcore && cargo kani --harness hw_agrees_with_view   # ARM64, segundos
cd crates/kcore && cargo kani --harness remove_any   # una sola
```

No correr pruebas en paralelo (`-j`): algunas usan varios GB de memoria.
