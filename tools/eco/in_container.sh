#!/usr/bin/env bash
# Runs inside the container, once for each runtime: compile one project, or run its tests.
# The runtime is at /rt and Elixir at /elixir on both sides, so that the paths in the beams agree.
# usage: in_container.sh <project> <directory in it> build[<round>]|<round of the tests>
#   /work keeps the project between the calls; /out gets the logs and the beams.
set -uo pipefail
project=$1 subdir=$2 step=$3
export PATH=/rt/bin:/elixir/bin:/work/bin:/usr/bin:/bin HOME=/work/home LC_ALL=C.UTF-8 CI=true
export MIX_ENV=test HEX_OFFLINE=1 SOURCE_DATE_EPOCH=1700000000 ERL_FLAGS="+S 2:2"
# Packages with C sources download a binary for the target otherwise.
export ELIXIR_MAKE_FORCE_BUILD=true EXQLITE_FORCE_BUILD=true BCRYPT_ELIXIR_FORCE_BUILD=true
dir=/work/$project/$subdir
rebar="escript /downloads/tools/rebar3"

# phase <name> <command...>: output to <name>.log, and a line `name status seconds` in phases.txt.
phase() {
    local name=$1 start status
    shift
    start=$EPOCHREALTIME
    timeout -k 5 1200 "$@" > "/out/$name.log" 2>&1 < /dev/null
    status=$?
    echo "$name $status $(awk "BEGIN { print $EPOCHREALTIME - $start }")" >> /out/phases.txt
    return $status
}

# unpack <package> <version> <directory>: the contents of a Hex package.
unpack() {
    mkdir -p "$3" && tar -xOf "/downloads/hex/$1-$2.tar" contents.tar.gz | tar -xzf - -C "$3"
}

# Which tool runs the tests: a rebar project may have a mix.exs for its users only.
tool() {
    if [ -f test/test_helper.exs ] || [ ! -f rebar.config ] && [ -f mix.exs ]; then
        echo mix
    elif [ -f erlang.mk ]; then
        echo make
    else
        echo rebar
    fi
}

build() {
    mkdir -p "$HOME" /work/bin
    cp -r "/downloads/src/$project" "/work/$project"
    cd "$dir" || exit 2
    # What the project does not lock: extras.txt.
    local deps=deps package version
    if [ "$(tool)" = rebar ]; then
        deps=_checkouts
        while read -r package version; do
            unpack "$package" "$version" "_checkouts/$package"
        done < "/downloads/deps/$project.txt"
    fi
    if [ -d "/downloads/extras/$project" ]; then
        mkdir -p "$deps"
        cp -r "/downloads/extras/$project/." "$deps/"
        if [ -f deps/mix.lock ]; then
            (echo "%{" && cat deps/mix.lock && echo "}") > mix.lock
            rm deps/mix.lock
        fi
    fi
    if [ "$(tool)" = mix ]; then
        phase tools mix archive.install --force /downloads/tools/hex.ez &&
            phase rebar mix local.rebar --force rebar3 /downloads/tools/rebar3 || return 1
        if [ -f mix.lock ]; then
            phase unpack elixir /eco/unpack_deps.exs /downloads/hex || return 1
        fi
        # Mix takes a dependency from git for missing when it has no repository.
        for package in deps/*/; do
            [ -f "$package/.hex" ] || git init -q "$package"
        done
        phase deps mix deps.compile && phase compile mix compile --no-deps-check
    elif [ "$(tool)" = make ]; then
        # Some dependencies call rebar3 by its name, and some have an erlang.mk that is too old for OTP 29.
        printf '#!/bin/sh\nexec escript /downloads/tools/rebar3 "$@"\n' > /work/bin/rebar3
        chmod +x /work/bin/rebar3
        for file in deps/*/erlang.mk; do cp erlang.mk "$file"; done
        # erlang.mk writes a Makefile for the dependencies that it fetches and that do not use it, and
        # fills the list of modules, which must be there.
        for package in deps/*/; do
            [ -f "$package/erlang.mk" ] && continue
            echo "include ../../erlang.mk" > "$package/Makefile"
            for file in "$package"/src/*.app.src; do
                [ ! -f "$file" ] || grep -q modules "$file" || sed -i 's/{vsn,/{modules, []}, {vsn,/' "$file"
            done
        done
        phase deps make deps test-deps && phase compile make app
    else
        phase compile $rebar compile
    fi
}

tests() {
    cd "$dir" || exit 2
    # For the suites that start more nodes: Node.start/1 needs one that runs already.
    /rt/erts-*/bin/epmd -daemon
    case $project in postgrex | ecto_sql | oban) source /eco/postgres.sh ;; esac
    if [ "$project" = ecto_sql ]; then
        # Its own tests, then the ones against a database.
        phase test bash -c 'mix test --no-deps-check --seed 0; status=$?
            ECTO_ADAPTER=pg mix test --no-deps-check --seed 0 && exit $status'
    elif [ "$project" = oban ]; then
        export POSTGRES_URL=postgres://postgres@127.0.0.1:5432/oban_test
        for task in ecto.create ecto.migrate; do
            mix $task --no-deps-check -r Oban.Test.Repo -r Oban.Test.LiteRepo
        done > /out/setup.log 2>&1
        # There is no MySQL server here.
        phase test mix test --no-deps-check --seed 0 --exclude dolphin
    elif [ "$(tool)" = mix ]; then
        phase test mix test --no-deps-check --seed 0
    elif [ "$(tool)" = make ]; then
        phase test make -k eunit ct
    elif compgen -G "test/*_SUITE.erl" > /dev/null && ! compgen -G "test/*_tests.erl" > /dev/null; then
        phase test $rebar ct
    else
        phase test $rebar eunit
    fi
}

if [[ $step = build* ]]; then
    build
    status=$?
    # The beams, with the path that they have in the project.
    mkdir -p /out/beams
    (cd "$dir" && find . -name '*.beam' -print0 | tar --null -cf - -T - | tar -xf - -C /out/beams)
    exit $status
fi
tests
