#!/usr/bin/env bash
# Checks an unpacked release package the way its users run it: only the package and the tools of
# the system on PATH, sockets on the loopback interface only.
#
# usage: smoke_test.sh <unpacked package> [<check>...]
#
# Runs every check (or the named ones), prints one line for each, and fails if any failed.
# Works with bash 3.2 and without GNU tools (macOS).
set -uo pipefail

if [ "$#" -lt 1 ]; then
    echo "usage: smoke_test.sh <unpacked package> [<check>...]" >&2
    exit 2
fi
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)
package=$(cd "$1" && pwd -P) || exit 2
shift
only=" $* "

system_path=/usr/bin:/bin:/usr/sbin:/sbin
if found=$(PATH=$system_path command -v erl epmd erlc); then
    echo "smoke_test.sh: an Erlang on $system_path would hide what the package lacks: $found" >&2
    exit 2
fi

root="$package/lib/arinsal/otp"
bin="$package/bin"
os=$(uname -s)
# A path of a Unix socket or FIFO has about 100 bytes at most: not under a deep TMPDIR.
work=$(mktemp -d /tmp/arinsal-smoke.XXXXXX)
work=$(cd "$work" && pwd -P)
mkdir "$work/home"
epmd_port=""
pids=""
failed=""

# What a user has: HOME and PATH. Everything else of the caller's environment stays out.
# `"${clean[@]}" <command>` becomes that command: $! is its process.
set_environment() {
    clean=(env -i "HOME=$work/home" "PATH=$bin:$system_path" LANG=C.UTF-8 TERM=dumb
        "ERL_CRASH_DUMP=$work/erl_crash.dump" ERL_EPMD_ADDRESS=127.0.0.1
        "ERL_EPMD_PORT=${epmd_port:-1}")
}
set_environment

# limit <seconds> <command>...: macOS has no timeout(1).
limit() {
    local seconds=$1 pid guard status
    shift
    "$@" &
    pid=$!
    (
        n=0
        while [ "$n" -lt "$seconds" ] && kill -0 "$pid" 2>/dev/null; do
            sleep 1
            n=$((n + 1))
        done
        kill -9 "$pid" 2>/dev/null && echo "killed after $seconds s: $*" >&2
    ) > /dev/null &
    guard=$!
    status=0
    wait "$pid" || status=$?
    kill "$guard" 2>/dev/null || true
    wait "$guard" 2>/dev/null || true
    return "$status"
}

# until_true <seconds> <command>...
until_true() {
    local n=$(($1 * 5))
    shift
    while ! "$@" > /dev/null 2>&1; do
        n=$((n - 1))
        [ "$n" -gt 0 ] || return 1
        sleep 0.2
    done
}

# erl_check <function> [<argument>...]: a function of smoke_test.erl
erl_check() {
    limit 180 "${clean[@]}" erl -noinput -pa "$work" -run smoke_test "$@"
}

loopback=(-kernel inet_dist_use_interface "{127,0,0,1}")

check() {
    local name=$1 out status
    if [ "$only" != "  " ]; then
        case "$only" in *" $name "*) ;; *) return ;; esac
    fi
    out="$work/$name.log"
    mkdir -p "$work/$name"
    (cd "$work/$name" && set -e && "check_$name") > "$out" 2>&1
    status=$?
    if [ "$status" -eq 0 ]; then
        printf 'ok    %s\n' "$name"
    else
        printf 'FAIL  %s (status %s)\n' "$name" "$status"
        tail -n 25 "$out" | sed 's/^/      /'
        failed="$failed $name"
    fi
}

