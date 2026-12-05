#!/usr/bin/env bash
set -euo pipefail

if [ "$#" -ne 2 ]; then
    echo "usage: package.sh <target-triple> <version>" >&2
    exit 2
fi

target=$1
version=$2
if [[ "$target" == */* || "$version" == */* || -z "$target" || -z "$version" ]]; then
    echo "package.sh: target and version must be non-empty path-free values" >&2
    exit 2
fi
repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)
cd "$repo"
eval "$("$repo/tools/otp_version.sh")"

# A release version is <OTP version>-<Arinsal revision>; it must name the bundled OTP.
if [[ "$version" != "${OTP_VERSION}-"* ]]; then
    echo "package.sh: version must be ${OTP_VERSION}-<revision>, got $version" >&2
    exit 2
fi

case "$target" in
    aarch64-apple-darwin|aarch64-unknown-linux-gnu|x86_64-unknown-linux-gnu) ;;
    *)
        echo "package.sh: unsupported target: $target (supported: aarch64-apple-darwin, aarch64-unknown-linux-gnu, x86_64-unknown-linux-gnu)" >&2
        exit 1
        ;;
esac

host=$(rustc -vV | sed -n 's/^host: //p')
if [ "$host" != "$target" ]; then
    echo "package.sh: target $target does not match build host $host" >&2
    echo "package.sh: cross-target packaging requires a matching OTP installation and strip tool" >&2
    exit 1
fi

# ARINSAL_WX=1 builds the desktop variant: the OTP root must be built with wx, and the
# archive gets a -wx suffix. The default variant is for servers and needs no wx.
variant=""
wx_args=()
if [ "${ARINSAL_WX:-0}" = "1" ]; then
    variant="-wx"
    wx_args=(--wx)
fi

build_root=${CARGO_TARGET_DIR:-"$repo/target"}
case "$build_root" in
    /*) ;;
    *) build_root="$repo/$build_root" ;;
esac

ARINSAL_RELEASE_VERSION="$version" cargo build --release \
    -p arinsal_vm --bin erl_child_setup \
    -p arinsal_erts_etc --bin arinsal_inet_gethost \
    --target "$target"
helper="$build_root/$target/release/erl_child_setup"
inet_gethost="$build_root/$target/release/arinsal_inet_gethost"
if [ ! -x "$helper" ]; then
    echo "package.sh: erl_child_setup is missing: $helper" >&2
    exit 1
fi
if [ ! -x "$inet_gethost" ]; then
    echo "package.sh: arinsal_inet_gethost is missing: $inet_gethost" >&2
    exit 1
fi

binary="$build_root/$target/release/arinsal"
built_plain_arinsal=0
if [ -n "${ARINSAL_OTP_ROOT:-}" ]; then
    otp_root=$ARINSAL_OTP_ROOT
else
    otp_src="$repo/third_party/otp"
    if [ ! -f "$otp_src/OTP_VERSION" ]; then
        echo "package.sh: third_party/otp is missing; run ./tools/otp_sources.sh build" >&2
        exit 1
    fi
    ARINSAL_RELEASE_VERSION="$version" cargo build --release \
        -p arinsal_erl_main --bin arinsal --target "$target"
    built_plain_arinsal=1
    if [ ! -x "$binary" ]; then
        echo "package.sh: release executable is missing: $binary" >&2
        exit 1
    fi
    otp_root="$build_root/otp-${OTP_VERSION}-${target}${variant}"
    otp_work="$build_root/otp-build-work-${target}${variant}"
    rm -rf "$otp_root" "$otp_work"
    python3 "$repo/tools/release/build_otp.py" \
        --otp-src "$otp_src" \
        --out "$otp_root" \
        --work "$otp_work" \
        --arinsal "$binary" \
        --erl-child-setup "$helper" \
        --inet-gethost "$inet_gethost" \
        "${wx_args[@]}"
    rm -rf "$otp_work"
fi

if [ "$(cat "$otp_root/releases/${OTP_MAJOR}/OTP_VERSION" 2>/dev/null)" != "$OTP_VERSION" ]; then
    echo "package.sh: OTP ${OTP_VERSION} is required at $otp_root (set ARINSAL_OTP_ROOT)" >&2
    exit 1
fi

if [ "${ARINSAL_WX:-0}" = "1" ]; then
    if ! find "$otp_root/lib" -mindepth 3 -maxdepth 3 -path "$otp_root/lib/wx-*/priv/wxe_driver.so" -type f -print -quit | grep -q . || \
        ! find "$otp_root/lib" -mindepth 1 -maxdepth 1 -type d -name 'observer-*' -print -quit | grep -q .; then
        echo "package.sh: ARINSAL_WX=1 needs a wx-enabled OTP ${OTP_VERSION} at $otp_root (tools/release/build_otp_wx.sh)" >&2
        exit 1
    fi
