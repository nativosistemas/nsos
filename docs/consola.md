# Consola interactiva

nsos tiene una consola en el puerto serie: la cell `consola`. En QEMU es la
misma terminal donde corre `make run` (o `make run-arm`); en la Raspberry Pi,
la del adaptador USB-serie ([raspberry-pi.md](raspberry-pi.md)).

```
consola de nsos; "ayuda" lista los comandos
nsos> eco hola
hola
nsos> tiempo
nsos arrancó hace 3,135 s
```

| Comando | Qué hace |
|---|---|
| `ayuda` | lista los comandos |
| `eco <texto>` | repite el texto |
| `tiempo` | hace cuánto arrancó nsos |
| `red` | la configuración de red: dirección, puerta de enlace y servidor de nombres, y si cada uno vino por DHCP o es fijo (`ip=`, `dns=`; [red.md](red.md)); solo si hay red |
| `dns <nombre> [servidor]` | la dirección IPv4 de un nombre, por DNS; el servidor es el de la configuración (DHCP) si no se dice ([red.md](red.md)); solo si hay red |
| `tcp <máquina> <puerto> <texto>` | se conecta por TCP, manda el texto y muestra lo que llega unos segundos ([red.md](red.md)); la máquina va en números o por nombre; solo si hay red |
| `ssh <usuario>@<máquina> [puerto]` | se conecta por SSH a otra máquina (en números o por nombre); `~.` corta ([ssh.md](ssh.md)); solo si hay red |
| `claves` | las claves de servidores SSH conocidas: máquina, puerto y huella ([ssh.md](ssh.md)) |
| `olvidar <máquina> [puerto]` | borra la clave conocida de ese servidor (puerto 22 si no se dice), para aceptar una nueva ([ssh.md](ssh.md)) |
| `limpiar` | borra la pantalla |
| `salir` | termina la consola |

Edición mínima: letras ASCII, borrar (`Backspace`) y Enter. Las flechas y
los demás escapes se ignoran.

## Cómo funciona

* El kernel tiene un canal con el contrato `terminal` (un flujo,
  [contratos.md](contratos.md)) cuyo otro extremo le da solo a la cell
  `consola` al arrancarla. Un hilo del kernel mira el puerto serie cada
  10 ms y manda lo que llegó en un mensaje `Keys`; si la cola de la cell
  está llena, lo descarta (nunca espera: la regla de los flujos).
* La cell manda su salida en mensajes `Out`, y el kernel la escribe **tal
  cual**. Lo que cualquier otra cell escribe con `debug_log` sale siempre
  con su nombre adelante (`[ping] ...`): ninguna puede hacerse pasar por la
  consola ni por otra cell.
* Si hay un disco virtio-blk, el kernel arranca también el almacén y le da
  a la consola una raíz del dueño 1 (capacidad 4). Ahí guarda las claves de
  los servidores SSH, en el objeto `known_hosts`. Sin disco, las guarda
  solo en memoria hasta que se apaga.
* Solo la cell que tiene la terminal lee el teclado: nadie más tiene ese
  extremo y las capacidades no se fabrican (`System.no_forging`).

## Límites

* El puerto serie se mira cada 10 ms, sin interrupciones. Teclear anda;
  pegar mucho texto de golpe puede perder bytes (la FIFO del UART es chica).
* En la demo, los mensajes de las otras cells se mezclan con lo que se
  teclea.

## Pruebas

`tools/terminal-test.py` (lo corren `make smoke` y `make smoke-arm`)
arranca nsos con `test-consola`, teclea comandos de a un byte por el puerto
serie y comprueba las respuestas, el borrado, que la salida no lleve
prefijo y que nsos termine bien después de `salir`.