cleanup() {
    local pid
    for pid in $pids; do
        kill "$pid" 2>/dev/null
    done
    if [ -n "$epmd_port" ] && [ -x "$bin/epmd" ]; then
        "${clean[@]}" "$bin/epmd" -port "$epmd_port" -kill > /dev/null 2>&1
    fi
    rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

check_checksums() {
    cd "$package"
    if [ "$os" = Darwin ]; then
        shasum -a 256 -c SHA256SUMS > /dev/null
    else
        sha256sum --quiet -c SHA256SUMS
    fi
}

check_version() {
    local release
    release=$("${clean[@]}" arinsal --version | sed -n 's/^arinsal \([^ ]*\) .*/\1/p')
    echo "release $release"
    erl_check version "$release"
    "${clean[@]}" erl -version
    # The package works from a directory that is not on PATH, through a link, and with the
    # variables of another Erlang in the environment.
    ln -s "$bin/erl" linked_erl
    "${clean[@]}" PATH="$system_path" ROOTDIR=/nowhere BINDIR=/nowhere/bin EMU=x \
        ./linked_erl -noinput -eval 'halt(0)'
}

check_files() {
    erl_check files "$package"
}

check_libraries() {
    local file missing=""
    for file in "$root"/lib/*/priv/lib/*.so "$root"/lib/wx-*/priv/*.so \
        "$root"/lib/os_mon-*/priv/bin/* "$root"/erts-*/bin/arinsal; do
        [ -f "$file" ] || continue
        case "$os" in
            Darwin)
                codesign --verify "$file"
                otool -L "$file" | sed -n '2,$s/^[[:space:]]*\(\/[^ ]*\) .*/\1/p' |
                    while IFS= read -r lib; do
                        case "$lib" in
                            # These exist in the cache of the dynamic linker only.
                            /usr/lib/* | /System/*) ;;
                            *) [ -f "$lib" ] || echo "$file needs $lib" ;;
                        esac
                    done > otool.txt
                [ ! -s otool.txt ] || { cat otool.txt; missing=yes; }
                ;;
            *)
                if ldd "$file" | grep "not found"; then
                    echo "in $file"
                    missing=yes
                fi
                ;;
        esac
    done
    [ -z "$missing" ]
}

check_crypto() { erl_check crypto; }
check_tls() { erl_check tls; }
check_asn1() { erl_check asn1; }
check_os_mon() { erl_check os_mon; }
check_runtime_tools() { erl_check runtime_tools "$PWD"; }

check_erlc() {
    printf -- '-module(hello).\n-export([main/1]).\nmain(_) -> io:format("hello~n").\n' > hello.erl
    printf -- '-module(broken).\nf( -> .\n' > broken.erl
    limit 60 "${clean[@]}" erlc hello.erl
    [ "$("${clean[@]}" erl -noinput -run hello main x -s erlang halt)" = hello ]
    if limit 60 "${clean[@]}" erlc broken.erl; then
        echo "erlc has status 0 for a broken file"
        return 1
    fi
}

check_escript() {
    # shellcheck disable=SC2016
    printf '#!/usr/bin/env escript\n%%%%! -smp auto\nmain([A, B]) -> io:format("~s ~b~n", [filename:basename(escript:script_name()), list_to_integer(A) + list_to_integer(B)]), halt(3).\n' > add
    chmod +x add
    status=0
    out=$(limit 60 "${clean[@]}" ./add 2 3) || status=$?
    [ "$out" = "add 5" ] && [ "$status" -eq 3 ]
    cat > X-MIB.mib <<'MIB'
X-MIB DEFINITIONS ::= BEGIN
IMPORTS enterprises FROM RFC1155-SMI;
smoke OBJECT IDENTIFIER ::= { enterprises 99999 }
END
MIB
    limit 60 "${clean[@]}" snmpc X-MIB.mib
    [ -f X-MIB.bin ]
}

# Dialyzer reads the abstract code that OTP's modules carry.
check_dialyzer() {
    limit 60 "${clean[@]}" dialyzer --version
    printf -- '-module(wrong).\n-export([f/0]).\nf() -> 1 + a.\n' > wrong.erl
    limit 300 "${clean[@]}" dialyzer --build_plt -Wno_unknown --output_plt plt --apps erts
    status=0
    out=$(limit 120 "${clean[@]}" dialyzer --plt plt --src wrong.erl) || status=$?
    echo "$out"
    [ "$status" -eq 2 ]
    echo "$out" | grep -q "no local return"
    limit 120 "${clean[@]}" typer --plt plt wrong.erl | grep -q "spec f()"
}

check_common_test() {
    printf -- '-module(a_SUITE).\n-export([all/0, one/1]).\nall() -> [one].\none(_) -> ok.\n' > a_SUITE.erl
    limit 120 "${clean[@]}" ct_run -suite a_SUITE -logdir . -sname ct@localhost "${loopback[@]}" -noinput
}

check_distribution() {
    "${clean[@]}" erl -noinput -sname smoke_b@localhost -setcookie smoke "${loopback[@]}" \
        -pa "$work" > b.log 2>&1 &
    b=$!
    status=0
    limit 120 "${clean[@]}" erl -noinput -sname smoke_a@localhost -setcookie smoke "${loopback[@]}" \
        -pa "$work" -run smoke_test dist smoke_b@localhost || status=$?
    [ "$status" -eq 0 ] || kill "$b"
    wait "$b"
    [ "$status" -eq 0 ]
    "${clean[@]}" epmd -names | grep -q "port $epmd_port"
}

registered() {
    "${clean[@]}" epmd -names | grep -q "name $1 at"
}

check_erl_call() {
    "${clean[@]}" erl -noinput -sname smoke_c@localhost -setcookie smoke "${loopback[@]}" > c.log 2>&1 &
    c=$!
    status=0
    until_true 60 registered smoke_c || status=$?
    out=$(limit 30 "${clean[@]}" erl_call -sname smoke_c@localhost -c smoke -a 'erlang node') || status=$?
    limit 30 "${clean[@]}" erl_call -sname smoke_c@localhost -c smoke -q || status=$?
    wait "$c" || true
    echo "$out"
    [ "$status" -eq 0 ] && [ "$out" = smoke_c@localhost ]
}

# heart runs HEART_COMMAND when the node dies.
check_heart() {
    "${clean[@]}" HEART_COMMAND="touch '$PWD/restarted'" HEART_BEAT_TIMEOUT=11 \
        erl -noinput -heart -eval "ok = file:write_file(\"pid\", os:getpid())" &
    heart=$!
    until_true 60 test -s pid
    kill -9 "$heart"
    wait "$heart" || true
    until_true 60 test -f restarted
}

check_run_erl() {
    mkdir pipe log
    "${clean[@]}" run_erl -daemon "$PWD/pipe/" "$PWD/log" "exec erl"
    until_true 60 grep -q "1>" log/erlang.log.1
    # to_erl passes what it reads to the shell of the node.
    { printf 'file:write_file("%s/written", atom_to_list(node())).\n' "$PWD"; sleep 3; } |
        limit 30 "${clean[@]}" to_erl "$PWD/pipe/" || true
    until_true 30 test -s written
    { printf 'halt().\n'; sleep 2; } | limit 30 "${clean[@]}" to_erl "$PWD/pipe/" || true
    [ "$(cat written)" = "nonode@nohost" ]
}

# A release made with systools, unpacked elsewhere and started without the package on PATH.
check_release() {
    erl_check make_release "$PWD"
    mkdir "$work/target"
    tar -xzf smoke-1.tar.gz -C "$work/target"
    set -- "$work"/target/erts-*/bin
    out=$(limit 60 "${clean[@]}" PATH="$system_path" "$1/erl" -noinput \
        -boot "$work/target/releases/1/start" -config "$work/target/releases/1/sys")
    echo "$out"
    echo "$out" | grep -qx "smoke $work/target"
    rm -rf "$work/target"
}

