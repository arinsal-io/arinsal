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

## Try it

One archive holds everything; nothing else has to be installed, and an Erlang
that is already there is not touched:

```sh
VERSION=29.1.1-2
TARGET=x86_64-unknown-linux-gnu   # or aarch64-unknown-linux-gnu, aarch64-apple-darwin
mkdir arinsal-$VERSION
curl -fL https://github.com/arinsal-io/arinsal/releases/download/v$VERSION/arinsal-$VERSION-$TARGET.tar.gz | tar -xz -C arinsal-$VERSION
./arinsal-$VERSION/bin/erl
```

```text
Erlang/OTP 29 [erts-17.1] [arinsal 29.1.1-2] [64-bit] ...
```

### In your project

With [asdf](https://asdf-vm.com) (or [mise](docs/install.md#mise)), add the plugin:

```sh
asdf plugin add arinsal https://github.com/arinsal-io/asdf-arinsal.git
```

Put Arinsal into `.tool-versions` in place of `erlang`, next to an Elixir built
for the same OTP release:

```text
arinsal 29.1.1-2
elixir 1.20.4-otp-29
```

Then work as before:

```sh
asdf install
mix test
```

Arinsal provides `erl`, `erlc` and `escript`, so Erlang and Elixir tools use it
as is, and `mix release` packs it into your release. To go back to ERTS, put the
`erlang 29.1.1` line back; both read the same `.beam` files.

The version `29.1.1-2-wx` also has wx and observer for desktop use.
[Installation](docs/install.md) lists the system libraries each platform needs.

## Performance

Arinsal gives the same results as ERTS with less CPU and memory. Of 128 [library functions](docs/benchmarks/results.md) 121 are faster, and the geometric mean of their time is 28 % lower. [The documentation](docs/README.md) describes each optimisation: what OTP does, what Arinsal does instead, and what stays the same.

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
