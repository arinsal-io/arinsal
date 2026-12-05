# Development setup and testing

## Requirements

| Tool | Version | Used for |
|---|---|---|
| Rust | from `rust-toolchain.toml` (installed by `rustup` on first use) | building |
| C compiler | Xcode Command Line Tools on macOS, GCC or Clang on Linux | bundled C libraries (zlib, PCRE, erl_interface) |
| Erlang/OTP | 29.1.1 | build scripts and reference results in tests |
| Elixir | 1.20.4-otp-29 | Elixir tests |
| cargo-nextest | latest | running tests |

With [asdf](https://asdf-vm.com), `asdf install` in the repository root installs
the Erlang and Elixir versions from `.tool-versions`.

```sh
cargo install cargo-nextest --locked
```

## Checks

`tools/check.sh` runs all checks that a change must pass:

```sh
tools/check.sh
```

The individual steps are:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings -A clippy::multiple_unsafe_ops_per_block
cargo nextest run --workspace
```

## Tests

Run tests with `cargo nextest`, not `cargo test`. The runtime is global to an
operating system process, as in ERTS, so every test needs a process of its own,
and nextest gives each test one.

```sh
cargo nextest run -p arinsal_vm                          # one crate
cargo nextest run -p arinsal_vm -E 'test(/ets|maps/)'    # tests whose names match
cargo nextest run --workspace                            # everything
```

Many tests run the same code on Arinsal and on Erlang/OTP 29.1.1 and compare
the results, so `erl` 29.1.1 must be on `PATH`.

Tests that open sockets use only the loopback interface (`127.0.0.1`, `::1`).

## Erlang/OTP test suites

Cases from the Erlang/OTP test suites run on Arinsal with
`tools/otp_suites/run.sh`. Run single cases or groups rather than whole suites:

```sh
tools/otp_suites/run.sh lists_SUITE --case sort_1
tools/otp_suites/run.sh <suite> --group <group>
```