fi

if [ "${ARINSAL_PGO:-1}" = "0" ]; then
    if [ "$built_plain_arinsal" -eq 0 ]; then
        ARINSAL_RELEASE_VERSION="$version" cargo build --release \
            -p arinsal_erl_main --bin arinsal --target "$target"
    fi
else
    ARINSAL_RELEASE_VERSION="$version" ARINSAL_OTP_ROOT="$otp_root" \
        "$repo/tools/release/build_pgo.sh" --target "$target"
fi
if [ ! -x "$binary" ]; then
    echo "package.sh: release executable is missing: $binary" >&2
    exit 1
fi

dist="$repo/dist"
mkdir -p "$dist"
stage=$(mktemp -d "${TMPDIR:-/tmp}/arinsal-package.XXXXXX")
trap 'rm -rf "$stage"' EXIT HUP INT TERM
prefix="$stage/prefix"
mkdir -p "$prefix/bin"
cp "$binary" "$prefix/bin/arinsal"
cp "$helper" "$prefix/bin/erl_child_setup"

"$repo/tools/release/bundle_otp.sh" "$otp_root" "$prefix"
bundle="$prefix/lib/arinsal/otp"
if [ -z "$variant" ]; then
    # The server variant has no wx driver, as an OTP built without wx.
    rm -rf "$bundle"/lib/wx-*/priv
fi
unstripped_binary_bytes=$(wc -c < "$prefix/bin/arinsal" | tr -d '[:space:]')

