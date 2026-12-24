#!/usr/bin/env bash
# Installs the runtime into an OTP root: the programs that OTP builds from erts/etc and
# erts/emulator, the scripts of erts/etc/unix, and what OTP's own Install script derives
# from them (bin/, releases/RELEASES, start_erl.data).
#
# The result is the layout of `make install`, and can be moved: no file names the directory.
set -euo pipefail

if [ "$#" -ne 2 ]; then
    echo "usage: install_runtime.sh <cargo-output-dir> <otp-root>" >&2
    exit 2
fi
programs=$(cd "$1" && pwd -P)
root=$(cd "$2" && pwd -P)
repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)
eval "$("$repo/tools/otp_version.sh")"
etc="$repo/third_party/otp/erts/etc/unix"
if [ ! -f "$etc/Install.src" ]; then
    echo "install_runtime.sh: $etc is missing; run ./tools/otp_sources.sh dev" >&2
    exit 1
fi

erts="erts-${ERTS_VERSION}"
bin="$root/$erts/bin"
rm -rf "$bin" "$root/bin"
mkdir -p "$bin" "$root/misc"

install_program() {
    if [ ! -x "$programs/$1" ]; then
        echo "install_runtime.sh: program is missing: $programs/$1" >&2
        exit 1
    fi
    cp "$programs/$1" "$bin/$2"
    chmod 755 "$bin/$2"
}

# The runtime does the work of erlexec and of the emulator in one program. Both names are
# links beside it, so they stay valid when a release copies the erts directory.
install_program arinsal arinsal
ln -s arinsal "$bin/erlexec"
ln -s arinsal "$bin/beam.smp"
install_program erl_child_setup erl_child_setup
for program in ct_run dialyzer epmd erl_call erlc escript heart inet_gethost run_erl to_erl typer; do
    install_program "arinsal_$program" "$program"
done

# The rules `erl.src` and `Install` of erts/etc/common/Makefile.in, and its release_spec.
sed -e "s;%EMULATOR%;beam;" -e "s;%EMULATOR_NUMBER%;;" -e "s;%VSN%;${ERTS_VERSION};" \
    "$etc/erl.src.src" > "$bin/erl.src"
cp "$etc/start.src" "$etc/start_erl.src" "$bin/"
cp "$etc/format_man_pages" "$root/misc/"
sed -e "s;%I_VSN%;${ERTS_VERSION};" -e "s;%EMULATOR%;beam;" -e "s;%EMULATOR_NUMBER%;;" \
    -e "s;%I_SYSTEM_VSN%;${OTP_MAJOR};" "$etc/Install.src" > "$root/Install"
chmod 755 "$bin/erl.src" "$bin/start.src" "$bin/start_erl.src" "$root/misc/format_man_pages" "$root/Install"

# %FINAL_ROOTDIR% is what the scripts use when no directory above $0 holds the root: $0 is then
# a link into it. OTP writes the absolute path of the installation there; an archive has none,
# so the scripts search again from the file the link leads to.
# shellcheck disable=SC2016
(cd "$root" && ./Install -cross -minimal '$(find_rootdir "$(readlink -f "$0")" /)')

# erl_interface has its program too (its release_spec).
for ei in "$root"/lib/erl_interface-*; do
    mkdir -p "$ei/bin"
    ln -sf ../../../bin/erl_call "$ei/bin/erl_call"
done

# Programs of the applications, as links in bin (`install.bin` leaves this to the packager).
(
    cd "$root/bin"
    for program in ../lib/*/bin/* ../lib/*/priv/bin/*; do
        name=${program##*/}
        if [ -f "$program" ] && [ -x "$program" ] && [ ! -e "$name" ]; then
            ln -s "$program" "$name"
        fi
    done
)
