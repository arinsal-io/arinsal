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

## Builds

Each release has two builds for each platform:

| Build | Version | Contents |
|---|---|---|
| Server (default) | `29.1.1-1` | the runtime and the OTP libraries, without wx |
| Desktop | `29.1.1-1-wx` | the same, plus wx and observer |

On Linux the desktop build needs the wxWidgets 3.2 libraries, for example
`libwxgtk3.2` and `libwxgtk-webview3.2` on Debian and Ubuntu.

See [Versioning](versions.md) for what the version numbers mean.

## asdf

```sh
asdf plugin add arinsal https://github.com/arinsal-io/asdf-arinsal.git
asdf install arinsal 29.1.1-1
```

In a project, put Arinsal in `.tool-versions` in place of Erlang:

```text
arinsal 29.1.1-1
elixir 1.20.4-otp-29
```

## mise

```sh
mise plugin add arinsal https://github.com/arinsal-io/asdf-arinsal.git
mise use arinsal@29.1.1-1
```

## Release archive

Download `arinsal-<version>-<target>.tar.gz` from the
[releases page](https://github.com/arinsal-io/arinsal/releases), check it
against `SHA256SUMS`, unpack it into an empty directory and put its `bin`
directory first on `PATH`:

```sh
mkdir -p ~/.local/arinsal
tar -xzf arinsal-29.1.1-1-x86_64-unknown-linux-gnu.tar.gz -C ~/.local/arinsal
export PATH="$HOME/.local/arinsal/bin:$PATH"
```

The archive contains:

| Path | Contents |
|---|---|
| `bin/arinsal` | the runtime |
| `bin/erl`, `bin/erlc`, `bin/escript` | the usual Erlang commands, run on Arinsal |
| `bin/erl_child_setup` | helper that starts external programs for ports |
| `lib/arinsal/otp` | the Erlang/OTP libraries |

Each release also has a `.debug.tar.gz` archive with debug symbols for crash
analysis; it is not needed to run Arinsal.

## Check the installation

```sh
erl -noshell -eval 'io:format("~s~n", [erlang:system_info(system_version)]), halt().'
```

The output names both OTP and Arinsal:

```text
Erlang/OTP 29 [erts-17.1] [arinsal 29.1.1-1] [64-bit] ...
```

## Elixir and Mix

Elixir runs on Arinsal without changes. With asdf or mise, install Elixir for
the same OTP major version as the Arinsal release next to it (for
`arinsal 29.1.1-1`, an `elixir <version>-otp-29` build); `mix`,
`iex` and `elixir` then use Arinsal's `erl`.

## Go back to ERTS

Replace the `arinsal` line in `.tool-versions` with the Erlang/OTP version of
the Arinsal release (`arinsal 29.1.1-1` → `erlang 29.1.1`), or remove
Arinsal's `bin` directory from `PATH`. Arinsal and that Erlang/OTP release read the
same `.beam` files, so compiled code does not need to be rebuilt.
