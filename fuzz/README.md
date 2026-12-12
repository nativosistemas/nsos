# Fuzzing en el host

Objetivos de [`cargo-fuzz`](https://github.com/rust-fuzz/cargo-fuzz)
(libFuzzer con AddressSanitizer) sobre el código que lee datos de afuera.
Complementan a Kani (que demuestra propiedades para entradas acotadas) y a
`caos` (el fuzzer de syscalls que corre dentro de QEMU): acá las entradas
son de cualquier largo y el fuzzer se guía por la cobertura.

| Objetivo | Qué recibe | Qué comprueba, además de no entrar en pánico |
|---|---|---|
| `elf` | El ELF de una cell (`kcore::elf::parse`) | Lo que acepta cumple las reglas del cargador: segmentos en páginas enteras, dentro del espacio de la imagen, con los datos dentro del archivo, W^X, sin solaparse, y la entrada en un segmento ejecutable |
| `fdt` | El device tree del firmware (`kcore::fdt`) | Recorrerlo entero termina, y todo nombre y valor está dentro del blob |
| `msg` | Un mensaje de IPC (`Message::from_bytes`) | Lo aceptado cumple `validate`, y serializarlo da los mismos bytes |
| `link` | Tramas del enlace entre máquinas (`crates/link`) | Sin la clave, nada se acepta. Con un atacante en el medio que cambia, repite y pierde tramas, se aceptan exactamente las intactas y en orden, con sus datos tal cual |
| `store` | Un disco del almacén con bytes cambiados (`crates/store`) | Si monta, cada objeto está dentro del disco y coincide con su hash; escribir no entra en pánico y lo confirmado sigue ahí al volver a montar |
| `tcpip` | Tramas de la red contra la pila de `red` (`crates/tcpip`, smoltcp), con una conexión saliente, un puerto escuchando, el cliente DHCP (según el primer byte) y una consulta de DNS siempre en curso | Lo que manda nunca pasa del MTU; la configuración que acepta de DHCP tiene un prefijo de 32 o menos |
| `frag` | Tramas partidas en pedazos para el flujo `eth` (`nsos_link::frag`), con pedazos perdidos | Cada trama que sale es una de las enviadas; las que no perdieron pedazos salen |
| `ssh` | Bytes de un servidor SSH contra la sesión del cliente (`crates/ssh`, sobre sunset), con una persona que acepta la clave y escribe una contraseña | Sin pánicos ni bucles: la sesión termina o espera más bytes |
| `acpi` | Tablas ACPI del firmware (`kcore::acpi`): RSDP, RSDT/XSDT, DMAR | Una tabla aceptada mide lo que dice su cabecera; la DMAR respeta los límites de unidades y dispositivos, y cada dispositivo que lista tiene unidad |

## Uso

Hace falta el nightly fijado (el mismo que Kani) y `cargo-fuzz`:

```sh
rustup toolchain install nightly-2026-08-21 --profile minimal
cargo install --locked cargo-fuzz --version 0.13.2
make fuzz                      # 60 s por objetivo
make fuzz FUZZ_SECONDS=600     # más tiempo
tools/fuzz.sh 30 elf link      # algunos objetivos
```

El corpus que se va encontrando queda en `fuzz/corpus/<objetivo>` (no se
sube al repo; la CI lo guarda en su caché entre corridas). Las semillas
iniciales están en `fuzz/seeds/<objetivo>`: un ELF mínimo, el device tree
de QEMU `virt`, un mensaje válido y un RSDP, una XSDT y una DMAR. `link` y `store` arman sus entradas
válidas ellos mismos.

Si un objetivo falla, la entrada queda en `fuzz/artifacts/<objetivo>/` (en
la CI, como artefacto `fuzz-artifacts`). Para repetirla:

```sh
cd fuzz && cargo +nightly-2026-08-21 fuzz run <objetivo> artifacts/<objetivo>/<archivo>
```

Un fallo encontrado así se arregla con un test en la crate que lo reproduzca.

## Mutaciones

Para comprobar que cada objetivo sirve, se sembró un error a mano en el
código que prueba y se corrió el fuzzer desde las semillas:

| Objetivo | Error sembrado | Lo encontró en |
|---|---|---|
| `elf` | Aceptar segmentos W+X | 6 s |
| `msg` | No llamar a `validate` en `from_bytes` | 2 s |
| `link` | Aceptar saltos de secuencia (`<` en vez de `!=`) | 2 s |
| `fdt` | Indexar el valor de una propiedad sin verificar | 2 s |
| `store` | No comparar el hash de los datos al montar | 3 s |
| `acpi` | Indexar una estructura de la DMAR sin verificar | 2 s |
| `tcpip` | Leer un byte de más de una trama de 101 bytes o más | 3 s |

(Tiempos incluyendo la compilación incremental.)
