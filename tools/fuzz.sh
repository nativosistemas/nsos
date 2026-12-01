#!/usr/bin/env bash
# Fuzzing en el host con cargo-fuzz (libFuzzer + AddressSanitizer).
#
#   tools/fuzz.sh [segundos por objetivo] [objetivo...]
#
# Sin objetivos corre todos los de fuzz/fuzz_targets/. El corpus que va
# encontrando queda en fuzz/corpus/<objetivo> (no se sube al repo); las
# semillas iniciales están en fuzz/seeds/<objetivo>. Si un objetivo falla,
# la entrada queda en fuzz/artifacts/<objetivo>/ y se repite con
#   cd fuzz && cargo +$FUZZ_TOOLCHAIN fuzz run <objetivo> <archivo>
set -euo pipefail
cd "$(dirname "$0")/../fuzz"

# El mismo nightly que Kani (ver .github/workflows/ci.yml).
FUZZ_TOOLCHAIN=${FUZZ_TOOLCHAIN:-nightly-2026-08-21}
SECS=${1:-60}
shift || true
targets=("$@")
if [ ${#targets[@]} -eq 0 ]; then
    for f in fuzz_targets/*.rs; do targets+=("$(basename "$f" .rs)"); done
fi

cargo "+$FUZZ_TOOLCHAIN" fuzz build
for t in "${targets[@]}"; do
    mkdir -p "corpus/$t"
    dirs=("corpus/$t")
    [ -d "seeds/$t" ] && dirs+=("seeds/$t")
    echo "=== fuzz $t (${SECS} s) ==="
    set +e
    cargo "+$FUZZ_TOOLCHAIN" fuzz run "$t" "${dirs[@]}" -- \
        -max_total_time="$SECS" -print_final_stats=1 2>&1 |
        grep -E '^(#[0-9]+ +DONE|stat::number_of_executed_units|stat::new_units_added|==|thread|SUMMARY|Test unit|assertion|  left|  right)'
    rc=${PIPESTATUS[0]} # el de cargo, no el de grep
    set -e
    [ "$rc" -eq 0 ] || { echo "FALLO: fuzz $t (la entrada quedó en fuzz/artifacts/$t/)"; exit 1; }
done
echo "OK: fuzzing sin fallos (${targets[*]})"
