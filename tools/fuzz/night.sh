#!/usr/bin/env bash
# The night run: random programs of every family for a fixed time, on cores 4 to 7 only.
#
#   FUZZ_LOCKS=<lock file>:<lock file> systemd-run --user --unit=fuzz-night -E FUZZ_LOCKS \
#       -p MemoryMax=24G -p MemorySwapMax=0 -p OOMPolicy=continue <repository>/tools/fuzz/night.sh SECONDS [SHARDS]
#
# SECONDS is the whole window. While a benchmark holds one of the locks nothing runs: the start
# waits, and a benchmark that begins later stops the programs in about ten seconds; the rest of the
# window goes on when the locks are free. The seeds follow from the date, so every night has new ones.
#
# A night is one directory, $FUZZ_NIGHTS/<date>: failures/, failures.tsv, varies.tsv, the logs.
# Its summary is one line on stdout and in $FUZZ_NIGHTS/summary.txt. Differences whose lines are
# in $FUZZ_NIGHTS/known.tsv (lines of a failures.tsv) are counted, not reported again.
# Exits with 0 without a difference, 1 with one, 2 when a shard broke or nothing ran.
#
# ARINSAL_BIN   the runtime to test (target/release/arinsal); copied, a build does not disturb it
# FUZZ_NIGHTS   where the nights go (tmp/fuzz_nights)
# FUZZ_LOCKS    the files that benchmarks lock with flock, separated by ":" (none)
# FUZZ_BLOCK    seconds of one block (600); FUZZ_CPUS (4-7,12-15)
set -uo pipefail
window=${1:?seconds} shards=${2:-6}
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
nights=${FUZZ_NIGHTS:-$root/tmp/fuzz_nights}
locks=${FUZZ_LOCKS:-}
block=${FUZZ_BLOCK:-600}
cpus=${FUZZ_CPUS:-4-7,12-15}
((shards >= 1 && shards <= 9)) || { echo "1 to 9 shards" >&2; exit 2; }
end=$((SECONDS + window)) waited=0

# Looked up in the kernel's list. To try the lock would hold it for a moment, and a benchmark that
# asks for it just then with `flock -n` would be refused.
held() {
    local l major minor inode
    for l in ${locks//:/ }; do
        [[ -e $l ]] || continue
        read -r major minor inode < <(stat -c '%Hd %Ld %i' "$l")
        grep -q "$(printf ' %02x:%02x:%s ' "$major" "$minor" "$inode")" /proc/locks && return 0
    done
    return 1
}
wait_for_locks() {
    while held && ((SECONDS < end)); do sleep 2; waited=$((waited + 2)); done
}

# Nothing is built either while a benchmark runs.
wait_for_locks
taskset -pc "$cpus" $$ >/dev/null || exit 2
date=$(date +%Y%m%d) out=$nights/$date
for ((n = 2; ; n++)); do [[ -e $out ]] || break; out=$nights/$date.$n; done
mkdir -p "$out/bin"
bin=${ARINSAL_BIN:-$root/target/release/arinsal}
cp "$bin" "$(dirname "$bin")/erl_child_setup" "$out/bin/" || exit 2
export ARINSAL_BIN=$out/bin/arinsal
"$here/run.sh" show=bifs from=1 out="$out" >/dev/null || { echo "the build failed" >&2; exit 2; }
export FUZZ_EBIN=$out/ebin
FUZZ_ELIXIR=$(elixir -e 'IO.puts(:code.lib_dir(:elixir))')/ebin && export FUZZ_ELIXIR
touch "$out/failures.tsv"

for ((b = 0; SECONDS < end && b < 100; b++)); do
    wait_for_locks
    left=$((end - SECONDS))
    ((left > 0)) || break
    # What an earlier block found is not reported again.
    cat "$nights/known.tsv" "$out/failures.tsv" >"$out/known.tsv" 2>/dev/null
    rm -f "$out/stop"
    pids=()
    for ((s = 0; s < shards; s++)); do
        # date, second run of a day, shard, block, program: no seed twice
        from=$((((date * 10 + (n - 2) % 10) * 10 + s) * 100 + b))
        "$here/run.sh" seconds=$((left < block ? left : block)) from="${from}0000" out="$out" known="$out/known.tsv" \
            stop="$out/stop" >"$out/$b.$s.log" 2>&1 &
        pids+=($!)
    done
    while kill -0 "${pids[@]}" 2>/dev/null; do
        # At the end of the window too: what still runs could take minutes more.
        if held || ((SECONDS >= end)); then touch "$out/stop"; fi
        sleep 1
    done
    wait
done
rm -f "$out/stop" "$out/known.tsv"

shopt -s nullglob
logs=("$out"/*.log)
sum() { cat /dev/null "${logs[@]}" | grep -ohE "^programs=.*" | grep -oE "\b$1=[0-9]+" | awk -F= '{n += $2} END {print n + 0}'; }
broken=0
for l in "${logs[@]}"; do grep -q '^programs=' "$l" || broken=$((broken + 1)); done
programs=$(sum programs) different=$(sum different)
line="fuzz ${out##*/}: programs=$programs different=$different repeated=$(sum repeated) known=$(sum known) not_looked=$(sum not_looked)"
line+=" erl_varies=$(sum erl_varies) erl_no_result=$(sum erl_no_result) unchecked=$(sum unchecked) no_program=$(sum no_program) broken=$broken blocks=$b waited=${waited}s"
line+=" arinsal=$(md5sum "$ARINSAL_BIN" | cut -c1-8) $out/failures.tsv"
echo "$line" | tee -a "$nights/summary.txt"
# The copy of the runtime is only of use to look at a difference.
((broken > 0 || different > 0)) || rm -r "$out/bin"
((broken == 0 && programs > 0)) || exit 2
((different == 0 && $(sum no_program) == 0))
