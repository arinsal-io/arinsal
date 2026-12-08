#!/usr/bin/env bash
# Local checks before a commit: unsafe census, fmt, clippy, tests.
set -euo pipefail
cd "$(dirname "$0")/.."

# Ensure .tool-versions erlang pin matches third_party/otp/OTP_VERSION.
./tools/otp_version.sh --check-tool-versions

# About 4 seconds. Fails if any crate exceeds tools/unsafe_census/baseline.json.
python3 tools/unsafe_census/census.py --check

# Every Rust-to-Rust link-time symbol (`extern "Rust"`, and `extern "C"` defined in Rust) and
# its definitions name one checked type alias, with matching safety.
python3 tools/extern_sigcheck.py

cargo fmt --all -- --check
# multiple_unsafe_ops_per_block is warn until those blocks are split.
# -D warnings would promote it, so keep that one lint at warn.
cargo clippy --workspace --all-targets -q -- -D warnings -A clippy::multiple_unsafe_ops_per_block
# One OS process per test: the runtime is process-wide, as in ERTS.
cargo nextest run --workspace
echo "check.sh: OK"
