#!/usr/bin/env bash
# Read OTP_VERSION, ERTS VSN, and OTP major release from the third_party/otp submodule.
# Single source of truth for build scripts, release tooling, and CI checks.
set -euo pipefail

usage() {
    cat >&2 <<'EOF'
usage: tools/otp_version.sh [--env|--otp|--erts|--major|--check-tool-versions]

  (default) / --env      Print shell assignments: OTP_VERSION, ERTS_VERSION, OTP_MAJOR
  --otp                  Print the OTP version from third_party/otp/OTP_VERSION
  --erts                 Print the ERTS version from third_party/otp/erts/vsn.mk
  --major                Print the OTP major release (first component of OTP_VERSION)
  --check-tool-versions  Fail if .tool-versions erlang pin != third_party/otp/OTP_VERSION
EOF
}

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
otp_src="$repo/third_party/otp"
otp_version_file="$otp_src/OTP_VERSION"
erts_vsn_file="$otp_src/erts/vsn.mk"

if [ ! -f "$otp_version_file" ] || [ ! -f "$erts_vsn_file" ]; then
    echo "otp_version.sh: third_party/otp version files missing; run ./tools/otp_sources.sh build" >&2
    exit 1
fi

otp_version=$(tr -d '[:space:]' < "$otp_version_file")
erts_version=$(awk -F '=' '/^[[:space:]]*VSN[[:space:]]*=/ { gsub(/[[:space:]]/, "", $2); print $2; exit }' "$erts_vsn_file")
otp_major=${otp_version%%.*}

for pair in "OTP_VERSION:$otp_version" "ERTS_VERSION:$erts_version" "OTP_MAJOR:$otp_major"; do
    key=${pair%%:*}
    val=${pair#*:}
    if [[ ! "$val" =~ ^[0-9]+(\.[0-9]+)*$ ]]; then
        echo "otp_version.sh: invalid $key value '$val' from $otp_src" >&2
        exit 1
    fi
done

mode=${1:---env}
if [ "$#" -gt 1 ]; then
    usage
    exit 2
fi

case "$mode" in
    --env|env)
        printf 'OTP_VERSION=%s\nERTS_VERSION=%s\nOTP_MAJOR=%s\n' \
            "$otp_version" "$erts_version" "$otp_major"
        ;;
    --otp|otp)
        printf '%s\n' "$otp_version"
        ;;
    --erts|erts)
        printf '%s\n' "$erts_version"
        ;;
    --major|major)
        printf '%s\n' "$otp_major"
        ;;
    --check-tool-versions)
        tv_file="$repo/.tool-versions"
        if [ ! -f "$tv_file" ]; then
            echo "otp_version.sh: $tv_file is missing" >&2
            exit 1
        fi
        tv_erlang=$(awk '$1 == "erlang" { print $2; exit }' "$tv_file")
        if [ "$tv_erlang" != "$otp_version" ]; then
            echo "otp_version.sh: .tool-versions erlang '$tv_erlang' != third_party/otp/OTP_VERSION '$otp_version'" >&2
            exit 1
        fi
        ;;
    -h|--help)
        usage
        exit 0
        ;;
    *)
        echo "otp_version.sh: unknown option: $mode" >&2
        usage
        exit 2
        ;;
esac