check_reltool() {
    erl_check reltool "$PWD/target"
    out=$(limit 60 "${clean[@]}" PATH="$system_path" ./target/bin/erl -noinput \
        -eval 'io:format("~s~n", [code:root_dir()]), halt().')
    echo "$out"
    [ "$out" = "$PWD/target" ]
}

# Port programs, C nodes and NIFs outside the package build against its headers and libei.
check_c_interface() {
    if ! PATH=$system_path command -v cc > /dev/null || ! echo 'int main(void) { return 0; }' | cc -x c - -o t; then
        echo "no C compiler"
        return 0
    fi
    cat > nif.c <<'C'
#include <erl_nif.h>
#include <ei.h>
static ERL_NIF_TERM version(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
    ei_x_buff x;
    int len, v = 0;
    len = 0;
    if (ei_init() != 0 || ei_x_new_with_version(&x) != 0 || ei_x_encode_long(&x, 42) != 0)
        return enif_make_badarg(env);
    ei_decode_version(x.buff, &len, &v);
    ei_x_free(&x);
    return enif_make_int(env, v);
}
static ErlNifFunc funcs[] = {{"version", 0, version}};
ERL_NIF_INIT(nif, funcs, NULL, NULL, NULL, NULL)
C
    printf -- '-module(nif).\n-export([version/0, load/0]).\nload() -> erlang:load_nif("./nif", 0).\nversion() -> erlang:nif_error(not_loaded).\n' > nif.erl
    if [ "$os" = Darwin ]; then
        flags=(-bundle -undefined dynamic_lookup)
    else
        flags=(-shared)
    fi
    ei=$("${clean[@]}" erl -noinput -eval 'io:format("~s", [code:lib_dir(erl_interface)]), halt().')
    "${clean[@]}" cc -fPIC "${flags[@]}" -I"$root/usr/include" nif.c -L"$ei/lib" -lei -o nif.so
    limit 60 "${clean[@]}" erlc nif.erl
    [ "$("${clean[@]}" erl -noinput -eval 'ok = nif:load(), io:format("~p", [nif:version()]), halt().')" = 131 ]
}

check_wx() {
    if [ ! -f "$(echo "$root"/lib/wx-*/priv/wxe_driver.so)" ]; then
        echo "a package without wx"
        return 0
    fi
    out=$(erl_check wx 2>&1)
    echo "$out"
    case "$out" in
        *"wx:new() ok"*) ;;
        *"Unable to initialize GTK+"*"wx:new() {load,"*) [ "$os" = Linux ] ;;
        *) return 1 ;;
    esac
}

echo "smoke_test.sh: $package on $os $(uname -m)"
if ! "${clean[@]}" erlc -o "$work" "$here/smoke_test.erl"; then
    echo "FAIL  erlc does not compile smoke_test.erl"
    exit 1
fi
epmd_port=$("${clean[@]}" erl -noinput -pa "$work" -run smoke_test free_port)
set_environment

for name in checksums version files libraries crypto tls asn1 os_mon runtime_tools erlc escript \
    dialyzer common_test distribution erl_call heart run_erl release reltool c_interface wx; do
    check "$name"
done

if [ -n "$failed" ]; then
    echo "smoke_test.sh: failed:$failed"
    exit 1
fi
echo "smoke_test.sh: all checks passed"
