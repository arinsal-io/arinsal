#!/usr/bin/env bash
# Runs inside the container, once for each runtime: compile one project, run its tests.
# The runtime is at /rt and Elixir at /elixir on both sides, so that the paths in the beams agree.
# usage: in_container.sh <project>, with the mounts of run.py (the ECO_* variables name others)
set -uo pipefail
project=$1
rt=${ECO_RT:-/rt} elixir=${ECO_ELIXIR:-/elixir} downloads=${ECO_DOWNLOADS:-/downloads}
out=${ECO_OUT:-/out} work=${ECO_WORK:-/work}
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
export PATH=$rt/bin:$elixir/bin:/usr/bin:/bin HOME=$work/home LC_ALL=C.UTF-8 CI=true
export MIX_ENV=test HEX_OFFLINE=1 SOURCE_DATE_EPOCH=1700000000 ELIXIR_ERL_OPTIONS="+S 4:4"
mkdir -p "$HOME" "$out"
cp -r "$downloads/src/$project" "$work/$project"
cd "$work/$project" || exit 2

# phase <name> <command...>: output to <name>.log, and a line `name status seconds` in phases.txt.
phase() {
    local name=$1 start status
    shift
    start=$EPOCHREALTIME
    "$@" > "$out/$name.log" 2>&1 < /dev/null
    status=$?
    echo "$name $status $(awk "BEGIN { print $EPOCHREALTIME - $start }")" >> "$out/phases.txt"
    return $status
}

if [ -f mix.exs ]; then
    if [ -f mix.lock ]; then
        phase tools mix archive.install --force "$downloads/tools/hex.ez" &&
            phase rebar mix local.rebar --force rebar3 "$downloads/tools/rebar3" &&
            phase unpack elixir "$here/unpack_deps.exs" "$downloads/hex" &&
            phase deps mix deps.compile || exit 1
    fi
    phase compile mix compile --no-deps-check && phase test mix test --no-deps-check --seed 0
elif [ -f rebar.config ]; then
    phase compile escript "$downloads/tools/rebar3" compile &&
        phase test escript "$downloads/tools/rebar3" eunit
else
    phase compile make && phase test make tests
fi
status=$?
# The beams, with the path that they had in the project.
find . -name '*.beam' -print0 | tar --null -cf - -T - | (mkdir -p "$out/beams" && tar -xf - -C "$out/beams")
exit $status
