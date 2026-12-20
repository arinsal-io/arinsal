#!/usr/bin/env bash
# Differential random-program fuzzer runner for Arinsal tier-2 vs reference erl 29.1.1.
# Usage: tools/tier2_fuzz/run.sh <seeds> [extra tier2_fuzz run args...]
#   <seeds> examples: 1..200, 0:20000, 42, 1,2,3
# Environment overrides:
#   ARINSAL_BIN       path to arinsal binary (default: auto-detect or build)
#   FUZZ_OUT_DIR      directory for minimized failures (default: <repo>/tmp/fuzz)
set -euo pipefail

if [[ $# -lt 1 ]]; then
    echo "usage: $0 <seeds> [extra args...]" >&2
    exit 2
fi

SEEDS="$1"
shift

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
EBIN_DIR="$SCRIPT_DIR/ebin"
FUZZ_BIN="$SCRIPT_DIR/target/release/tier2_fuzz"
OUT_DIR="${FUZZ_OUT_DIR:-$REPO_ROOT/tmp/fuzz}"

# Build the Rust fuzzer tool (standalone, zero external deps).
cargo build --quiet --release --manifest-path "$SCRIPT_DIR/Cargo.toml"

# Compile the Erlang worker harness once (atomically so concurrent test runs never race).
mkdir -p "$EBIN_DIR"
if [[ ! -f "$EBIN_DIR/fuzz_worker.beam" || "$SCRIPT_DIR/fuzz_worker.erl" -nt "$EBIN_DIR/fuzz_worker.beam" ]]; then
    TMP_EBIN="$(mktemp -d "$EBIN_DIR/.tmp.XXXXXX")"
    erlc -W0 -o "$TMP_EBIN" "$SCRIPT_DIR/fuzz_worker.erl"
    mv -f "$TMP_EBIN/fuzz_worker.beam" "$EBIN_DIR/fuzz_worker.beam"
    rmdir "$TMP_EBIN"
fi

# Locate arinsal binary if not provided via ARINSAL_BIN or --arinsal.
HAS_ARINSAL_ARG=0
for arg in "$@"; do
    [[ "$arg" == "--arinsal" ]] && HAS_ARINSAL_ARG=1
done

EXTRA_ARGS=()
if [[ "$HAS_ARINSAL_ARG" -eq 0 ]]; then
    if [[ -n "${ARINSAL_BIN:-}" ]]; then
        BIN="$ARINSAL_BIN"
    elif [[ -x "$REPO_ROOT/target/fastrel/arinsal" ]]; then
        BIN="$REPO_ROOT/target/fastrel/arinsal"
    elif [[ -x "$REPO_ROOT/target/release/arinsal" ]]; then
        BIN="$REPO_ROOT/target/release/arinsal"
    elif [[ -x "$REPO_ROOT/target/debug/arinsal" ]]; then
        BIN="$REPO_ROOT/target/debug/arinsal"
    else
        echo "Building arinsal (fastrel)..." >&2
        (cd "$REPO_ROOT" && cargo build --quiet --profile fastrel -p arinsal_erl_main -p arinsal_vm --bin arinsal --bin erl_child_setup)
        BIN="$REPO_ROOT/target/fastrel/arinsal"
    fi
    EXTRA_ARGS+=(--arinsal "$BIN")
fi

exec "$FUZZ_BIN" run \
    --seeds "$SEEDS" \
    --ebin "$EBIN_DIR" \
    --out "$OUT_DIR" \
    --scratch "$REPO_ROOT/tmp" \
    "${EXTRA_ARGS[@]}" \
    "$@"
