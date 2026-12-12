# SSH desde la consola

La consola de nsos ([consola.md](consola.md)) se conecta por SSH a otra
máquina con el comando `ssh`:

```
nsos> ssh pablo@10.0.2.2
clave del servidor (ssh-ed25519):
  SHA256:zCxpsXvd4P0WpbXtIZNlrmLcAX72iMBRpGxVBHUNvvk
¿es la que esperás? (s/n) s
contraseña de pablo@10.0.2.2:
pablo@servidor:~$ ...
pablo@servidor:~$ ~.
ssh: cortado con ~.
nsos>
```

`ssh usuario@máquina [puerto]`; el puerto es 22 si no se dice. La máquina
va en números o por nombre (`ssh pablo@servidor.lan`), que se resuelve por
DNS. Hace falta red ([red.md](red.md)).

## Las piezas

| Pieza | Qué hace |
|---|---|
| `crates/ssh` | La sesión del cliente sobre [sunset](https://github.com/mkj/sunset) 0.6 (sin heap, sin E/S propia): pregunta por la clave del servidor, pide la contraseña, abre una shell con terminal (`xterm`, 80×24) y lleva los bytes. También la huella (`fingerprint`) y el escape `~.` (`escape`). Se prueba en el host contra un servidor de sunset en memoria. |
| cell `ssh` | Corre la sesión con tres capacidades nada más: la terminal (cuya otra punta es la consola), la conexión TCP ya abierta y la configuración (`usuario\nhost`, de solo lectura). |
| `consola` | Pide la conexión a `red`, arranca la cell `ssh` con la imagen que le dio el kernel y hace de kernel para ella: le pasa el teclado sin esperar y escribe lo que ella escribe, hasta que termina. |

Lo que manda el servidor lo parsea la cell `ssh`. Si un servidor hostil la
rompe, lo que alcanza es su conexión y su terminal: no tiene el canal de
pedidos de `red` ni la terminal de verdad, y las capacidades no se fabrican
(`System.no_forging`). La consola sigue viva y vuelve al prompt.

No hay contratos nuevos: la cell `ssh` habla `terminal` con la consola y
`tcp_data` con `red`, dos flujos ya modelados ([contratos.md](contratos.md)).

## La clave del servidor

No hay `known_hosts` todavía (no hay dónde guardarlos entre arranques): la
consola muestra la huella SHA-256 de la clave del servidor, en el mismo
formato que `ssh-keygen -lf`, y pregunta **cada vez**. Para saber cuál es la
buena, en el servidor:

```bash
ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub
```

Si no se acepta, se corta antes de mandar nada: el servidor no ve ningún
intento de entrar.

## La contraseña

Solo contraseña, tres intentos. No se muestra mientras se escribe, y el
búfer donde se escribió se pone en cero apenas se manda. Claves públicas y
agente, todavía no.

## El escape

Como en OpenSSH: al principio de una línea, `~.` corta la conexión aunque el
servidor no conteste, y `~~` manda un `~`. Lo demás pasa tal cual.

## Números al azar y criptografía

Las claves efímeras salen de la syscall `random` ([historial](historial.md)):
`nsos-rt` implementa el backend `custom` de `getrandom` con ella. La
criptografía (curve25519, ChaCha20-Poly1305, AES, SHA-2) se compila **sin
SIMD**: las cells son *soft-float* y el kernel no guarda los registros
SSE/NEON entre cells. Lo fuerzan las opciones de `tools/cell-rustflags`, que
usan `build-image.sh` y `make lint`.

## Límites

* Sin `known_hosts`: hay que comparar la huella a mano cada vez. Con DNS
  importa más: el DNS no está autenticado, así que un nombre puede llevar a
  otra máquina, y la huella es lo que lo descubre.
* Solo contraseña; la terminal es de 80×24 y no se entera si cambia.
* Las teclas que la cell no llega a tomar se pierden (la consola no espera,
  como el kernel con ella).
* El servidor no puede cortar la sesión desde sunset; cuando cierra la
  conexión TCP, la cell termina.

## Verificación

* Kani (`crates/ssh`): `base64_any` (la base64 de la huella es la de RFC
  4648 sin relleno, para entradas de hasta 3 bytes, ida y vuelta) y
  `escape_any` (con cualquier secuencia de 4 teclas, el escape hace lo mismo
  que la especificación escrita aparte). Ver
  [verification/kani.md](../verification/kani.md).
* Pruebas en el host (`cargo test -p nsos-ssh`): contra un servidor de
  sunset en memoria, contraseña buena y mala, clave rechazada, `~.`,
  terminal cerrada en medio de una pregunta, y que la contraseña no se vea.
* Fuzzing: `tools/fuzz.sh 60 ssh` le da bytes arbitrarios como si fueran
  del servidor.
* En QEMU: `tools/ssh-test.py` (lo corren `make smoke` y `make smoke-arm`)
  levanta un servidor [paramiko](https://www.paramiko.org/) en el host y
  prueba desde la consola: clave rechazada (el servidor no ve intentos),
  tres contraseñas malas, la buena con la shell y `~.`, y el servidor que
  cierra. Comprueba que la huella mostrada sea la de la clave del servidor,
  que la contraseña no aparezca en la pantalla, que se pida una terminal y
  que la consola siga viva. Hace falta `pip install paramiko`.

Mutaciones que estas pruebas detectan: aceptar la clave sin preguntar,
ignorar `~.`, mostrar la contraseña.
