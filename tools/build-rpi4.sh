#!/usr/bin/env bash
# Tarjeta SD para la Raspberry Pi 4: firmware UEFI de pftf/RPi4 + Limine +
# nsos. Ver docs/raspberry-pi.md.
#
#   tools/build-rpi4.sh [debug|release]
#
# Deja dos cosas:
#   build/rpi4-sd/      los archivos, para copiar a una SD formateada en FAT32
#   build/nsos-rpi4.img una imagen con tabla MBR y una partición FAT32, para
#                       grabar entera (Raspberry Pi Imager, balenaEtcher o dd)
#
# Variables:
#   RPI4_UEFI_VERSION  versión del firmware de pftf (por defecto v1.38)
#   RPI4_UEFI_ZIP      zip ya descargado (si no, se descarga de GitHub)
#   RPI4_UEFI_SHA256   SHA-256 esperado del zip (recomendado: si no se da,
#                      se imprime el que tiene para anotarlo)
#   CMDLINE            línea de comandos del kernel (por defecto vacía: la
#                      demo). Nunca `semihosting` en la placa: sin un
#                      depurador conectado, el kernel se cuelga.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PROFILE="${1:-release}"
VER="${RPI4_UEFI_VERSION:-v1.38}"
ZIP="${RPI4_UEFI_ZIP:-$ROOT/build/RPi4_UEFI_Firmware_$VER.zip}"
URL="https://github.com/pftf/RPi4/releases/download/$VER/RPi4_UEFI_Firmware_$VER.zip"
SD="$ROOT/build/rpi4-sd"
IMG="$ROOT/build/nsos-rpi4.img"

if [[ " ${CMDLINE:-} " == *" semihosting "* ]]; then
    echo "FALLO: \`semihosting\` cuelga el kernel en la placa (no hay depurador)" >&2
    exit 1
fi

# 1. nsos para aarch64 (kernel, cells, Limine y limine.conf).
ARCH=aarch64 CMDLINE="${CMDLINE:-}" ISO="$ROOT/build/nsos-aarch64-rpi4.img" \
    "$ROOT/tools/build-image.sh" "$PROFILE" >/dev/null
TREE="$ROOT/build/iso_root-aarch64"

# 2. El firmware UEFI de pftf (de confianza, como Limine: docs/amenazas.md).
if [[ ! -f "$ZIP" ]]; then
    echo "descargando $URL"
    mkdir -p "$(dirname "$ZIP")"
    curl -fL --retry 3 -o "$ZIP.part" "$URL"
    mv "$ZIP.part" "$ZIP"
fi
SUM=$(sha256sum "$ZIP" | cut -d' ' -f1)
if [[ -n "${RPI4_UEFI_SHA256:-}" ]]; then
    if [[ "$SUM" != "$RPI4_UEFI_SHA256" ]]; then
        echo "FALLO: el SHA-256 de $ZIP es $SUM, no $RPI4_UEFI_SHA256" >&2
        exit 1
    fi
else
    echo "aviso: SHA-256 del firmware sin comprobar: $SUM" >&2
    echo "       (compararlo con la página del release y pasarlo en RPI4_UEFI_SHA256)" >&2
fi

# 3. Los archivos de la SD: el firmware en la raíz (lo lee el cargador de la
#    Pi) y nsos (EFI/BOOT/BOOTAA64.EFI es Limine; boot/ el kernel y las cells).
rm -rf "$SD"
mkdir -p "$SD"
unzip -q "$ZIP" -d "$SD"
for f in RPI_EFI.fd start4.elf fixup4.dat config.txt bcm2711-rpi-4-b.dtb; do
    [[ -f "$SD/$f" ]] || { echo "FALLO: el zip del firmware no tiene $f" >&2; exit 1; }
done
# La consola de nsos es el PL011: en los pines GPIO 14/15 solo con el
# overlay `miniuart-bt` (el mini-UART pasa al Bluetooth) y con el UART
# prendido. El config.txt de pftf ya los trae; si faltan, se agregan.
[[ -z "$(tail -c1 "$SD/config.txt")" ]] || echo >>"$SD/config.txt"
for line in enable_uart=1 dtoverlay=miniuart-bt; do
    grep -qx "$line" "$SD/config.txt" || printf '%s\n' "$line" >>"$SD/config.txt"
done
cp -r "$TREE"/* "$SD"/
echo "archivos de la SD: $SD"

# 4. Imagen con MBR y una partición FAT32 desde 1 MiB (la que busca el
#    cargador de la Pi). Solo si están las herramientas.
if command -v python3 >/dev/null && command -v mkfs.fat >/dev/null && command -v mcopy >/dev/null; then
    rm -f "$IMG"
    truncate -s 256M "$IMG"
    # Tabla MBR: una partición FAT32 (LBA, tipo 0x0c) desde el sector 2048
    # hasta el final.
    python3 - "$IMG" <<'PY'
import struct, sys
path = sys.argv[1]
sectors = 256 * 1024 * 1024 // 512
entry = struct.pack("<B3sB3sII", 0x80, b"\xfe\xff\xff", 0x0C, b"\xfe\xff\xff", 2048, sectors - 2048)
with open(path, "r+b") as f:
    f.seek(0x1BE)
    f.write(entry + bytes(48) + b"\x55\xaa")
PY
    mkfs.fat -F 32 -n NSOS --offset 2048 "$IMG" $(( (256 * 1024 * 1024 - 2048 * 512) / 1024 )) >/dev/null
    mcopy -s -i "$IMG@@1M" "$SD"/* ::/
    echo "imagen: $IMG"
else
    echo "aviso: sin python3, mkfs.fat o mtools no se arma la imagen; copiar $SD a una SD en FAT32" >&2
fi