sed -e "s/@ERTS_VERSION@/${ERTS_VERSION}/g" -e "s/@OTP_MAJOR@/${OTP_MAJOR}/g" <<'EOF' > "$prefix/bin/erl"
#!/bin/sh
set -eu
self=$0
while [ -L "$self" ]; do
    dir=$(CDPATH='' cd -P "$(dirname "$self")" && pwd)
    link=$(readlink "$self")
    case "$link" in
        /*) self=$link ;;
        *) self=$dir/$link ;;
    esac
done
bin=$(CDPATH='' cd -P "$(dirname "$self")" && pwd)
root=$(CDPATH='' cd -P "$bin/../lib/arinsal/otp" && pwd)
ERL_ROOTDIR=$root
ROOTDIR=$root
BINDIR=$root/erts-@ERTS_VERSION@/bin
export ERL_ROOTDIR ROOTDIR BINDIR
exec "$bin/arinsal" "$@"
EOF

sed -e "s/@ERTS_VERSION@/${ERTS_VERSION}/g" -e "s/@OTP_MAJOR@/${OTP_MAJOR}/g" <<'EOF' > "$prefix/bin/erlc"
#!/bin/sh
set -eu
self=$0
while [ -L "$self" ]; do
    dir=$(CDPATH='' cd -P "$(dirname "$self")" && pwd)
    link=$(readlink "$self")
    case "$link" in
        /*) self=$link ;;
        *) self=$dir/$link ;;
    esac
done
bin=$(CDPATH='' cd -P "$(dirname "$self")" && pwd)
root=$(CDPATH='' cd -P "$bin/../lib/arinsal/otp" && pwd)
ERL_ROOTDIR=$root
ROOTDIR=$root
BINDIR=$root/erts-@ERTS_VERSION@/bin
export ERL_ROOTDIR ROOTDIR BINDIR
exec "$bin/arinsal" -noinput -noshell -mode minimal \
    -boot "$root/releases/@OTP_MAJOR@/no_dot_erlang" \
    -s erl_compile compile_cmdline -extra "$@"
EOF

sed -e "s/@ERTS_VERSION@/${ERTS_VERSION}/g" -e "s/@OTP_MAJOR@/${OTP_MAJOR}/g" <<'EOF' > "$prefix/bin/escript"
#!/bin/sh
set -eu
self=$0
while [ -L "$self" ]; do
    dir=$(CDPATH='' cd -P "$(dirname "$self")" && pwd)
    link=$(readlink "$self")
    case "$link" in
        /*) self=$link ;;
        *) self=$dir/$link ;;
    esac
done
bin=$(CDPATH='' cd -P "$(dirname "$self")" && pwd)
root=$(CDPATH='' cd -P "$bin/../lib/arinsal/otp" && pwd)
ERL_ROOTDIR=$root
ROOTDIR=$root
BINDIR=$root/erts-@ERTS_VERSION@/bin
export ERL_ROOTDIR ROOTDIR BINDIR
exec "$bin/arinsal" +B -noshell -boot "$root/releases/@OTP_MAJOR@/no_dot_erlang" \
    -run escript start -extra "$@"
EOF
chmod 755 "$prefix/bin/erl" "$prefix/bin/erlc" "$prefix/bin/escript"

# erlexec puts both bundled directories ahead of the caller's PATH. These
# relocatable entry points keep nested OTP tools from resolving a system erl.
bundle="$prefix/lib/arinsal/otp"
mkdir -p "$bundle/bin" "$bundle/erts-${ERTS_VERSION}/bin"
for tool in erl erlc escript; do
    ln -s "../../../../bin/$tool" "$bundle/bin/$tool"
    ln -s "../../../../../bin/$tool" "$bundle/erts-${ERTS_VERSION}/bin/$tool"
done
ln -s "../../../../../bin/erl_child_setup" "$bundle/erts-${ERTS_VERSION}/bin/erl_child_setup"

case "$(uname -s)" in
    Darwin)
        dsymutil "$prefix/bin/arinsal" -o "$stage/arinsal.dSYM"
        debug_item="$stage/arinsal.dSYM"
        strip -S "$prefix/bin/arinsal"
        ;;
    Linux)
        objcopy --only-keep-debug "$prefix/bin/arinsal" "$stage/arinsal.debug"
        debug_item="$stage/arinsal.debug"
        strip --strip-debug "$prefix/bin/arinsal"
        ;;
    *)
        echo "package.sh: unsupported packaging host: $(uname -s)" >&2
        exit 1
        ;;
esac
stripped_binary_bytes=$(wc -c < "$prefix/bin/arinsal" | tr -d '[:space:]')

cp "$repo/LICENSE" "$repo/NOTICE" "$prefix/"
(cd "$prefix" && find bin lib LICENSE NOTICE -type f -print | LC_ALL=C sort | while IFS= read -r file; do
    case "$(uname -s)" in
        Darwin) shasum -a 256 "$file" ;;
        Linux) sha256sum "$file" ;;
    esac
done > SHA256SUMS)

archive="arinsal-${version}-${target}${variant}.tar.gz"
debug_archive="arinsal-${version}-${target}${variant}.debug.tar.gz"
tar -czf "$dist/$archive" -C "$prefix" bin lib LICENSE NOTICE SHA256SUMS
tar -czf "$dist/$debug_archive" -C "$stage" "${debug_item##*/}"
(
    cd "$dist"
    case "$(uname -s)" in
        Darwin) shasum -a 256 "$archive" > "$archive.sha256" ;;
        Linux) sha256sum "$archive" > "$archive.sha256" ;;
    esac
)

bin_size=$(du -sh "$prefix/bin" | awk '{print $1}')
otp_size=$(du -sh "$prefix/lib/arinsal/otp/lib" | awk '{print $1}')
tarball_size=$(du -sh "$dist/$archive" | awk '{print $1}')
debug_size=$(du -sh "$dist/$debug_archive" | awk '{print $1}')
printf 'Package: %s\n' "$dist/$archive"
printf 'Checksum: %s\n' "$dist/$archive.sha256"
printf 'Debug symbols: %s\n' "$dist/$debug_archive"
printf 'Binary bytes: unstripped=%s stripped=%s removed=%s\n' \
    "$unstripped_binary_bytes" "$stripped_binary_bytes" \
    "$((unstripped_binary_bytes - stripped_binary_bytes))"
printf 'Sizes: bin=%s OTP-libraries=%s tarball=%s debug-archive=%s\n' \
    "$bin_size" "$otp_size" "$tarball_size" "$debug_size"
