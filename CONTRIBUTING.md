# Contributing

## What is in the repository

Arinsal is written in Rust. The repository contains the virtual machine with its loader and JIT, the runtime support
(terms, processes, scheduling, garbage collection, ETS), the command-line executable, the compatibility tests, and the
benchmarks that compare Arinsal with ERTS. [What Arinsal replaces](docs/scope.md) draws the line to Erlang/OTP.

## Build from source

You need the Rust toolchain specified in [`rust-toolchain.toml`](rust-toolchain.toml) and a C compiler. An installed
Erlang/OTP is not needed to build. Packaging the full OTP libraries also requires the OpenSSL development headers.

Clone the repository and initialize the pinned Erlang/OTP submodule:

```sh
git clone https://github.com/arinsal-io/arinsal.git
cd arinsal
./tools/otp_sources.sh build
cargo build --release --bin arinsal
```

A plain `git clone --recursive` also works (shallow checkout of `third_party/otp`). `./tools/otp_sources.sh build`
keeps the checkout minimal by omitting the ERTS C sources and the OTP test suites. If you need those, run
`./tools/otp_sources.sh dev`.

The executable is named `arinsal`. For example, to print its version:

```sh
cargo run --bin arinsal -- --version
```

## Test

[Development setup and testing](docs/contributing/testing.md) lists the tools you need and the checks a change must
pass.

[`arinsal-io/arinsal-demo`](https://github.com/arinsal-io/arinsal-demo) is an Elixir application used to compare
workloads on Arinsal and ERTS.
