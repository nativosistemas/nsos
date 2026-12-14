# Red: TCP/IP en una cell

nsos habla TCP/IPv4 desde la cell `red`, sobre el driver `virtnet`. Toma
la dirección por DHCP y resuelve nombres por DNS. Encima corre SSH
([ssh.md](ssh.md)).

```
nsos> tcp 10.0.2.2 7777 hola
conectado
eco: hola
(conexión cerrada)
nsos> dns nsos.prueba 10.0.2.2
nsos.prueba: 10.0.2.2
nsos> red
dirección: 10.0.2.15/24 (DHCP)
puerta de enlace: 10.0.2.2
servidor de nombres: 10.0.2.3 (DHCP)
```

## Las piezas

| Pieza | Qué hace |
|---|---|
| `virtnet` | Driver virtio-net en user-space. Con el flujo `eth` pasa tramas Ethernet crudas, de hasta 1514 bytes, en pedazos que entran en un mensaje. |
| `red` | La pila TCP/IP (`crates/tcpip`, sobre [smoltcp](https://github.com/smoltcp-rs/smoltcp)), sin heap, con los clientes DHCP y DNS de smoltcp. Es la única cell con el canal de `virtnet`. |
| `tcp` | Contrato para pedirle cosas a `red`, de a una: `Connect` → `Connected` (con el canal de la conexión) o `Refused`; `Resolve` (un nombre) → `Resolved` (la dirección) o `Unresolved`. |
| `tcp_data` | Una conexión: flujo con `Send` y `Recv`. Cerrar el canal cierra la conexión. |

Una cell solo usa la red si tiene un canal `tcp` (o el de una conexión): las
capacidades no se fabrican. Hoy lo tiene la consola (`dns`, `tcp` y `ssh`),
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

El kernel le da a `red` un objeto de memoria de solo lectura con la
configuración (`nsos_abi::netcfg`, 14 bytes). Sale de la línea de comandos
del kernel:

| Argumento | Qué fija |
|---|---|
| `ip=a.b.c.d/n` o `ip=a.b.c.d/n,g.g.g.g` | dirección, prefijo y puerta de enlace; sin DHCP |
| `dns=a.b.c.d` | el servidor DNS, en vez del que da DHCP |

Un valor mal escrito (`ip=10.0.2.15/33`, `dns=01.2.3.4`) se avisa en la
consola y no se usa. Los números van sin ceros a la izquierda. El formato
tiene banderas para cada dato y los campos sin usar en cero, así que cada
configuración tiene una sola codificación: `red` rechaza cualquier otra
(ver la tabla de Kani en [kani.md](../verification/kani.md)).

Sin `ip=`, `red` pide la dirección por **DHCP** (el cliente de smoltcp). En
la red de usuario de QEMU recibe 10.0.2.15/24, con la puerta de enlace en
10.0.2.2 (el host) y el DNS en 10.0.2.3:

```
[red] red: pido la dirección por DHCP (MTU 1514 bytes)
[red] red: DHCP: 10.0.2.15/24, puerta de enlace 10.0.2.2, DNS 10.0.2.3
```

Con `ip=`, la configuración es fija y no hay DHCP. Con `dns=`, ese
servidor se usa aunque DHCP dé otro. El comando `red` de la consola muestra
la configuración en uso y de dónde salió cada dato (pide `Info` y `red`
contesta `Config` enseguida).
Mientras no hay dirección, los pedidos de los clientes esperan; si sigue
sin haber cuando vence su plazo (10 s para conectar, 15 s para un nombre),
se rechazan con `TimedOut`. Si DHCP pierde la dirección (el préstamo
vence sin renovarse), `red` la saca y lo dice.

QEMU arranca con red si se le agrega una placa virtio-net:

```sh
tools/run-qemu.sh -netdev user,id=n0 -device virtio-net-pci,netdev=n0,romfile=
```

## Nombres (DNS)

`Resolve` lleva un nombre y, opcionalmente, el servidor al que preguntar
(`0.0.0.0` es el fijo de `dns=` o, si no hay, el que dio DHCP). `red` pregunta por un registro A
(IPv4) con el cliente DNS de smoltcp, de a un nombre: el contrato no deja
mandar otro pedido hasta que llega la respuesta. Contesta `Resolved` con la
dirección o `Unresolved` con un código: `0` si el servidor no conoce el
nombre o no contestó (smoltcp reintenta durante 10 s), `InvalidArgs` si el
nombre no es válido, `Unsupported` si no hay servidor y `TimedOut` si no
hubo dirección a tiempo.

Un nombre válido tiene letras y dígitos ASCII, `-` (no al principio ni al
final de una etiqueta) y `.` entre etiquetas de 1 a 63 bytes, hasta 253
bytes y con un punto final opcional (`nsos_tcpip::valid_name`). Una
dirección en números no es un nombre: la consola no la pregunta.

En la consola:

* `dns <nombre> [servidor]` muestra la dirección.
* `tcp` y `ssh` aceptan un nombre donde antes iba la dirección
  (`ssh pablo@servidor.lan`), y lo resuelven con el servidor de la
  configuración.

La respuesta solo se toma si viene del servidor al que se preguntó, desde
el puerto 53, al puerto y con el identificador de la consulta, que salen
al azar: la semilla de la pila sale de la syscall `random`. Lo mismo vale
para los números de secuencia de TCP y el identificador de DHCP. Antes la
semilla era siempre cero.

## Límites

* DHCP y DNS sin autenticar: quien esté en la misma red puede dar una
  dirección falsa o contestar antes que el servidor (ver
  [amenazas.md](amenazas.md), punto 19). Para SSH, la defensa es la huella
  de la clave del servidor.
* Solo IPv4, un servidor DNS por consulta y una consulta por vez; sin
  caché (cada `tcp` o `ssh` por nombre pregunta de nuevo).
* Solo conexiones salientes desde la consola; `red` ya sabe escuchar
  (`Net::listen`), pero todavía no hay contrato para eso.
* Sin cifrado: lo que va por TCP va en claro. Para eso está `ssh`
  ([ssh.md](ssh.md)).
* `red` ve todo el tráfico de sus clientes: es de confianza para ellos (no
  para el resto del sistema).
* En la Raspberry Pi 4 todavía no hay red: falta el driver de su Ethernet.

## Pruebas

* `crates/tcpip`: dos pilas conectadas en el host (conexión, más de un
  segmento, cierre, conexión rechazada) y una pila contra un router de
  mentira escrito en la prueba, que contesta ARP, DHCP y DNS: la dirección,
  la puerta de enlace y el DNS que da DHCP; sin DHCP no hay dirección ni se
  conecta; un nombre que existe, uno que no (NXDOMAIN), uno que el servidor
  no contesta, nombres inválidos, sin servidor, un servidor pedido en
  `Resolve`, y que una respuesta desde otra dirección que la del servidor
  no se toma.
* Fuzzing: `tcpip` (tramas cualesquiera contra la pila con una conexión
  saliente, un puerto escuchando, el cliente DHCP o una consulta de DNS en
  curso) y `frag` (pedazos perdidos con tramas de tamaño real).
* Kani: `frag::lossy_any` y `frag::roundtrip_any`.
* `tools/terminal-test.py` (en `make smoke` y `make smoke-arm`): QEMU con red
  de usuario; `red` toma 10.0.2.15/24 por DHCP; un servidor en el host que
  contesta `eco: <línea>` y 600 bytes más (varios segmentos), y la consola
  que se conecta con `tcp`. Un servidor DNS en el host (127.0.0.1:53, que
  para nsos es 10.0.2.2) conoce `nsos.prueba`: `dns nsos.prueba 10.0.2.2`
  da su dirección (también en mayúsculas y con punto final), un nombre que
  no conoce da «no encontré» y uno inválido no se pregunta. `tcp
  no-existe.invalid ...` prueba el camino por nombre con el DNS de QEMU.
  Escuchar en el puerto 53 pide root o `sudo sysctl -w
  net.ipv4.ip_unprivileged_port_start=53` (la CI lo hace); sin eso, esa
  parte se saltea con un aviso.
* Kani: `netcfg::encode_decode_any` (toda configuración vuelve igual),
  `netcfg::decode_any` (lo que se acepta tiene una sola codificación y
  prefijo de hasta 32), `netcfg::ipv4_text_any` y `netcfg::parse_ipv4_any`
  (una dirección escrita y leída es la misma; el texto aceptado tiene una
  sola forma).
* `tools/dns-test.py` (en `make smoke` y `make smoke-arm`; pide el puerto 53
  como el anterior): dos arranques en la red 10.0.5.0/24. Con `dns=` y
  DHCP, `red` muestra 10.0.5.20/24 (DHCP) y el servidor fijo, y los nombres
  se preguntan a ese y no al de DHCP. Con `ip=10.0.5.30/24,10.0.5.2`,
  `red` muestra la dirección fija, no se pide DHCP y no hay servidor de
  nombres. Mutaciones que la hacen fallar: el kernel ignora `dns=`; `red`
  ignora `ip=`; `red` ignora el servidor fijo.
