#!/usr/bin/env bash
# Tests en QEMU:
#   1. arranque + tests internos del kernel (ktest), debe salir con éxito;
#   2. test negativo: una escritura en .rodata debe terminar en #PF y pánico
#      controlado (comprueba W^X y la ruta de excepciones);
#   2b. test negativo de SMAP: que el kernel lea una página de usuario
#      directamente debe terminar en #PF (la CPU hace cumplir que solo se
#      copie por `usercopy`);
#   3. migración entre dos QEMU por un enlace autenticado sobre virtio-net
#      (tools/migrate-test.sh), y la prueba negativa con otra clave;
#   3b. almacenamiento propio: escribir, caída simulada, kill -9 a QEMU y un
#      disco ajeno que no se toca (tools/store-test.sh; solo con BIOS);
#   4. benchmarks (bandera `bench`, kernel en release): solo la cell `bench`
#      corriendo; ver tools/bench-summary.sh.
# En el caso 1 además se exige que el texto de la cell `hola` haya salido
# por la consola virtio (driver `virtcon` en user-space), y que arranquen
# los dos núcleos (`-smp 2`).
#
# Con ARCH=aarch64 (QEMU `virt`, UEFI, device tree y PCI por ECAM) corren
# los mismos casos, con PAN en vez de SMAP; la salida de QEMU es por
# semihosting.
#
# Uso: tools/smoke-test.sh [--uefi]
#      ARCH=aarch64 tools/smoke-test.sh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TIMEOUT="${TIMEOUT:-60}"
ARCH="${ARCH:-x86_64}"
export ARCH
EXTRA=""
[[ "$ARCH" == "aarch64" ]] && EXTRA=" semihosting"

# run_case NOMBRE CMDLINE ESTADO_ESPERADO PATRÓN [args de run-qemu...]
run_case() {
    local name="$1" cmdline="$2" want="$3" pattern="$4"
    shift 4
    local iso="$ROOT/build/nsos-$ARCH-$name.img" log="$ROOT/build/$name.log"
    local vlog="$ROOT/build/$name-virtcon.log"
    [[ "$ARCH" == "x86_64" ]] && iso="$ROOT/build/nsos-$name.iso"
    [[ "$ARCH" == "aarch64" ]] && log="$ROOT/build/$ARCH-$name.log"
    rm -f "$vlog"
    CMDLINE="$cmdline$EXTRA" ISO="$iso" "$ROOT/tools/build-image.sh" "${PROFILE:-debug}" >/dev/null
    set +e
    local start end status
    start=$(date +%s%N)
    ISO="$iso" VIRTCON_LOG="$vlog" timeout "$TIMEOUT" "$ROOT/tools/run-qemu.sh" "$@" >"$log" 2>&1 </dev/null
    status=$?
    end=$(date +%s%N)
    set -e
    echo "=== $name (QEMU ${status}, $(( (end - start) / 1000000 )) ms incluyendo firmware) ==="
    cat "$log"
    if [[ $status -ne $want ]]; then
        echo "FALLO [$name]: QEMU salió con estado $status (se esperaba $want)" >&2
        return 1
    fi
    if ! grep -q "$pattern" "$log"; then
        echo "FALLO [$name]: no apareció \"$pattern\"" >&2
        return 1
    fi
    if [[ -n "${VIRTCON_PATTERN:-}" ]] && ! grep -q "$VIRTCON_PATTERN" "$vlog" 2>/dev/null; then
        echo "FALLO [$name]: la consola virtio no contiene \"$VIRTCON_PATTERN\"" >&2
        return 1
    fi
    echo "OK [$name]"
}

# isa-debug-exit (x86_64) o semihosting (aarch64): éxito 33, fallo 35
SMAP=smap-fault
if [[ "$ARCH" == "aarch64" ]]; then
    TIMEOUT="${TIMEOUT_ARM:-180}"
    SMAP=pan-fault
fi

