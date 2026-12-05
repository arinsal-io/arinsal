#!/usr/bin/env bash
# Builds OTP from third_party/otp with wx into ~/.cache/arinsal/otp-<vsn>-wx for the -wx release variant.
set -euo pipefail

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)
eval "$("$repo/tools/otp_version.sh")"
prefix=${HOME}/.cache/arinsal/otp-${OTP_VERSION}-wx
otp_source="$repo/third_party/otp"

case "$(uname -s)" in
    Darwin)
        # OTP wx needs wxWidgets 3.2 (3.3 from brew lacks --enable-compat30).
        if ! brew list wxwidgets@3.2 >/dev/null 2>&1; then
            echo "build_otp_wx.sh: wxWidgets 3.2 is missing; install it with: brew install wxwidgets@3.2" >&2
            exit 1
        fi
        # The keg ships wx-config-3.2 only; OTP's configure looks for the name wx-config.
        wx_bin=$(mktemp -d)
        ln -s "$(ls "$(brew --prefix wxwidgets@3.2)"/bin/wx-config* | head -1)" "$wx_bin/wx-config"
        export PATH="$wx_bin:$PATH"
        wx_config="$wx_bin/wx-config"
        configure_args=(--with-odbc="$(brew --prefix unixodbc)" --with-ssl="$(brew --prefix openssl@3)" --enable-darwin-64bit)
        jobs=$(sysctl -n hw.ncpu)
        ;;
    Linux)
        wx_config=$(command -v wx-config || true)
        configure_args=()
        jobs=$(nproc)
        ;;
    *)
        echo "build_otp_wx.sh: unsupported host $(uname -s)" >&2
        exit 1
        ;;
esac
if [ -z "$wx_config" ] || [ ! -x "$wx_config" ]; then
    echo "build_otp_wx.sh: wx-config is missing (macOS: brew install wxwidgets; Linux: libwxgtk3.2-dev)" >&2
    exit 1
fi

mkdir -p "$repo/tmp"
build=$(mktemp -d "$repo/tmp/otp-${OTP_VERSION}-wx-build.XXXXXX")
trap 'rm -rf "$build"' EXIT HUP INT TERM
mkdir -p "$build/source"
if [ ! -e "$otp_source/.git" ]; then
    echo "build_otp_wx.sh: OTP submodule missing at $otp_source; run ./tools/otp_sources.sh dev" >&2
    exit 1
fi
git -C "$otp_source" archive HEAD | tar -x -C "$build/source"
cd "$build/source"

./configure \
    --prefix="$prefix" \
    --with-wx-config="$wx_config" \
    "${configure_args[@]}"
make -j"$jobs"
make install

otp_root="$prefix/lib/erlang"
if [ ! -x "$prefix/bin/erl" ] || \
    ! find "$otp_root/lib" -mindepth 3 -maxdepth 3 -path "$otp_root/lib/wx-*/priv/wxe_driver.so" -type f -print -quit | grep -q . || \
    ! find "$otp_root/lib" -mindepth 2 -maxdepth 2 -path "$otp_root/lib/observer-*/ebin" -type d -print -quit | grep -q .; then
    echo "build_otp_wx.sh: installed OTP tree is missing wx or observer: $otp_root" >&2
    exit 1
fi
printf 'Installed wx-enabled OTP %s at %s\n' "$OTP_VERSION" "$otp_root"
