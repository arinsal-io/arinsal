#!/usr/bin/env bash
# The long run of tools/port_fuzz/port_fuzz.erl: the same seeds on `erl` and on Arinsal, a new node
# for every block of seeds.
#   tools/port_fuzz/run.sh <minutes> <first seed> [<arinsal erl wrapper> [<seeds a node runs>]]
# Prints a line per block. Stops at nothing: every seed that broke a rule on Arinsal or gave another
# result than OTP is in tmp/port_fuzz/<first seed>/diff.
set -u
root=$(cd "$(dirname "$0")/../.." && pwd)
minutes=$1 seed=$2 arinsal=${3:-$root/tmp/pkg/bin/erl} block=${4:-300}
out=$root/tmp/port_fuzz/$seed
mkdir -p "$out/ebin"
erlc -o "$out/ebin" "$root/tools/port_fuzz/port_fuzz.erl" || exit 1
end=$((SECONDS + minutes * 60)) found=0 seeds=0
node() { # <erl> <file>: a node that does not end within ten minutes is a hang
    timeout -k 5 600 "$1" -noshell -pa "$out/ebin" -run port_fuzz main "$seed" $((seed + block - 1)) \
        < /dev/null 2>&1 | grep -a '^[0-9]* {\|^leaks\|^[a-z]* {broken' > "$2"
}
while [ $SECONDS -lt $end ]; do
    node erl "$out/erl" & node "$arinsal" "$out/arinsal" & wait
    diff -a "$out/erl" "$out/arinsal" >> "$out/diff" || found=$((found + 1))
    grep -a broken "$out/arinsal" >> "$out/diff"
    seeds=$((seeds + block))
    echo "$(date +%T) seeds $seed-$((seed + block - 1)): lines $(wc -l < "$out/erl")/$(wc -l < "$out/arinsal")" \
        "broken $(grep -ac broken "$out/erl")/$(grep -ac broken "$out/arinsal")," \
        "$(tail -n1 "$out/arinsal" | cut -c1-80); $seeds seeds, $found blocks with a difference"
    seed=$((seed + block))
done
