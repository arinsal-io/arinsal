# Installation

Arinsal replaces the Erlang runtime system (ERTS) and ships with the Erlang/OTP
libraries it runs. An installation is self-contained: it does not need Erlang
installed and does not use an Erlang installation that is already there.

## Platforms

| Platform | Target |
|---|---|
| Linux, x86-64 | `x86_64-unknown-linux-gnu` |
| Linux, arm64 | `aarch64-unknown-linux-gnu` |
| macOS, Apple silicon | `aarch64-apple-darwin` |

The macOS build is made on macOS 15; older versions are not tested. The Linux
builds need glibc 2.39 or later (Ubuntu 24.04, Debian 13). These libraries come
from the system:

| System | For `crypto` (TLS, Hex) | For the shell |
|---|---|---|
| Debian, Ubuntu | OpenSSL 3: `libssl3t64` | `libtinfo6` |
| macOS | OpenSSL 3: `brew install openssl@3` | part of the system |

## Builds

Each release has two builds for each platform:

| Build | Version | Contents |
|---|---|---|
| Server (default) | `29.1.1-4` | the runtime and the OTP libraries, without wx |
| Desktop | `29.1.1-4-wx` | the same, plus wx and observer |

The desktop build needs the wxWidgets 3.2 libraries: `libwxgtk3.2-1t64`,
`libwxgtk-gl3.2-1t64` and `libwxgtk-webview3.2-1t64`
on Debian and Ubuntu, `brew install wxwidgets@3.2` on macOS.

See [Versioning](versions.md) for what the version numbers mean.

## asdf

```sh
asdf plugin add arinsal https://github.com/arinsal-io/asdf-arinsal.git
asdf install arinsal 29.1.1-4
```

In a project, put Arinsal in `.tool-versions` in place of Erlang:

```text
arinsal 29.1.1-4
elixir 1.20.4-otp-29
```

## mise

```sh
mise plugin add arinsal https://github.com/arinsal-io/asdf-arinsal.git
mise install arinsal@29.1.1-4
```

In a project, put Arinsal in place of Erlang, in `.tool-versions` as above or in `mise.toml`. If both are listed, the
first one is used.

mise tests a new Elixir with the `erl` that it finds, and does not look for Arinsal there. An Elixir that is installed
already just works. To install one without Erlang, put Arinsal on `PATH` for that command:

```sh
PATH="$(mise where arinsal@29.1.1-4)/bin:$PATH" mise install
```

## Release archive

Download `arinsal-<version>-<target>.tar.gz` and the file with the same name
and `.sha256` at the end from the
[releases page](https://github.com/arinsal-io/arinsal/releases). Check the
archive, unpack it into an empty directory and put its `bin` directory first on
`PATH`:

```sh
sha256sum -c arinsal-29.1.1-4-x86_64-unknown-linux-gnu.tar.gz.sha256
mkdir -p ~/.local/arinsal
tar -xzf arinsal-29.1.1-4-x86_64-unknown-linux-gnu.tar.gz -C ~/.local/arinsal
export PATH="$HOME/.local/arinsal/bin:$PATH"
```

The archive contains:

| Path | Contents |
|---|---|
| `bin/erl`, `bin/erlc`, `bin/escript` | the usual Erlang commands, run on Arinsal |
| `bin/dialyzer`, `bin/typer`, `bin/ct_run` | the tools of OTP |
| `bin/epmd`, `bin/erl_call`, `bin/run_erl`, `bin/to_erl` | the programs for distributed and embedded nodes |
| `bin/arinsal` | another name of `bin/erl`; `arinsal --version` prints the release |
| `lib/arinsal/otp` | the installation in the layout of Erlang/OTP: `bin`, `erts-17.1`, `lib`, `releases`, `usr` |
| `LICENSE`, `NOTICE` | the licence of Arinsal, its origin, and the licences of the other code in the package |
| `SHA256SUMS` | checksums of the files in the archive: `sha256sum -c SHA256SUMS` |

On macOS use `shasum -a 256 -c` in place of `sha256sum -c`. The unpacked
directory can be moved.

What an Erlang/OTP installation can have and the archive does not: `jinterface`,
the ODBC driver, the flex scanner of `megaco`, the manual pages, and the headers
and libraries of the runtime's own C code (`erts-17.1/include/internal`,
`erts-17.1/lib/internal`).

Each release also has a `.debug.tar.gz` archive with debug symbols for crash
analysis; it is not needed to run Arinsal.

## Check the installation

```sh
erl -noshell -eval 'io:format("~s~n", [erlang:system_info(system_version)]), halt().'
```

The output names both OTP and Arinsal:

```text
Erlang/OTP 29 [erts-17.1] [arinsal 29.1.1-4] [64-bit] ...
```

## Elixir and Mix

Elixir runs on Arinsal without changes. With asdf or mise, install Elixir for
the same OTP major version as the Arinsal release next to it (for
`arinsal 29.1.1-4`, an `elixir <version>-otp-29` build); `mix`,
`iex` and `elixir` then use Arinsal's `erl`.

## Go back to ERTS

Replace the `arinsal` line in `.tool-versions` with the Erlang/OTP version of
the Arinsal release (`arinsal 29.1.1-4` → `erlang 29.1.1`), or remove
Arinsal's `bin` directory from `PATH`. Arinsal and that Erlang/OTP release read the
same `.beam` files, so compiled code does not need to be rebuilt.
