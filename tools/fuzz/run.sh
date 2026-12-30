#!/usr/bin/env bash
# Random programs on `erl` and on Arinsal (README.md beside this file).
#
#   tools/fuzz/run.sh count=200                          200 seeds of every family
#   tools/fuzz/run.sh families=ets,maps from=1 count=500
#   tools/fuzz/run.sh seconds=600 from=20270101          a fixed time, shared by the families
#   tools/fuzz/run.sh show=procs from=17                 the text of a program
#   tools/fuzz/run.sh file=X.erl options=ets             one program from a file, run as that family
#
# Others: out=<directory> (tmp/fuzz), shrink=<seconds a difference may take>, first=1 (end at the
# first difference), known=<a failures.tsv, whose differences are only counted>, stop=<file> (end
# at once when it is there). ARINSAL_BIN names the runtime to test (target/release/arinsal).
# Exits with 0 when nothing differs; every difference is in <out>/failures and failures.tsv.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
out=$root/tmp/fuzz
for a in "$@"; do [[ $a == out=* ]] && out=${a#out=}; done
mkdir -p "$out"
out=$(cd "$out" && pwd)
arinsal=${ARINSAL_BIN:-$root/target/release/arinsal}
export ARINSAL_OTP_ROOT=${ARINSAL_OTP_ROOT:-$(erl -noshell -eval 'io:put_chars(code:root_dir()), halt().')}

# The modules a program or the worker calls; built once for every shard of a run.
ebin=${FUZZ_EBIN:-$out/ebin}
if [[ -z ${FUZZ_EBIN:-} ]]; then
    mkdir -p "$ebin"
    fixtures=$root/crates/vm/tests/fixtures ets=$root/crates/vm/tests/ets
    erlc -W0 -o "$ebin" "$here"/*.erl "$root"/tools/tier2_fuzz/fuzz_worker.erl "$root"/tools/map_token_fuzz/map_token_fuzz.erl \
        "$root"/tools/sig_fuzz/sig_fuzz.erl "$root"/tools/port_fuzz/port_fuzz.erl "$ets"/ets_random_specs.erl "$ets"/ets_lock_free_reads.erl \
        "$fixtures"/{term_equality_random,term_identity_random,term_order_random,list_walks,selective_receive_random,exchange_random}.erl \
        "$fixtures"/nif_call/nif_call.erl
    cc -O1 -fPIC -shared -I "$ARINSAL_OTP_ROOT/usr/include" -o "$ebin/nif_call.so" "$fixtures"/nif_call/nif_call.c
fi
export TIER2_FUZZ=$root/tools/tier2_fuzz/target/release/tier2_fuzz
[[ -n ${FUZZ_EBIN:-} ]] || cargo build --quiet --release --manifest-path "$root/tools/tier2_fuzz/Cargo.toml"
elixir=${FUZZ_ELIXIR:-$(elixir -e 'IO.puts(:code.lib_dir(:elixir))')/ebin}
exec erl +S 2 -noshell -pa "$ebin" "$elixir" -run fuzz main "arinsal=$arinsal" "paths=$ebin:$elixir" "$@" "out=$out"
