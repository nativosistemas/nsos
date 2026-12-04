# Red: TCP/IP en una cell

nsos habla TCP/IPv4 desde la cell `red`, sobre el driver `virtnet`. Es el
segundo paso hacia SSH desde nsos (ver la [hoja de ruta](hoja-de-ruta.md)).

```
nsos> tcp 10.0.2.2 7777 hola
conectado
eco: hola
(conexión cerrada)
```

## Las piezas

| Pieza | Qué hace |
|---|---|
| `virtnet` | Driver virtio-net en user-space. Con el flujo `eth` pasa tramas Ethernet crudas, de hasta 1514 bytes, en pedazos que entran en un mensaje. |
| `red` | La pila TCP/IP (`crates/tcpip`, sobre [smoltcp](https://github.com/smoltcp-rs/smoltcp)), sin heap. Es la única cell con el canal de `virtnet`. |
| `tcp` | Contrato para pedir conexiones a `red`, de a una: `Connect` → `Connected` (con el canal de la conexión) o `Refused`. |
| `tcp_data` | Una conexión: flujo con `Send` y `Recv`. Cerrar el canal cierra la conexión. |

Una cell solo usa la red si tiene un canal `tcp` (o el de una conexión): las
capacidades no se fabrican. Hoy lo tiene la consola (`tcp <ip> <puerto>
<texto>`), que le pasa una conexión ya abierta a la cell `ssh`
([ssh.md](ssh.md)).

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

La dirección es fija: 10.0.2.15/24 con la puerta de enlace en 10.0.2.2, la
de la red de usuario de QEMU, donde 10.0.2.2 es el host. QEMU arranca con
red si se le agrega una placa virtio-net:

```sh
tools/run-qemu.sh -netdev user,id=n0 -device virtio-net-pci,netdev=n0,romfile=
```

## Límites

* Sin DHCP ni DNS: la IP es fija y las direcciones van en números.
* Solo conexiones salientes desde la consola; `red` ya sabe escuchar
  (`Net::listen`), pero todavía no hay contrato para eso.
* Sin cifrado: lo que va por TCP va en claro. Para eso está `ssh`
  ([ssh.md](ssh.md)).
* `red` ve todo el tráfico de sus clientes: es de confianza para ellos (no
  para el resto del sistema).
* En la Raspberry Pi 4 todavía no hay red: falta el driver de su Ethernet.

## Pruebas

* `crates/tcpip`: dos pilas conectadas en el host (conexión, más de un
  segmento, cierre, conexión rechazada).
* Fuzzing: `tcpip` (tramas cualesquiera contra la pila con una conexión
  saliente y un puerto escuchando) y `frag` (pedazos perdidos con tramas de
  tamaño real).
* Kani: `frag::lossy_any` y `frag::roundtrip_any`.
* `tools/terminal-test.py` (en `make smoke` y `make smoke-arm`): QEMU con red
  de usuario, un servidor en el host que contesta `eco: <línea>` y 600
  bytes más (varios segmentos), y la consola que se conecta con `tcp`.
