#!/usr/bin/env bash
# Port of erts/emulator/Makefile.in:930-948 (PGO generate -> train -> merge -> use), OTP-29.1.1.
# Builds a PGO-optimized `arinsal` release binary for parity benchmarking and shipping.
# Agent gate builds keep using plain `cargo build --release` without PGO.
set -euo pipefail

usage() {
    cat >&2 <<'EOF'
usage: build_pgo.sh [--target <triple>] [--out <path>] [--workload <path.erl>] [--keep-profdata <path>]

Builds a PGO-optimized release `arinsal` binary on the host architecture:
  1. Build instrumented binary with -C profile-generate
  2. Train on the parity workload (or prims_bench fallback), then on pgo_net.erl: clients, a
     server and a store on loopback sockets
  3. Merge raw profiles with rustup's llvm-profdata (llvm-tools component) and leave out the
     functions the training did not use: they compile as in a build without a profile
  4. Rebuild `arinsal` with -C profile-use

Environment:
  ARINSAL_OTP_ROOT   OTP root for erlc and training run (default: queried from `erl`)
  CARGO_TARGET_DIR   Cargo target directory (default: <repo>/target)
  RUSTFLAGS          Extra flags preserved for target builds (e.g. --remap-path-prefix=...)
EOF
}

target=""
out_path=""
workload=""
keep_profdata=""

while [ "$#" -gt 0 ]; do
    case "$1" in
        --target)
            [ "$#" -ge 2 ] || { usage; exit 2; }
            target=$2
            shift 2
            ;;
        --out)
            [ "$#" -ge 2 ] || { usage; exit 2; }
            out_path=$2
            shift 2
            ;;
        --workload)
            [ "$#" -ge 2 ] || { usage; exit 2; }
            workload=$2
            shift 2
            ;;
        --keep-profdata)
            [ "$#" -ge 2 ] || { usage; exit 2; }
            keep_profdata=$2
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "build_pgo.sh: unknown argument: $1" >&2
            usage
            exit 2
            ;;
    esac
done

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)
eval "$("$repo/tools/otp_version.sh")"
host=$(rustc -vV | sed -n 's/^host: //p')
if [ -z "$target" ]; then
    target=$host
fi

# As in erts/configure.ac:729-734, PGO requires executing the instrumented binary on the host.
if [ "$target" != "$host" ]; then
    echo "build_pgo.sh: cannot run PGO when cross-compiling (host=$host, target=$target)" >&2
    exit 1
fi

sysroot=$(rustc --print sysroot)
llvm_profdata="$sysroot/lib/rustlib/$host/bin/llvm-profdata"
if [ ! -x "$llvm_profdata" ]; then
    echo "build_pgo.sh: llvm-profdata not found at $llvm_profdata" >&2
    echo "build_pgo.sh: install it with: rustup component add llvm-tools" >&2
    exit 1
fi

otp_root=${ARINSAL_OTP_ROOT:-}
if [ -z "$otp_root" ]; then
    otp_root=$(erl -noshell -eval 'io:format("~s", [code:root_dir()]), halt().')
fi
erlc_bin="$otp_root/bin/erlc"
if [ ! -x "$erlc_bin" ]; then
    erlc_bin=$(command -v erlc)
fi