VIRTCON_PATTERN="hola desde una cell" run_case boot "test-exit" 33 "ktest: .* 0 fallos" "$@"
# Los dos núcleos de QEMU (`-smp 2`) arrancaron (ktest exige además que las
# cells hayan corrido en los dos).
boot_log="$ROOT/build/boot.log"
[[ "$ARCH" == "aarch64" ]] && boot_log="$ROOT/build/$ARCH-boot.log"
grep -q "smp: 2 de 2 núcleos en marcha" "$boot_log" || {
    echo "FALLO [boot]: no arrancaron los dos núcleos" >&2
    exit 1
}
# Sin fuentes de entropía: el generador no da nada (ni a las cells). Y con
# un solo núcleo (`nosmp`), el camino sin SMP.
run_case sin-azar "test-exit sin-azar nosmp" 33 "ktest: .* 0 fallos" "$@"
run_case wx-fault "test-wx-fault" 35 "escritura sin permiso" "$@"
run_case "$SMAP" "test-smap-fault" 35 "lectura sin permiso" "$@"
# IOMMU, con remapeo de interrupciones en x86_64: `edu` no alcanza por DMA
# la memoria del kernel ni dispara interrupciones (`dma_mask` para que pueda
# escribir en 0xFEE00000). Y el arranque completo con el IOMMU: las líneas
# del IOAPIC llegan a los drivers por la tabla de remapeo. Con KVM, el
# remapeo pide kernel-irqchip=split.
# En ARM64, el SMMUv3 de QEMU `virt` (las MSI pasan por sus tablas).
if [[ "$ARCH" == "x86_64" ]]; then
    IOMMU_ARGS=(-device intel-iommu,intremap=on)
    [[ -w /dev/kvm ]] && IOMMU_ARGS=(-machine kernel-irqchip=split "${IOMMU_ARGS[@]}")
else
    IOMMU_ARGS=(-machine iommu=smmuv3)
fi
run_case iommu "test-iommu" 33 "ktest: IOMMU ok" "$@" \
    "${IOMMU_ARGS[@]}" -device edu,dma_mask=0xffffffff
VIRTCON_PATTERN="hola desde una cell" run_case boot-iommu "test-exit" 33 \
    "ktest: .* 0 fallos" "$@" "${IOMMU_ARGS[@]}"
for variant in "" --clave-distinta; do
    log="$ROOT/build/migra${variant}.log"
    # shellcheck disable=SC2086
    "$ROOT/tools/migrate-test.sh" $variant "$@" >"$log" 2>&1 || {
        cat "$log"
        exit 1
    }
    tail -n 1 "$log"
done
# Consola interactiva (una vez por arquitectura): se teclean comandos por el
# puerto serie. Ver tools/terminal-test.py.
if [[ $# -eq 0 ]]; then
    log="$ROOT/build/$ARCH-consola.log"
    "$ROOT/tools/terminal-test.py" >"$log" 2>&1 || {
        cat "$log"
        exit 1
    }
    tail -n 1 "$log"
fi
# DHCP, ip= y dns= (una vez por arquitectura): ver tools/dns-test.py; escucha
# en el puerto 53 del host.
if [[ $# -eq 0 ]]; then
    log="$ROOT/build/$ARCH-dns.log"
    "$ROOT/tools/dns-test.py" >"$log" 2>&1 || {
        cat "$log"
        exit 1
    }
    tail -n 1 "$log"
fi
# Cliente SSH contra un servidor paramiko en el host (una vez por
# arquitectura). Ver tools/ssh-test.py; hace falta `pip install paramiko`.
if [[ $# -eq 0 ]]; then
    log="$ROOT/build/$ARCH-ssh.log"
    "$ROOT/tools/ssh-test.py" >"$log" 2>&1 || {
        cat "$log"
        exit 1
    }
    tail -n 1 "$log"
fi
# Almacenamiento propio (una vez, con BIOS en x86_64): ver tools/store-test.sh.
if [[ $# -eq 0 ]]; then
    log="$ROOT/build/almacen.log"
    "$ROOT/tools/store-test.sh" >"$log" 2>&1 || {
        cat "$log"
        exit 1
    }
    grep "^almacen:\|^OK" "$log"
fi
PROFILE=release run_case bench "bench" 33 "bench: ipc_ida_y_vuelta_ns" "$@"
echo "OK: todos los tests en QEMU ($ARCH) pasaron"
