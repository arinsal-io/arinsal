<p align="center"><img src="assets/banner.svg" alt="Arinsal" width="100%"></p>

# Arinsal

Arinsal is an experimental research project and a drop-in replacement for the
Erlang Run-Time System (ERTS). It runs the same `.beam` files and OTP libraries
without changes, so Erlang and Elixir code runs as is. The Erlang/OTP release
it targets is listed in [versioning](docs/versions.md).

**Status: alpha.** Many OTP test cases pass, but it is not yet a complete
replacement for ERTS; see [compatibility status](docs/status.md). Security
reports: [SECURITY.md](SECURITY.md). More: [documentation](docs/README.md),
[versioning](docs/versions.md), [installation](docs/install.md).

## Install

Install Arinsal with [asdf](https://asdf-vm.com):

```sh
asdf plugin add arinsal https://github.com/arinsal-io/asdf-arinsal.git
asdf install arinsal latest
asdf set arinsal latest
```

This puts an `arinsal` line in `.tool-versions` in place of `erlang`; keep your
`elixir` line built for the same OTP major release.

Arinsal provides `erl`, `erlc` and `escript`, so Erlang and Elixir tools use it
as is. To go back to ERTS, replace the `arinsal` line with the matching `erlang` version.

Each release has two builds. The default build is for servers. The `-wx` build
(version suffix `-wx`) also includes wx and observer for desktop use; it needs
the wxWidgets libraries on Linux.

## Performance

Arinsal gives the same results as ERTS with less CPU and memory. Of 128 [library functions](docs/benchmarks/results.md) 120 are faster, and the geometric mean of their time is 28 % lower. [The documentation](docs/README.md) describes each optimisation: what OTP does, what Arinsal does instead, and what stays the same.

## Platforms

- Linux on x86-64
- Linux on arm64 (aarch64)
- macOS on Apple Silicon (arm64)

## The name

ERTS is the Erlang Run-Time System. Erts is also a village in Andorra,
right next to Arinsal. The village of Arinsal is bigger and sits higher up the
mountain—so this runtime takes its name from the neighbor next door.

## What is in the repository

Arinsal includes a BEAM virtual machine and bytecode loader, runtime support
such as terms, processes, scheduling, and ETS, plus a command-line executable.
The workspace also contains compatibility tests, examples, and benchmarks
comparing Arinsal with ERTS.

## Build from source

Requires the Rust toolchain specified in [`rust-toolchain.toml`](rust-toolchain.toml)
and a C compiler (no installed Erlang/OTP is needed). Packaging the full OTP
libraries also requires OpenSSL development headers.

Clone the repository and initialize the pinned Erlang/OTP submodule:

```sh
git clone https://github.com/arinsal-io/arinsal.git
cd arinsal
./tools/otp_sources.sh build
cargo build --release --bin arinsal
```

A plain `git clone --recursive` also works (shallow checkout of `third_party/otp`);
`./tools/otp_sources.sh build` keeps the checkout minimal by omitting ERTS C
sources and OTP test suites. Contributors who need the ERTS C sources or OTP
test suites should run `./tools/otp_sources.sh dev` (see
[CONTRIBUTING.md](CONTRIBUTING.md)).

The executable is named `arinsal`. For example, to print its version:

```sh
cargo run --bin arinsal -- --version
```

See [`arinsal-io/arinsal-demo`](https://github.com/arinsal-io/arinsal-demo) for an Elixir
application used to compare workloads on Arinsal and ERTS.

## Tests

The argument-parser differential tests use the installed OTP emulator as a
reference. They resolve the OTP root from `ARINSAL_OTP_ROOT` or from `erl` on
`PATH`. They launch `erlexec` directly and set `PROGNAME=erl`. This avoids
changes in a package wrapper's script name from changing Erlang launch
arguments.

Run the argument-parser differential tests with:

```sh
cargo nextest run -p arinsal_args
```

Set `ARINSAL_OTP_ROOT` to the directory reported by `code:root_dir()` to select
an OTP installation explicitly.

## License

Arinsal is licensed under Apache-2.0. See [LICENSE](LICENSE).
