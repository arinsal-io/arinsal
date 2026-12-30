# Development setup and testing

## Requirements

| Tool | Version | Used for |
|---|---|---|
| Rust | from `rust-toolchain.toml` (installed by `rustup` on first use) | building |
| C compiler | Xcode Command Line Tools on macOS, GCC or Clang on Linux | bundled C libraries (zlib, PCRE, erl_interface) |
| Erlang/OTP | the `erlang` version in `.tool-versions` | reference results in differential tests (not required to build) |
| Elixir | the `elixir` version in `.tool-versions` | Elixir tests |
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

Many tests run the same code on Arinsal and on the Erlang/OTP release Arinsal
targets, and compare the results, so that release's `erl` (the `erlang`
version in `.tool-versions`) must be on `PATH`.

The argument-parser tests (`cargo nextest run -p arinsal_args`) start `erlexec`
of the installed OTP directly, with `PROGNAME=erl`, so that the script name of a
package wrapper cannot change the launch arguments. They take the OTP root from
`ARINSAL_OTP_ROOT` (the directory `code:root_dir()` reports) or from `erl` on
`PATH`.

Tests that open sockets use only the loopback interface (`127.0.0.1`, `::1`).

Tests start `erl`, `erlc` and the `arinsal` CLI from temporary directories,
outside the repository. With asdf, the version there is the global one, so
when it is not the `.tool-versions` release, export it for the test run:
`ASDF_ERLANG_VERSION=<version> cargo nextest run ...`.

With `-p`, cargo does not build the binaries other crates' tests start
(`erl_child_setup`, the `arinsal` CLI). Build them first with
`cargo build --workspace --bins`; `--workspace` runs build them.

### macOS

- `cargo install` puts `cargo-nextest` in `~/.cargo/bin`, which a Homebrew
  `cargo` does not put on `PATH`.
- Tests that run a command under coreutils `timeout` use
  `arinsal_difftest::child::timeout()`, which runs a `perl` port of it on macOS.
- After the in-process node boots, wait for child processes with
  `arinsal_difftest::child` (`output_polled`, `wait_polled`, ...), not
  `std::process`: the node ignores SIGCHLD as erts does, and Darwin then does
  not wake a blocking `waitpid`.

## Erlang/OTP test suites

OTP test suites live in the `third_party/otp` git submodule and require the
full `dev` checkout (`./tools/otp_sources.sh dev`). Cases from the Erlang/OTP
test suites run on Arinsal with `tools/otp_suites/run.sh`. Run single cases or
groups rather than whole suites:

```sh
tools/otp_suites/run.sh lists_SUITE --case sort_1
tools/otp_suites/run.sh <suite> --group <group>
```

The test node runs with `-sname`, so suites can start peer nodes. Peers run
Arinsal too: the runner gives Arinsal an OTP root whose `erl` is Arinsal.

CI runs the suites listed in `tools/otp_suites/gate.txt` on Arinsal and fails
when a case that `tools/otp_suites/baseline/<app>_<suite>.tsv` records as
passing no longer passes. Cases listed in `tools/otp_suites/unstable.txt`, with
the reason, are reported but do not fail the job. When a change makes more cases pass, or a suite joins
the list, record its results against erl and Arinsal on Linux:

```sh
tools/otp_suites/run.sh kernel:gen_udp --baseline
tools/otp_suites/run.sh gate --check
```
