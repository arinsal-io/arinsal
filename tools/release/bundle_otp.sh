#!/usr/bin/env bash
# Copies an OTP tree without its runtime into <out-prefix>/lib/arinsal/otp. The runtime
# (erts-<vsn>/bin, bin and what is derived from them) comes from install_runtime.sh.
set -euo pipefail

if [ "$#" -ne 2 ]; then
    echo "usage: bundle_otp.sh <otp-root> <out-prefix>" >&2
    exit 2
fi

otp_root=$(cd "$1" 2>/dev/null && pwd -P) || {
    echo "bundle_otp.sh: OTP root is not a directory: $1" >&2
    exit 1
}
prefix=$2
mkdir -p "$prefix"
prefix=$(cd "$prefix" && pwd -P)

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)
eval "$("$repo/tools/otp_version.sh")"

release="$otp_root/releases/${OTP_MAJOR}"
if [ ! -f "$release/OTP_VERSION" ] || [ "$(cat "$release/OTP_VERSION")" != "$OTP_VERSION" ] || \
    [ ! -d "$otp_root/erts-${ERTS_VERSION}/include" ] || [ ! -d "$otp_root/lib/erts-${ERTS_VERSION}/ebin" ]; then
    echo "bundle_otp.sh: expected an installed Erlang/OTP ${OTP_VERSION} tree: $otp_root" >&2
    exit 1
fi
for file in "$release/start_clean.boot" "$release/no_dot_erlang.boot" "$otp_root/releases/RELEASES.src"; do
    if [ ! -f "$file" ]; then
        echo "bundle_otp.sh: required OTP file is missing: $file" >&2
        exit 1
    fi
done

bundle="$prefix/lib/arinsal/otp"
if [ -e "$bundle" ] || [ -L "$bundle" ]; then
    echo "bundle_otp.sh: bundle already exists: $bundle" >&2
    exit 1
fi

mkdir -p "$prefix/lib/arinsal"
staging=$(mktemp -d "$prefix/lib/arinsal/.otp.bundle.XXXXXX")
trap 'rm -rf "$staging"' EXIT HUP INT TERM
# mktemp makes a private directory; an installation may be shared.
chmod 755 "$staging"

mkdir -p "$staging/erts-${ERTS_VERSION}"
cp -R "$otp_root/erts-${ERTS_VERSION}/include" "$staging/erts-${ERTS_VERSION}/"
cp -R "$otp_root/lib" "$otp_root/releases" "$otp_root/usr" "$staging/"

mv "$staging" "$bundle"
echo "Bundled OTP ${OTP_VERSION} at $bundle"
du -sh "$bundle"
