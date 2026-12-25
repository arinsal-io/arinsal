#!/usr/bin/env bash
# Runs sig_fuzz for a long time, by hand: one node after another in each shard, every node with new
# seeds and the next number of schedulers, ended after at most 20 minutes. Prints the violations
# and the number of rounds; exits 0 only without a violation and without a node that failed.
#
# usage: tools/sig_fuzz/run.sh EMULATOR MINUTES [SHARDS] [FIRST_SEED]
#   EMULATOR   `erl` (what a rule must hold on first), or target/release/arinsal with
#              ARINSAL_OTP_ROOT set to the OTP installation
# The output of every node stays in tmp/sig_fuzz/.
set -u
emu=$1 minutes=$2 shards=${3:-3} first=${4:-$(date +%s)}
here=$(cd "$(dirname "$0")" && pwd)
out=$here/../../tmp/sig_fuzz
mkdir -p "$out" && rm -f "$out"/*.log
erlc -o "$out" "$here/sig_fuzz.erl" || exit 2
end=$((SECONDS + minutes * 60))
[[ ${emu##*/} == erl ]] && avoid=erl || avoid=
scheds=(1 2 4 8 $(($(nproc) * 2)))

shard() {
    local node=0 left sched seed log status
    while left=$((end - SECONDS)) && ((left > 0)); do
        sched=${scheds[$(((node + $1) % ${#scheds[@]}))]}
        seed=$((first + $1 * 10000000 + node * 100000))
        log=$out/$1-$node-S$sched.log
        ((left > 300)) && left=300
        timeout -k 5 1200 "$emu" +S "$sched" -noshell -pa "$out" \
            -run sig_fuzz main "$seed" 100000 "$left" $avoid >"$log" 2>&1
        status=$?
        ((status == 0)) || echo "node_failed status=$status" >>"$log"
        node=$((node + 1))
    done
}

for ((i = 0; i < shards; i++)); do shard "$i" & done
wait
grep -hE '^violation|^node_failed' "$out"/*.log | cut -c1-600
awk -F'[= ]' '/^rounds=/ { r += $2; v += $4 } END { printf "total rounds=%d violations=%d\n", r, v }' "$out"/*.log
! grep -qE '^violation|^node_failed' "$out"/*.log
