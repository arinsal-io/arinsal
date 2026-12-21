#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/../.."

# OTP reads ERL_AFLAGS before command-line options such as a test's explicit +S.
export ERL_AFLAGS="${ERL_AFLAGS:+$ERL_AFLAGS }+A 1 +SDcpu 1:1 +SDio 1 -kernel inet_dist_use_interface {127,0,0,1}"
export ERL_EPMD_ADDRESS=127.0.0.1
export ARINSAL_CASES=3
unset ERL_FLAGS

timeout 3600 cargo build --locked -p arinsal_erl_main -p arinsal_vm --bin arinsal --bin erl_child_setup
timeout 3600 cargo nextest run -p arinsal_term -p arinsal_pterm --no-fail-fast --test-threads 3
timeout 3600 cargo nextest run -p arinsal_vm --no-fail-fast --test-threads 3 \
    -E 'binary(term) | binary(ets) | binary(maps) | test(/ets|db_|persistent|hash|phash|map|eq|compare|term/)'
