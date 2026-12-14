# SSH desde la consola

La consola de nsos ([consola.md](consola.md)) se conecta por SSH a otra
máquina con el comando `ssh`:

```
nsos> ssh pablo@10.0.2.2
10.0.2.2 (puerto 22) no está en las claves conocidas.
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
| `crates/ssh` | La sesión del cliente sobre [sunset](https://github.com/mkj/sunset) 0.6 (sin heap, sin E/S propia): pasa la clave del servidor a quien decide (`Term::hostkey`), pide la contraseña, abre una shell con terminal (`xterm`, 80×24) y lleva los bytes. También la huella (`fingerprint`), la tabla de claves conocidas (`known_hosts`) y el escape `~.` (`escape`). Se prueba en el host contra un servidor de sunset en memoria. Sin la característica `session` (sin sunset) quedan la huella, la tabla y el escape: lo que usa la consola. |
| cell `ssh` | Corre la sesión con cuatro capacidades nada más: la terminal (cuya otra punta es la consola), la conexión TCP ya abierta, la configuración (`usuario\nhost`, de solo lectura) y el canal `hostkey` para preguntarle a la consola por la clave del servidor. |
| `consola` | Pide la conexión a `red`, arranca la cell `ssh` con la imagen que le dio el kernel y hace de kernel para ella: le pasa el teclado sin esperar y escribe lo que ella escribe, hasta que termina. Contesta por la clave del servidor con su tabla de claves conocidas, que guarda en el almacén. |

Lo que manda el servidor lo parsea la cell `ssh`. Si un servidor hostil la
rompe, lo que alcanza es su conexión, su terminal y el canal para preguntar
por la clave: no tiene el canal de pedidos de `red`, ni la terminal de
verdad, ni el almacén, y las capacidades no se fabrican
(`System.no_forging`). La consola sigue viva y vuelve al prompt.

La cell `ssh` habla `terminal` con la consola y `tcp_data` con `red`, dos
flujos ya modelados, y `hostkey` con la consola: un pedido por vez, con la
cota que da `Contract.hostkey_check` ([contratos.md](contratos.md)).

## La clave del servidor (`known_hosts`)

La consola recuerda la clave de cada servidor que la persona aceptó: el
SHA-256 de la clave, por máquina (como se escribió, sin distinguir
mayúsculas) y puerto. Cuando la cell `ssh` recibe la clave, manda su
SHA-256 a la consola por `hostkey` y espera; la consola decide
(`KnownHosts.check` en Lean, `Table::classify` en Rust):

* **Conocida** (misma máquina, mismo puerto, misma clave): sigue sin
  preguntar.
* **Nueva** (la máquina no está): la consola muestra la huella, en el mismo
  formato que `ssh-keygen -lf`, y pregunta en su propia terminal. Solo si
  la persona contesta `s` la guarda y sigue. Para saber cuál es la buena,
  en el servidor:

  ```bash
  ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub
  ```

* **Cambiada** (la máquina está, con otra clave): avisa, muestra las dos
  huellas y corta **sin preguntar**. Si el cambio es legítimo (se
  reinstaló el servidor), hay que olvidar la vieja a propósito y volver a
  conectarse:

  ```
  nsos> ssh pablo@10.0.2.2
  ¡CUIDADO! cambió la clave de 10.0.2.2 (puerto 22).
    guardada: SHA256:zCxpsXvd4P0WpbXtIZNlrmLcAX72iMBRpGxVBHUNvvk
    ahora:    SHA256:1Fh0yH3bU2l9I1y6aRZ5o2w8ZPwq8Hc7mH9sV3c2QeQ
  Puede haber alguien en el medio: no me conecto.
  ...
  nsos> olvidar 10.0.2.2
  olvidé la clave de 10.0.2.2 (puerto 22)
  ```

Si no se acepta (o cambió), se corta antes de mandar nada: el servidor no
ve ningún intento de entrar. La pregunta la hace la consola, no la cell:
la cell no puede contestarse sola, y no tiene cómo agregar una clave sin
que la persona vea la huella. `claves` lista las claves conocidas.

### Dónde se guardan

En el almacén ([almacenamiento.md](almacenamiento.md)), en el objeto
`known_hosts` del dueño 1: si hay un disco virtio-blk, el kernel arranca
`virtblk` y `almacen` junto con la consola y le da a ella la raíz de ese
dueño (capacidad de arranque 4). La tabla se lee la primera vez que hace
falta y cada cambio se escribe con la versión leída (si cambió entre medio,
se relee y se aplica otra vez). Sin disco, las claves valen hasta que se
apague; si el almacén falla o el objeto está dañado, la consola lo avisa,
sigue con la tabla en memoria y no escribe encima.

El formato (`nsos_ssh::known_hosts`): `NSOSKH01`, la cantidad de entradas
(hasta 64) y, por entrada, el largo del nombre, el nombre (64 bytes, en
minúscula, ceros al final), el puerto (16 bits) y el SHA-256 de la clave.
Al leerlo se rechaza todo lo que no sea exactamente una tabla válida
(nombres con mayúsculas o caracteres que no van, bytes de más, entradas
repetidas).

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

* La primera vez que se conecta a una máquina hay que comparar la huella a
  mano. Con DNS importa más: el DNS no está autenticado, así que un nombre
  puede llevar a otra máquina, y la clave conocida es lo que lo descubre.
* La clave la calcula la cell `ssh`: si un servidor hostil la rompiera
  antes del intercambio de claves, podría mandar el SHA-256 de una clave
  conocida. No puede agregar una sin que la persona lo acepte.
* Hasta 64 servidores; se identifican por el nombre escrito, no por la
  dirección (`10.0.2.2` y un nombre que resuelve a ella son dos entradas).
* Solo contraseña; la terminal es de 80×24 y no se entera si cambia.
* Las teclas que la cell no llega a tomar se pierden (la consola no espera,
  como el kernel con ella).
* El servidor no puede cortar la sesión desde sunset; cuando cierra la
  conexión TCP, la cell termina.

## Verificación

* Lean (`KnownHosts.lean`): una clave se acepta solo si es la guardada o
  si la máquina no estaba y la persona dijo que sí (`accept_sound`); una
  clave cambiada nunca se acepta ni reemplaza a la guardada
  (`known_only_same_key`, `check_snd`); después de aceptar, esa clave es
  conocida (`accept_then_known`); y en cualquier secuencia de conexiones y
  `olvidar`, cada entrada de la tabla viene de un sí de la persona para
  esa máquina y clave, y una entrada solo cambia pasando por `olvidar`
  (`entry_origin`, `no_silent_change`). Dos mutaciones las rompen:
  preguntar también con una clave cambiada (`askOnChange_breaks`) y
  guardar la clave aunque se rechace (`storeOnReject_breaks`). El contrato
  `hostkey` (`hostkey_check`; sin esperar la respuesta, la mutación
  `hostkeyNoWait`, el control falla).
* Kani (`crates/ssh`): `base64_any` (la base64 de la huella es la de RFC
  4648 sin relleno, para entradas de hasta 3 bytes, ida y vuelta),
  `escape_any` (con cualquier secuencia de 4 teclas, el escape hace lo mismo
  que la especificación escrita aparte), y las de la tabla:
  `lookup_insert`, `lookup_insert_other`, `lookup_remove`,
  `lookup_remove_other`, `classify_matches` (lo mismo que el modelo, sobre
  la tabla de verdad), `decode_short` y `decode_one` (leer bytes
  cualesquiera no entra en pánico y lo que se acepta se vuelve a escribir
  igual). Ver
  [verification/kani.md](../verification/kani.md).
* Pruebas en el host (`cargo test -p nsos-ssh`): contra un servidor de
  sunset en memoria, contraseña buena y mala, clave rechazada, `~.`,
  terminal cerrada en medio de una pregunta, que la contraseña no se vea y
  que `Term::hostkey` reciba el SHA-256 de la clave del servidor; la tabla
  (clasificar, reemplazar, olvidar, llena, ida y vuelta, y lo que `decode`
  rechaza).
* Fuzzing: `tools/fuzz.sh 60 ssh` le da bytes arbitrarios como si fueran
  del servidor.
* En QEMU: `tools/ssh-test.py` (lo corren `make smoke` y `make smoke-arm`)
  levanta un servidor [paramiko](https://www.paramiko.org/) en el host y
  prueba desde la consola, con un disco nuevo para el almacén: clave
  rechazada (el servidor no ve intentos), que pregunte otra vez, tres
  contraseñas malas, que después ya no pregunte, la buena con la shell y
  `~.`, y el servidor que cierra. Después rearranca con el mismo disco: la
  clave sigue (`claves` y sin pregunta); el servidor cambia de clave y la
  consola avisa con las dos huellas, no pregunta y no se conecta (el
  servidor no ve intentos); `olvidar` y vuelve a preguntar, con la huella
  nueva. Comprueba que la huella mostrada sea la de la clave del servidor,
  que la contraseña no aparezca en la pantalla, que se pida una terminal y
  que la consola siga viva. Hace falta `pip install paramiko`.

Mutaciones que estas pruebas detectan: aceptar la clave sin preguntar,
ignorar `~.`, mostrar la contraseña, aceptar (o preguntar por) una clave
cambiada, guardar una clave rechazada, no guardar en el almacén.
