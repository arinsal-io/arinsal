# Debugging

Set `ARINSAL_GC_STRESS=1` to force a minor collection on every process heap reservation.

## AddressSanitizer

`tools/asan.sh` builds and runs Arinsal with AddressSanitizer. It does not
change `rust-toolchain.toml` (Rust 1.98.1). The script selects
`nightly-2026-09-24`, installing that toolchain and `rust-src` with rustup
when they are missing, then builds the standard library with the sanitizer.

```
export RUSTFLAGS="-Zsanitizer=address"
export ASAN_OPTIONS=detect_leaks=0:abort_on_error=1
```

Leak detection is off: the runtime keeps process-lifetime threads, and this
script is for memory errors. Artifacts go to `target/asan/<host>/` so a
sanitizer build does not share `target/debug` with the stable toolchain.
`ARINSAL_VALIDATE=1` is set for the run.

```
tools/asan.sh boot
tools/asan.sh test -p arinsal-term
tools/asan.sh test -p arinsal-vm --lib
```

`boot` builds `arinsal-cli` and runs

```
arinsal -noshell -eval 'io:format("ok~n"), halt().'
```

twenty times. A hung run is aborted after 120 seconds. `test` forwards the
remaining arguments to `cargo test` and passes `--features validate-terms`.
The package under test must define that feature (`arinsal-term`, `arinsal-vm`).

## Term validation

Feature `validate-terms` on `arinsal-term` and `arinsal-vm` checks every boxed
or list pointer loaded by `Process::read` or `ProcessHeap::stack_get`. The
pointer must fall in that process's young allocation, old allocation, a live
heap fragment, a sealed shared region, a live `VecHeap` (module literals,
persistent terms, the process dictionary), or an empty-tuple static. After
each collection the same check runs on every rewritten root and the live
stack.

On failure the process panics with the term word, the current `M:F/A` and
opcode, and the young, old, and fragment ranges. The interpreter publishes
that `M:F/A opcode` text once per instruction while validation is active.

The feature is off by default. `cargo build --release` does not compile the
checks. Debug builds leave them compiled and enable them when
`ARINSAL_VALIDATE=1`. `tools/asan.sh` enables the feature for `test` and sets
`ARINSAL_VALIDATE=1`, so `boot` (a dev-profile CLI, which has debug
assertions) runs the same checks.

## Miri

`tools/miri.sh` runs Miri on the term suites that can execute under it. It
does not change `rust-toolchain.toml`. It uses the `nightly` toolchain's
`miri` component and writes artifacts to `target/miri/` so they do not share
`target/debug` with Rust 1.98.1. Each `cargo +nightly miri` invocation is
bounded with `timeout` (GNU coreutils).

Run it before merging changes to `crates/term`, the garbage collector, or
any other unsafe core. A run that skips the `gc` suite does not meet that
bar. The script is not part of `tools/check.sh`.

```
tools/miri.sh
tools/miri.sh gc
```

With no arguments the script prepares the Miri sysroot (600 second timeout),
then runs:

- `arinsal-term --test gc` (240 seconds). This is the mandatory pre-merge
  suite for term, GC, and unsafe-core changes.
- `arinsal-term --test core` (420 seconds). Run it when copy or conversion
  paths change. A cold run measured about 232 seconds and nearly hit a 240
  second cap, so the script uses 420.
- `arinsal-term --test region` and `arinsal-term --test hamt` (240 seconds
  each). Their live `erl` comparisons are `cfg`'d out under Miri.

The script prints a skip line, and does not fail, for work Miri cannot run:

- `arinsal-vm` and `arinsal-jit`: executable memory, sockets, and interpreter
  foreign calls.
- `arinsal-nif`, `arinsal-nif-file`, `arinsal-nif-socket`, `arinsal-nif-tty`,
  `arinsal-nif-zlib`, and `arinsal-re`: C ABI.
- RefErl and live `erl` differentials: Miri does not host an Erlang node.
- `arinsal-term --test term_ops`: spawns `erl` and is not `cfg`-gated off
  under Miri.

Miri warns on integer-to-pointer casts and can miss provenance bugs in those
casts. If `timeout` or the nightly `miri` component is missing, the script
exits non-zero and prints the install step. That skip is not a pass.
