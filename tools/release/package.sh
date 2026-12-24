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

export ARINSAL_RELEASE_VERSION="$version"
programs="$build_root/$target/release"
binary="$programs/arinsal"
# The programs of the runtime (erts/etc and erts/emulator in OTP).
cargo build --release --target "$target" \
    -p arinsal_erl_main --bin arinsal \
    -p arinsal_vm --bin erl_child_setup \
    -p arinsal_erts_etc --bins

if [ -n "${ARINSAL_OTP_ROOT:-}" ]; then
    otp_root=$ARINSAL_OTP_ROOT
else
    otp_src="$repo/third_party/otp"
    if [ ! -f "$otp_src/erts/etc/unix/Install.src" ]; then
        echo "package.sh: third_party/otp has no erts sources; run ./tools/otp_sources.sh dev" >&2
        exit 1
    fi
    otp_root="$build_root/otp-${OTP_VERSION}-${target}${variant}"
    otp_work="$build_root/otp-build-work-${target}${variant}"
    rm -rf "$otp_root" "$otp_work"
    # bash 3.2 (macOS) takes the expansion of an empty array for an unset variable.
    python3 "$repo/tools/release/build_otp.py" \
        --otp-src "$otp_src" \
        --out "$otp_root" \
        --work "$otp_work" \
        --arinsal "$binary" \
        --erl-child-setup "$programs/erl_child_setup" \
        ${wx_args[@]+"${wx_args[@]}"}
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

if [ "${ARINSAL_PGO:-1}" != "0" ]; then
    ARINSAL_OTP_ROOT="$otp_root" "$repo/tools/release/build_pgo.sh" --target "$target"
fi

dist="$repo/dist"
mkdir -p "$dist"
stage=$(mktemp -d "$build_root/package.XXXXXX")
trap 'rm -rf "$stage"' EXIT HUP INT TERM
prefix="$stage/prefix"
bundle="$prefix/lib/arinsal/otp"
mkdir -p "$prefix/bin" "$stage/programs"

"$repo/tools/release/bundle_otp.sh" "$otp_root" "$prefix"
if [ -z "$variant" ]; then
    # The server variant has no wx driver, as an OTP built without wx.
    rm -rf "$bundle"/lib/wx-*/priv
fi

for program in arinsal erl_child_setup; do
    cp "$programs/$program" "$stage/programs/"
done
for source in "$repo"/crates/erts_etc/src/bin/*.rs; do
    program="arinsal_$(basename "$source" .rs)"
    cp "$programs/$program" "$stage/programs/"
done

# strip_debug <file>...: an arm64 Mac kills a program whose signature does not match, and strip
# changes the file after the linker signed it.
case "$(uname -s)" in
    Darwin)
        dsymutil "$stage/programs/arinsal" -o "$stage/arinsal.dSYM"
        debug_item="$stage/arinsal.dSYM"
        strip_debug() {
            strip -S "$@"
        }
        sign() {
            codesign --force --sign - "$@"
        }
        ;;
    Linux)
        objcopy --only-keep-debug "$stage/programs/arinsal" "$stage/arinsal.debug"
        debug_item="$stage/arinsal.debug"
        strip_debug() {
            strip --strip-debug "$@"
        }
        sign() {
            :
        }
        ;;
    *)
        echo "package.sh: unsupported packaging host: $(uname -s)" >&2
        exit 1
        ;;
esac
unstripped_binary_bytes=$(wc -c < "$stage/programs/arinsal" | tr -d '[:space:]')
strip_debug "$stage"/programs/*
sign "$stage"/programs/*
stripped_binary_bytes=$(wc -c < "$stage/programs/arinsal" | tr -d '[:space:]')
# Libraries of the applications, and the port programs of os_mon.
for file in "$bundle"/lib/*/priv/lib/*.so "$bundle"/lib/wx-*/priv/*.so \
    "$bundle"/lib/os_mon-*/priv/bin/*; do
    if [ -f "$file" ]; then
        strip_debug "$file"
        sign "$file"
    fi
done
for file in "$bundle"/lib/*/lib/*.a "$bundle"/usr/lib/*.a; do
    if [ -f "$file" ]; then
        strip_debug "$file"
    fi
done

"$repo/tools/release/install_runtime.sh" "$stage/programs" "$bundle"

# As `make install` does with --bindir: links to the programs of the OTP root.
for program in "$bundle"/bin/*; do
    if [ -x "$program" ]; then
        name=${program##*/}
        ln -s "../lib/arinsal/otp/bin/$name" "$prefix/bin/$name"
    fi
done
# `arinsal` is a second name of `erl`: `arinsal --version` prints the release.
ln -s ../lib/arinsal/otp/bin/erl "$prefix/bin/arinsal"

cp "$repo/LICENSE" "$repo/NOTICE" "$prefix/"
sha256() {
    case "$(uname -s)" in
        Darwin) shasum -a 256 "$@" ;;
        Linux) sha256sum "$@" ;;
    esac
}
(
    cd "$prefix"
    find bin lib LICENSE NOTICE -type f -print | LC_ALL=C sort | while IFS= read -r file; do
        sha256 "$file"
    done > SHA256SUMS
)

archive="arinsal-${version}-${target}${variant}.tar.gz"
debug_archive="arinsal-${version}-${target}${variant}.debug.tar.gz"
tar -czf "$dist/$archive" -C "$prefix" bin lib LICENSE NOTICE SHA256SUMS
tar -czf "$dist/$debug_archive" -C "$stage" "${debug_item##*/}"
(
    cd "$dist"
    sha256 "$archive" > "$archive.sha256"
)

bin_size=$(du -sh "$bundle/erts-${ERTS_VERSION}/bin" | awk '{print $1}')
otp_size=$(du -sh "$bundle/lib" | awk '{print $1}')
tarball_size=$(du -sh "$dist/$archive" | awk '{print $1}')
debug_size=$(du -sh "$dist/$debug_archive" | awk '{print $1}')
printf 'Package: %s\n' "$dist/$archive"
printf 'Checksum: %s\n' "$dist/$archive.sha256"
printf 'Debug symbols: %s\n' "$dist/$debug_archive"
printf 'Binary bytes: unstripped=%s stripped=%s removed=%s\n' \
    "$unstripped_binary_bytes" "$stripped_binary_bytes" \
    "$((unstripped_binary_bytes - stripped_binary_bytes))"
printf 'Sizes: erts-bin=%s OTP-libraries=%s tarball=%s debug-archive=%s\n' \
    "$bin_size" "$otp_size" "$tarball_size" "$debug_size"
