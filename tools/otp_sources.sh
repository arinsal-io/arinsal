#!/usr/bin/env bash
# Manage the third_party/otp git submodule checkout mode.
#
# Modes:
#   build  Minimal shallow sparse checkout for building Arinsal and packaging
#          OTP libraries: lib/ (without test suites), bootstrap/, make/, and
#          the exact erts/ headers, specs, preloaded modules, and start scripts
#          read by the build. No erts C emulator sources.
#   dev    Full shallow checkout of third_party/otp, including erts C sources
#          (porting reference) and OTP test suites (lib/*/test, erts/emulator/test).
set -euo pipefail

usage() {
    cat >&2 <<'EOF'
usage: tools/otp_sources.sh <build|dev>

  build  Shallow sparse checkout for building Arinsal (no erts C sources, no OTP tests)
  dev    Full shallow checkout for development (includes erts C sources and OTP tests)
EOF
}

if [ "$#" -ne 1 ]; then
    usage
    exit 2
fi

mode=$1
case "$mode" in
    build|dev) ;;
    -h|--help)
        usage
        exit 0
        ;;
    *)
        echo "otp_sources.sh: unknown mode: $mode" >&2
        usage
        exit 2
        ;;
esac

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
otp_dir="$repo/third_party/otp"

expected_sha=$(git -C "$repo" ls-tree HEAD third_party/otp | awk '{print $3}')
if [ -z "$expected_sha" ]; then
    echo "otp_sources.sh: third_party/otp submodule is not recorded in HEAD" >&2
    exit 1
fi

need_update=1
if [ -e "$otp_dir/.git" ]; then
    current_sha=$(git -C "$otp_dir" rev-parse HEAD 2>/dev/null || true)
    if [ "$current_sha" = "$expected_sha" ]; then
        need_update=0
    fi
fi

if [ "$need_update" -eq 1 ]; then
    git -C "$repo" submodule update --init --depth 1 third_party/otp
fi

if [ "$mode" = "build" ]; then
    git -C "$otp_dir" sparse-checkout init --no-cone
    git -C "$otp_dir" sparse-checkout set --no-cone \
        '/OTP_VERSION' \
        '/LICENSE.txt' \
        '/bootstrap/' \
        '/make/' \
        '/lib/' \
        '!/lib/*/test/' \
        '/erts/vsn.mk' \
        '/erts/epmd/epmd.mk' \
        '/erts/preloaded/' \
        '/erts/start_scripts/' \
        '/erts/emulator/beam/bif.tab' \
        '/erts/emulator/beam/erl_nif.h' \
        '/erts/emulator/beam/erl_nif_api_funcs.h' \
        '/erts/emulator/beam/erl_drv_nif.h' \
        '/erts/emulator/beam/erl_driver.h' \
        '/erts/emulator/internal_doc/erl_ext_dist.txt' \
        '/erts/emulator/sys/unix/driver_int.h' \
        '/erts/include/erl_int_sizes_config.h.in' \
        '/erts/include/erl_fixed_size_int_types.h'
    echo "third_party/otp: checked out in build mode (sparse, no erts C sources or tests)"
else
    git -C "$otp_dir" sparse-checkout disable
    echo "third_party/otp: checked out in dev mode (full OTP tree including erts sources and tests)"
fi
