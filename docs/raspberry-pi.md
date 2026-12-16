# nsos en una Raspberry Pi 4

Cómo arrancar nsos en una Raspberry Pi 4 con el firmware UEFI de
[pftf/RPi4](https://github.com/pftf/RPi4) y ver su consola por el puerto
serie. Lo que el kernel hace distinto en ARM64 está en [arm64.md](arm64.md).

> **Estado**: preparado y probado en QEMU `virt` y con el device tree real
> de la Pi 4, pero **todavía no en la placa**. La primera prueba es la tuya:
> si algo falla, el log del puerto serie dice dónde.

## Qué hace falta

* Una Raspberry Pi 4 y su fuente.
* Una tarjeta microSD (alcanza con 256 MB; se borra entera).
* Un adaptador USB-serie de **3,3 V** (FTDI, CP2102, CH340...). Uno de 5 V
  puede dañar la Pi.
* Tres cables hembra-hembra.
* En la máquina donde se arma la imagen: el entorno de nsos (`make smoke-arm`
  tiene que andar), `curl`, `unzip`, `python3`, `mkfs.fat` y `mtools`.

## 1. Armar la tarjeta

```sh
make rpi4
```

Baja el firmware UEFI de pftf (`build/RPi4_UEFI_Firmware_v1.38.zip`), compila
nsos para aarch64 y deja:

* `build/nsos-rpi4.img`: la imagen entera, para grabar con Raspberry Pi
  Imager (*Use custom*), balenaEtcher o `dd`.
* `build/rpi4-sd/`: los mismos archivos, para copiar a mano a una SD
  formateada en FAT32 (con tabla MBR).

El script imprime el SHA-256 del firmware. Compararlo con el de la página
del release y, para las próximas veces, pasarlo en `RPI4_UEFI_SHA256`:

```sh
RPI4_UEFI_SHA256=<el de la página> make rpi4
```

Otra versión del firmware: `RPI4_UEFI_VERSION=v1.39 make rpi4`. Un zip ya
descargado: `RPI4_UEFI_ZIP=/ruta/al.zip make rpi4`.

## 2. Conectar el adaptador

Con la Pi **apagada**, en el conector de 40 pines (el pin 1 es el del borde
cerca de la ranura de la SD, marcado con un cuadrado):

| Adaptador | Pi 4 |
|---|---|
| GND | pin 6 (GND) |
| RX | pin 8 (GPIO 14, TXD) |
| TX | pin 10 (GPIO 15, RXD) |

El cable de 3,3 V o 5 V del adaptador **no** se conecta: la Pi se alimenta
con su fuente.

En la computadora, una terminal serie a **115200 baudios, 8N1**:

```sh
screen /dev/ttyUSB0 115200        # Linux
screen /dev/tty.usbserial-* 115200  # macOS
```

En Windows, PuTTY con el puerto COM del adaptador.

## 3. Primer arranque: prender el device tree

nsos lee el hardware del **device tree**. El firmware UEFI de pftf, por
defecto, solo publica tablas ACPI, así que la primera vez hay que cambiarlo
(queda guardado en la SD):

1. Poner la SD, abrir la terminal serie y prender la Pi.
2. Cuando aparezca el logo de la frambuesa (en el serie, mensajes del
   firmware), apretar **Esc** para entrar al menú.
3. *Device Manager* → *Raspberry Pi Configuration* → *Advanced
   Configuration* → *System Table Selection* → **ACPI+Devicetree**.
4. **F10** para guardar, **Esc** hasta salir, y *Reset*.

Sin este paso, Limine arranca el kernel pero el kernel no encuentra el device
tree, no sabe dónde está el UART y no se ve nada después de Limine.

## 4. Lo que tendrías que ver

Después de los mensajes del firmware y de Limine:

```
nsos 0.1.0 (ABI v1)
bootloader: Limine 10.8.5
cpu: vectores de excepción instalados (EL1)
dt: PL011 en 0xfe201000, GICv2 en 0xff841000/0xff842000, PCI ECAM no, ...
iommu: no hay SMMU en el device tree; el DMA de los dispositivos no está restringido
...
mm: PXN sí, PAN no
timer: generic timer a 100 Hz, contador de 54 MHz
azar: 512 bits de entropía (RNG200)
nsos: arranque OK
cell 1 "pong": ...
```

y después las cells de la demo (`ping`, `pong`, `intruso`, el supervisor
`init` reiniciando a `fragil`, ...) y la consola interactiva: un prompt
`nsos> ` donde se puede teclear (`ayuda` lista los comandos). Los mensajes de
las otras cells pueden mezclarse con lo que se teclea; Enter muestra el
prompt de nuevo. `PAN no` es lo esperado: el Cortex-A72
de la Pi 4 no lo tiene (ver [amenazas.md](amenazas.md), punto 10).

## 5. Probar la red (Ethernet)

nsos tiene un driver para la Ethernet de la Pi 4 (la GENET, con su PHY
BCM54213PE): la cell `genet`, que le pasa tramas a la pila TCP/IP de `red`
igual que `virtnet` en QEMU (ver [red.md](red.md)). QEMU no emula esta
placa, así que el driver se probó contra un modelo de sus registros
(`crates/genet/src/sim.rs`) y **solo la placa confirma que anda**.

1. Conectar la Pi con un cable de red a un router con DHCP (el de casa
   sirve) antes de prenderla.
2. Prenderla con la terminal serie abierta, como en el paso 4.
3. En el arranque tendrías que ver, en este orden (la MAC, el PHY y las
   direcciones van a ser otras):

```
dt: Ethernet GENET en 0xfd580000, IRQ Some(189), PHY 1, MAC del firmware sí
...
genet: GENET v5, PHY 0x600d84a2 en la dirección 1, MAC dc:a6:32:xx:xx:xx (del device tree), con interrupción
[red] red: pido la dirección por DHCP (MTU 1514 bytes)
genet: enlace arriba a 1000 Mbit/s, full duplex
[red] red: DHCP: 192.168.1.37/24, puerta de enlace 192.168.1.1, DNS 192.168.1.1
```

   El enlace tarda un par de segundos en subir (el PHY negocia la
   velocidad); DHCP, unos segundos más.

4. En la consola:

```
nsos> red
nsos> dns example.com
nsos> tcp <una máquina de tu red> <puerto> hola
nsos> ssh <usuario>@<una máquina de tu red>
```

   `red` muestra la dirección que dio el router. Para `tcp` hace falta algo
   escuchando del otro lado; por ejemplo, en otra máquina de la red,
   `nc -l 7777` (lo que escribas ahí aparece en la consola de nsos).

5. Desenchufar el cable unos segundos y volver a enchufarlo: tendría que
   aparecer `genet: enlace abajo` y después `genet: enlace arriba ...`.

### Qué mandarme si la red no anda

El log entero del puerto serie, y sobre todo:

* **No aparece la línea `dt: Ethernet GENET`**: el device tree del firmware
  no tiene la Ethernet, o la tiene con otro `compatible`. Revisar el paso 3
  (ACPI+Devicetree).
* **`genet: ... no es una GENET v5`** o **`inicialización falló`**: el
  mensaje dice en qué paso.
* **`PHY 0xffffffff`** o **`el PHY no responde`**: el MDIO no llega al PHY
  (otra dirección de PHY en el device tree, o el PHY apagado).
* **El enlace sube pero DHCP no contesta**: el problema está en las tramas
  (recepción, transmisión o el filtro de direcciones MAC). Probar con una
  dirección fija dice si sale algo: armar la tarjeta con
  `CMDLINE="ip=192.168.1.50/24,192.168.1.1" make rpi4` (con una dirección
  libre de tu red; ver [red.md](red.md)) y hacer `tcp` a otra máquina.
* **`sin interrupción`**: anda igual, consultando la placa cada
  milisegundo; mandame el log para ver por qué no tomó la interrupción.

Lo que el modelo de registros no puede confirmar y la placa sí: los retardos
del RGMII (el driver deja los del PHY como los deja el firmware, igual que
Linux), que el firmware no deje el DMA andando de una forma que el driver no
espera (el driver lo para antes de empezar), el formato exacto del filtro de
direcciones MAC (sacado de Linux y NetBSD) y los tiempos de espera del PHY y
del reinicio.

## Si algo falla

Mandá el log entero del puerto serie. Lo más útil:

* **Nada después de Limine**: casi siempre es el paso 3 (sin device tree).
* **Nada en el serie, ni del firmware**: revisar el cableado (RX con TX) y
  que `config.txt` tenga `enable_uart=1` y `dtoverlay=miniuart-bt` (el
  script los agrega si faltan).
* **`*** PANIC del kernel`**: el mensaje dice qué y dónde.

## Lo que todavía no anda en la Pi 4

* **PCIe**: el controlador de la Pi 4 (`brcm,bcm2711-pcie`) no es ECAM
  genérico, así que nsos no ve dispositivos PCI (ni el USB, que cuelga de
  ahí). Por eso no hay consola virtio. La red va por la Ethernet (paso 5).
* **Red**: el driver de la Ethernet (GENET) está, pero todavía no se probó
  en la placa (paso 5).
* **SMMU**: la Pi 4 no tiene; el DMA de los dispositivos queda sin
  restricciones (ver [amenazas.md](amenazas.md), punto 2). Para la Ethernet,
  el kernel revisa cada dirección de DMA que el driver le escribe a la placa
  (la guardia del DMA, ver [amenazas.md](amenazas.md)).
* **Números al azar**: el driver del generador RNG200 de la Pi 4 sigue al
  de Linux pero no se probó en la placa. Si en el arranque aparece `azar: 0
  bits de entropía`, la syscall `random` no da números (y la cell `enlace`
  no arranca); mandame ese log.
* **Cuatro núcleos**: nsos los arranca con Limine (PSCI), igual que en QEMU,
  pero en la placa no se probó.