if [ -z "$workload" ]; then
    common_git=$(git -C "$repo" rev-parse --git-common-dir 2>/dev/null || true)
    if [ -n "$common_git" ]; then
        case "$common_git" in
            /*) common_repo=$(cd "$common_git/.." && pwd -P) ;;
            *)  common_repo=$(cd "$repo/$common_git/.." && pwd -P) ;;
        esac
    else
        common_repo=""
    fi

    if [ -f "$repo/tools/bench/parity/parity.erl" ]; then
        workload="$repo/tools/bench/parity/parity.erl"
    elif [ -n "$common_repo" ] && [ -f "$common_repo/tools/bench/parity/parity.erl" ]; then
        workload="$common_repo/tools/bench/parity/parity.erl"
    elif [ -f "$repo/tools/bench/prims/prims_bench.erl" ]; then
        workload="$repo/tools/bench/prims/prims_bench.erl"
    else
        echo "build_pgo.sh: no PGO training workload found; pass --workload <path.erl>" >&2
        exit 1
    fi
fi

if [ ! -f "$workload" ]; then
    echo "build_pgo.sh: workload not found: $workload" >&2
    exit 1
fi

build_root=${CARGO_TARGET_DIR:-"$repo/target"}
case "$build_root" in
    /*) ;;
    *) build_root="$repo/$build_root" ;;
esac
mkdir -p "$build_root"

pgo_work=$(mktemp -d "$build_root/pgo-work.XXXXXX")
trap 'rm -rf "$pgo_work"' EXIT HUP INT TERM
mkdir -p "$pgo_work/raw" "$pgo_work/ebin"

target_env=$(printf '%s' "$target" | tr 'a-z-' 'A-Z_')
target_rustflags_var="CARGO_TARGET_${target_env}_RUSTFLAGS"
base_rustflags=${RUSTFLAGS:-}
if [ -n "${!target_rustflags_var:-}" ]; then
    base_rustflags="${!target_rustflags_var}${base_rustflags:+ $base_rustflags}"
fi
# The runtime is a position-independent executable, not a shared library: nothing can take the place of its
# functions. Without this rustc calls an exported function of another crate (`eq`, `erts_cmp_compound`)
# through the global offset table. For the target only: proc macros are shared libraries.
base_rustflags="${base_rustflags:+$base_rustflags }-C relocation-model=pie"

cd "$repo"

echo "build_pgo.sh: [1/4] building instrumented binary (target=$target)"
(
    unset RUSTFLAGS
    export "$target_rustflags_var=${base_rustflags:+$base_rustflags }-C profile-generate=$pgo_work/raw"
    cargo build -q --release --target "$target" -p arinsal_erl_main --bin arinsal
)

inst_bin="$build_root/$target/release/arinsal"
if [ ! -x "$inst_bin" ]; then
    echo "build_pgo.sh: instrumented binary missing: $inst_bin" >&2
    exit 1
fi

echo "build_pgo.sh: [2/4] training on $workload"
"$erlc_bin" -o "$pgo_work/ebin" "$workload"
module=$(basename "$workload" .erl)
case "$module" in
    parity)
        train_args=(-run parity run 1)
        ;;
    prims_bench)
        train_args=(-eval 'prims_bench:run(arinsal, 1, 0), halt().')
        ;;
    *)
        echo "build_pgo.sh: unsupported training module '$module' (expected parity or prims_bench)" >&2
        exit 1
        ;;
esac

train() {
    LLVM_PROFILE_FILE="$pgo_work/raw/arinsal_%p_%m.profraw" \
    ARINSAL_OTP_ROOT="$otp_root" \
    ERL_ROOTDIR="$otp_root" \
    ROOTDIR="$otp_root" \
    BINDIR="$otp_root/erts-${ERTS_VERSION}/bin" \
        "$inst_bin" "$@" -noshell -pa "$pgo_work/ebin"
}
# +stbt: macOS has no thread affinity, and +sbt ends the node there.
train +S 8 +stbt db "${train_args[@]}" > "$pgo_work/train.log"

echo "build_pgo.sh: [2/4] training on pgo_net"
"$erlc_bin" -o "$pgo_work/ebin" "$repo/tools/release/pgo_net.erl"
train +S 4 -run pgo_net run 5000

shopt -s nullglob
raw_files=("$pgo_work/raw"/*.profraw)
shopt -u nullglob
if [ "${#raw_files[@]}" -eq 0 ]; then
    echo "build_pgo.sh: no .profraw files produced during training" >&2
    exit 1
fi

echo "build_pgo.sh: [3/4] merging ${#raw_files[@]} raw profile(s) with llvm-profdata"
"$llvm_profdata" merge -o "$pgo_work/all.profdata" "${raw_files[@]}"

# A function whose counts are all at or below the cold threshold would be optimised for size,
# called where it is inlined otherwise, and placed far away. The training calls a quarter of the
# BIFs, so not called there does not mean rare in a program. Without a record a function is
# compiled as usual (-fprofile-partial-training of GCC).
cold=$("$llvm_profdata" show --detailed-summary "$pgo_work/all.profdata" |
    sed -n 's/.*count >= \([0-9]*\) account for 99.9999%.*/\1/p')
if [ -z "$cold" ]; then
    echo "build_pgo.sh: no cold threshold in the profile summary" >&2
    exit 1
fi
"$llvm_profdata" merge -text -o "$pgo_work/all.proftext" "$pgo_work/all.profdata"
awk -v cold="$cold" '
    BEGIN { RS = ""; ORS = "\n\n" }
    NR == 1 {
        # The header lines of the file precede the first record.
        while (match($0, /^[:#][^\n]*\n/)) {
            printf "%s", substr($0, 1, RLENGTH)
            $0 = substr($0, RLENGTH + 1)
        }
    }
    {
        n = split($0, line, "\n"); max = -1
        for (i = 1; i <= n; i++) {
            if (line[i] == "# Counter Values:") max = 0
            else if (max >= 0 && line[i] !~ /^[0-9]+$/) break
            else if (max >= 0 && line[i] + 0 > max) max = line[i] + 0
        }
        if (max < 0 || max > cold) { print; kept++ }
    }
    END { printf "build_pgo.sh: kept the profile of %d of %d functions\n", kept, NR > "/dev/stderr" }
' "$pgo_work/all.proftext" > "$pgo_work/kept.proftext"
merged="$pgo_work/merged.profdata"
"$llvm_profdata" merge -o "$merged" "$pgo_work/kept.proftext"
if [ -n "$keep_profdata" ]; then
    cp "$merged" "$keep_profdata"
fi

echo "build_pgo.sh: [4/4] building PGO-optimized release binary"
(
    unset RUSTFLAGS
    export "$target_rustflags_var=${base_rustflags:+$base_rustflags }-C profile-use=$merged"
    cargo build -q --release --target "$target" -p arinsal_erl_main --bin arinsal
)

final_bin="$build_root/$target/release/arinsal"
if [ -n "$out_path" ]; then
    mkdir -p "$(dirname "$out_path")"
    cp "$final_bin" "${out_path}.new" && mv "${out_path}.new" "$out_path"
    echo "build_pgo.sh: wrote $out_path"
else
    echo "build_pgo.sh: built $final_bin"
fi
