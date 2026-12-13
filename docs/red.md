# Red: TCP/IP en una cell

nsos habla TCP/IPv4 desde la cell `red`, sobre el driver `virtnet`. La
dirección sale de DHCP y los nombres se resuelven por DNS.

```
nsos> red
dirección: 10.0.2.15/24 (DHCP)
puerta de enlace: 10.0.2.2
servidor de nombres: 10.0.2.3 (DHCP)
nsos> dns servidor.prueba
servidor.prueba: 10.0.5.2
nsos> tcp 10.0.2.2 7777 hola
conectado
eco: hola
(conexión cerrada)
```

## Las piezas

| Pieza | Qué hace |
|---|---|
| `virtnet` | Driver virtio-net en user-space. Con el flujo `eth` pasa tramas Ethernet crudas, de hasta 1514 bytes, en pedazos que entran en un mensaje. |
| `red` | La pila TCP/IP (`crates/tcpip`, sobre [smoltcp](https://github.com/smoltcp-rs/smoltcp)), sin heap, con DHCP y DNS. Es la única cell con el canal de `virtnet`. |
| `tcp` | Contrato con `red`, un pedido por vez: `Connect` → `Connected` (con el canal de la conexión) o `Refused`; `Resolve` (un nombre) → `Resolved` (la dirección) o `NotFound`; `Info` → `Config` (dirección, puerta de enlace, servidor de nombres y de dónde salió cada uno). |
| `tcp_data` | Una conexión: flujo con `Send` y `Recv`. Cerrar el canal cierra la conexión. |

Una cell solo usa la red si tiene un canal `tcp` (o el de una conexión): las
capacidades no se fabrican. Hoy lo tiene la consola (`red`, `dns`, `tcp`),
que le pasa una conexión ya abierta a la cell `ssh` ([ssh.md](ssh.md)).

## Sin esperar a nadie

`eth` y `tcp_data` son flujos (un solo estado, mensajes en los dos
sentidos): una punta tiene que mandar sin esperar (`Contract.stream_unbounded`).

* `virtnet` manda los pedazos de cada trama sin esperar: si la cola de `red`
  se llena, se pierde un pedazo y `red` descarta la trama entera, como una
  trama perdida en la red. Cada pedazo lleva su número y la etiqueta de su
  trama, así nunca se arma una trama con pedazos de otra
  (`nsos_link::frag`, Kani `lossy_any`).
* `red` manda a sus clientes sin esperar, pero sin perder nada: lo que un
  cliente no saca de su cola queda en el búfer de la conexión, y TCP frena
  al otro lado.

## Configuración

Sin nada, `red` pide la dirección, la puerta de enlace y el servidor de
nombres por DHCP. La línea de comandos del kernel puede fijarlos (el kernel
se los pasa a `red` en un objeto de memoria de solo lectura,
`nsos_abi::netcfg`):

| Argumento | Qué hace |
|---|---|
| `ip=a.b.c.d/n` o `ip=a.b.c.d/n,g.g.g.g` | Dirección y prefijo fijos, con puerta de enlace optativa. No se pide DHCP. |
| `dns=a.b.c.d` | Servidor de nombres fijo, en vez del de DHCP. |

Un argumento mal escrito (por ejemplo `ip=10.0.2.15` sin prefijo, un número
de más de 255 o con ceros a la izquierda) se avisa al arrancar y no se usa.

En la red de usuario de QEMU, DHCP da 10.0.2.15/24, la puerta de enlace
10.0.2.2 (el host) y el servidor de nombres 10.0.2.3 (QEMU pregunta al del
host). QEMU arranca con red si se le agrega una placa virtio-net:

```sh
tools/run-qemu.sh -netdev user,id=n0 -device virtio-net-pci,netdev=n0,romfile=
```

Un pedido de conexión o de un nombre que llega antes de que DHCP dé la
dirección espera hasta su plazo (10 s para conectar, 12 s para un nombre).

## Nombres

`red` resuelve nombres con DNS (registros A, IPv4). Antes de preguntar,
comprueba que sea un nombre de máquina (`nsos_tcpip::name::valid`, RFC
1123: letras, dígitos y guiones, etiquetas de 1 a 63 bytes, 253 en total,
y la última etiqueta no es solo dígitos). Así lo que parece una dirección
mal escrita (`10.0.5.999`) nunca sale a la red como pregunta. Una pregunta
por vez.

## Números al azar

La semilla de la pila sale de la syscall `random`: con ella se eligen los
números de secuencia de TCP, los puertos y los identificadores de DNS y de
DHCP. Antes era 0 y todo eso era predecible; quien adivina el identificador
y el puerto de una pregunta de DNS puede falsificar la respuesta. Sin
números al azar (`sin-azar`), `red` usa el reloj y lo avisa.

## Límites

* DHCP y DNS no están autenticados (no hay DNSSEC): alguien en la red local
  puede dar una dirección o una respuesta falsa. `ssh` lo detecta con la
  huella de la clave del servidor; `tcp` no.
* Solo IPv4 y registros A; un servidor de nombres (el primero que dé DHCP).
* Solo conexiones salientes desde la consola; `red` ya sabe escuchar
  (`Net::listen`), pero todavía no hay contrato para eso.
* Sin cifrado: lo que va por TCP va en claro. Para eso está `ssh`
  ([ssh.md](ssh.md)).
* `red` ve todo el tráfico de sus clientes: es de confianza para ellos (no
  para el resto del sistema).
* En la Raspberry Pi 4 todavía no hay red: falta el driver de su Ethernet.

## Pruebas

* `crates/tcpip`: dos pilas conectadas en el host (conexión, más de un
  segmento, cierre, conexión rechazada), y una pila contra un servidor DHCP
  y DNS de prueba (`tests/dhcp_dns.rs`): la dirección por DHCP, el servidor
  de nombres de DHCP o uno fijo que gana, nombres que existen y que no,
  nombres inválidos que no salen a la red, dirección fija sin DHCP, y que
  la semilla cambie los identificadores.
* Fuzzing: `tcpip` (tramas cualesquiera contra una pila con una conexión
  saliente, un puerto escuchando y una pregunta de DNS en curso, y contra
  otra pidiendo DHCP) y `frag` (pedazos perdidos con tramas de tamaño
  real).
* Kani: `frag::lossy_any`, `frag::roundtrip_any`, `name::valid_any` (lo que
  acepta es un nombre de máquina) y, en `nsos_abi::netcfg`,
  `encode_decode_any`, `decode_any`, `ipv4_text_any` y `parse_ipv4_any`.
* Lean: `Contract.tcp_check` (el contrato con `Resolve` e `Info`: un pedido
  por vez, cota 1).
* `tools/dns-test.py` (en `make smoke` y `make smoke-arm`): QEMU con la red
  de usuario en 10.0.5.0/24 y un servidor de nombres de prueba en el host.
  Por DHCP: `red` muestra la dirección que dio DHCP, `dns` resuelve un
  nombre y no encuentra otro, lo que no es un nombre no sale a la red y
  `tcp` se conecta por nombre. Con `ip=`: la dirección fija, sin DHCP y sin
  servidor de nombres.
* `tools/terminal-test.py` (en `make smoke` y `make smoke-arm`): QEMU con red
  de usuario, `red` muestra lo que dio DHCP, un servidor en el host que
  contesta `eco: <línea>` y 600 bytes más (varios segmentos), y la consola
  que se conecta con `tcp`.
