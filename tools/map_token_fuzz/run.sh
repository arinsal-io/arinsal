#!/usr/bin/env bash
# Random programs for the in-place map update (map_token_fuzz.erl) on `erl` and on Arinsal.
# Usage: tools/map_token_fuzz/run.sh FROM COUNT [BATCH]
#   Seeds FROM..FROM+COUNT-1, BATCH (300) per pair of nodes, so no node lives long. A batch
#   without a difference is deleted; one with a difference stays in $OUT/<first seed> (`out` is
#   Arinsal's output) and the script exits with 1 at the end.
#   One seed again: run.sh SEED 1. Its source:
#   erl -noshell -pa <ebin> -eval 'map_token_fuzz:show(SEED).'
# Environment:
#   ARINSAL_BIN  the runtime to test (default: target/release/arinsal)
#   OUT          where the batches go (default: tmp/map_token_fuzz)
#   SECONDS_MAX  no new batch after this many seconds
# A long run, one shard:
#   systemd-run --user --scope -q -p MemoryMax=4G -p MemorySwapMax=0 \
#     env SECONDS_MAX=2700 tools/map_token_fuzz/run.sh 1000000 1000000
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
FROM="$1"; COUNT="$2"; BATCH="${3:-300}"
BIN="${ARINSAL_BIN:-$ROOT/target/release/arinsal}"
OUT="${OUT:-$ROOT/tmp/map_token_fuzz}"
EBIN="$OUT/ebin_$$"
mkdir -p "$EBIN"
trap 'rm -rf "$EBIN"' EXIT
erlc -o "$EBIN" "$HERE/map_token_fuzz.erl"
ELIXIR="$(elixir -e 'IO.puts(:code.lib_dir(:elixir))')/ebin"
bad=0
for ((s = FROM; s < FROM + COUNT; s += BATCH)); do
    [[ -n "${SECONDS_MAX:-}" && $SECONDS -ge $SECONDS_MAX ]] && break
    last=$((s + BATCH - 1 < FROM + COUNT - 1 ? s + BATCH - 1 : FROM + COUNT - 1))
    dir="$OUT/$s"
    rm -rf "$dir"
    mkdir -p "$dir"
    timeout 900 erl +S 2 -noshell -pa "$EBIN" "$ELIXIR" \
        -eval "map_token_fuzz:reference(\"$dir\", $s, $last)." >"$dir/ref_out" 2>&1 ||
        { echo "batch $s: erl failed"; tail -3 "$dir/ref_out"; bad=1; continue; }
    if timeout 900 "$BIN" +S 2 -noshell -pa "$EBIN" "$ELIXIR" \
        -eval "map_token_fuzz:check(\"$dir\")." >"$dir/out" 2>&1; then
        echo "batch $s: $(grep '^checked' "$dir/out") $(grep -o 'compile_errors=.*' "$dir/ref_out")"
        rm -rf "$dir"
    else
        echo "batch $s: FAILED, see $dir/out: $(tail -1 "$dir/out" | cut -c1-200)"
        bad=1
    fi
done
exit $bad
