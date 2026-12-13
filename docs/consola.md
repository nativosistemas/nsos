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
| `red` | la dirección, la puerta de enlace y el servidor de nombres, y de dónde salieron (DHCP o fijos) ([red.md](red.md)) |
| `dns <nombre>` | la dirección de un nombre |
| `tcp <máquina> <puerto> <texto>` | se conecta por TCP, manda el texto y muestra lo que llega unos segundos ([red.md](red.md)) |
| `ssh <usuario>@<máquina> [puerto]` | se conecta por SSH a otra máquina; `~.` corta ([ssh.md](ssh.md)) |
| `limpiar` | borra la pantalla |
| `salir` | termina la consola |

Una máquina es una dirección (`10.0.2.2`) o un nombre, que `red` resuelve
por DNS. Los comandos de red solo andan si hay red.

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
