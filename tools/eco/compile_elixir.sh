#!/usr/bin/env bash
# Compile the applications of an installed Elixir with the `erl` that is first in PATH.
# usage: compile_elixir.sh <elixir root> <out dir>
set -euo pipefail
root=$1
out=$2
# System holds the date of its build and the git revision of the current directory.
export SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-1700000000} GIT_DIR=/nonexistent
for app in elixir eex ex_unit iex logger mix; do
    mkdir -p "$out/$app"
    find "$root/lib/$app/lib" -name '*.ex' -print0 | LC_ALL=C sort -z |
        xargs -0 "$root/bin/elixirc" --ignore-module-conflict -o "$out/$app" \
            > "$out/$app.log" 2>&1 || echo "$app: elixirc exited with $?" >> "$out/$app.log"
done
