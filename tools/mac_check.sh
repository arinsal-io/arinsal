#!/usr/bin/env bash
# macOS (aarch64-apple-darwin) cross check from the Linux server: zig cc with macOS headers is
# the C compiler (~/.local/zigwrap). Extra cargo arguments are appended.
set -euo pipefail
cd "$(dirname "$0")/.."
. "$HOME/.local/zigwrap/env.sh"
exec cargo clippy --workspace --target aarch64-apple-darwin --all-targets --keep-going "$@" \
    -- -D warnings -A clippy::multiple_unsafe_ops_per_block
