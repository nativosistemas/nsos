# Paquetes de las cells: cada carpeta de `cells/` (menos el runtime `rt`).
# Flags de las cells (ver tools/cell-rustflags).
CELL_RUSTFLAGS := $(shell cat tools/cell-rustflags)
CELL_PKGS := -p nsos-rt $(patsubst cells/%/,-p cell-%,$(filter-out cells/rt/,$(sort $(wildcard cells/*/))))

.PHONY: all iso run run-uefi run-arm run-almacen test smoke smoke-uefi smoke-arm smoke-almacen demo-almacen lint verify kani fuzz rpi4 clean

all: iso

iso:
	tools/build-image.sh debug

run: iso
	tools/run-qemu.sh

run-uefi: iso
	tools/run-qemu.sh --uefi

# ARM64: QEMU virt con UEFI (ver docs/arm64.md)
run-arm:
	ARCH=aarch64 tools/build-image.sh debug
	ARCH=aarch64 tools/run-qemu.sh

# Tarjeta SD para la Raspberry Pi 4 (docs/raspberry-pi.md)
rpi4:
	tools/build-rpi4.sh release

# Almacenamiento propio (docs/almacenamiento.md), con un disco que sobrevive
# entre arranques. MODO: sin-fin (escribe hasta Ctrl-A X), verificar,
# escribir:N, caer:N, ajeno.
MODO ?= sin-fin
ALMACEN_DISCO ?= build/almacen.img
run-almacen:
	CMDLINE="almacen=$(MODO)" ISO=build/nsos-almacen.iso tools/build-image.sh debug
	@test -f $(ALMACEN_DISCO) || truncate -s 4M $(ALMACEN_DISCO)
	ISO=build/nsos-almacen.iso tools/run-qemu.sh \
		-drive if=none,id=alm,format=raw,file=$(ALMACEN_DISCO) -device virtio-blk-pci,drive=alm

# Tests unitarios en el host (ABI y lógica portable)
test:
	cargo test

# Arranque real en QEMU
smoke:
	tools/smoke-test.sh

# Almacenamiento: escribir, caída simulada, kill -9 a QEMU y disco ajeno
smoke-almacen:
	tools/store-test.sh

demo-almacen:
	tools/store-test.sh 10

# Fuzzing en el host (nightly + cargo-fuzz): FUZZ_SECONDS por objetivo.
FUZZ_SECONDS ?= 60
fuzz:
	tools/fuzz.sh $(FUZZ_SECONDS)

smoke-uefi:
	tools/smoke-test.sh --uefi

smoke-arm:
	ARCH=aarch64 tools/smoke-test.sh

lint:
	cargo fmt --check
	cargo fmt --check --manifest-path fuzz/Cargo.toml
	cargo clippy -p nsos-abi -p nsos-kcore -p nsos-link -p nsos-store -p nsos-contract -p nsos-tcpip -p nsos-ssh --all-targets -- -D warnings
	cargo clippy -p nsos-kernel --target x86_64-unknown-none -- -D warnings
	cargo clippy -p nsos-kernel --target aarch64-unknown-none-softfloat -- -D warnings
	RUSTFLAGS='$(CELL_RUSTFLAGS)' cargo clippy --target x86_64-unknown-none \
		--target-dir target/cells $(CELL_PKGS) -- -D warnings
	RUSTFLAGS='$(CELL_RUSTFLAGS)' cargo clippy --target aarch64-unknown-none-softfloat \
		--target-dir target/cells $(CELL_PKGS) -- -D warnings
	tools/audit-unsafe.sh

# Demostraciones en Lean y regeneración de las trazas del modelo
verify:
	cd verification/lean && lake build && \
		lake exe tracegen ../../crates/kcore/tests/data/cspace_model.trace \
			../../crates/contract/tests/data/contract_model.trace
	cargo test -p nsos-kcore --test model_traces
	cargo test -p nsos-contract --test contract_model

# Pruebas de Kani sobre el código Rust (ver verification/kani.md)
kani:
	# TEMPORAL (PR del SMP): el contraejemplo concreto de smp_switch_is_safe.
	-cargo kani -p nsos-kcore --harness asid::proofs::smp_switch_is_safe --solver cadical
	-cargo kani -p nsos-kcore --harness asid::proofs::smp_tmp_b
	-cargo kani -p nsos-kcore --harness asid::proofs::smp_tmp_c
	@echo "TEMPORAL: sin el resto de las pruebas de Kani en este commit"; false
	cargo kani -p nsos-abi
	cargo kani -p nsos-kcore
	cargo kani -p nsos-link
	cargo kani -p nsos-store
	cargo kani -p nsos-contract
	cargo kani -p nsos-ssh

clean:
	cargo clean
	rm -rf build
