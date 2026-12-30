<p align="center"><img src="assets/banner.svg" alt="Arinsal" width="100%"></p>

Arinsal is a performance-focused Erlang runtime. It compiles and runs your existing Erlang, Elixir and Gleam code, and
aims to do both faster, with more operations per second and less memory.

<p align="center">
  <a href="#install">Install</a> ·
  <a href="docs/README.md">Documentation</a> ·
  <a href="docs/benchmarks/results.md">Benchmarks</a> ·
  <a href="#compatibility">Compatibility</a> ·
  <a href="https://github.com/arinsal-io/arinsal/releases">Releases</a>
</p>

> [!IMPORTANT]
> Arinsal is in alpha. Be very careful if you use it in production.

## Why

Erlang gives you cheap processes, failures that stay where they happen, and upgrades without downtime. Raw speed is not
its strength. When JSON, maps or ETS tables become the bottleneck, there are three usual answers: more servers, a NIF,
or a part of the system in another language. More servers cost money, a bug in a NIF can take down the whole node, and
another language is one more thing to run.

Arinsal is a fourth answer: make the runtime faster and leave your code as it is.

## The name

ERTS is the Erlang runtime system. Erts is also a village in Andorra, right next to Arinsal. Arinsal is bigger and
sits higher up the mountain.

## Install

With [asdf](https://asdf-vm.com):

```sh
asdf plugin add arinsal https://github.com/arinsal-io/asdf-arinsal.git
asdf install arinsal 29.1.1-4
```

Or with [mise](https://mise.jdx.dev):

```sh
mise plugin add arinsal https://github.com/arinsal-io/asdf-arinsal.git
mise install arinsal@29.1.1-4
```

`29.1.1-4` is the fourth Arinsal release for Erlang/OTP 29.1.1. It brings the Erlang/OTP libraries with it and does not
touch an Erlang that you already have.

You need Linux with glibc 2.39 or later (x86-64 or arm64), or macOS 15 on Apple silicon. The
[installation guide](docs/install.md) lists the system libraries, the build with wx and observer, and how to install
without a version manager.

## Switch a project

Change one line in `.tool-versions`:

```diff
-erlang 29.1.1
+arinsal 29.1.1-4
 elixir 1.20.4-otp-29
```

Everything else stays the same: `mix test`, `iex` and `mix release` now use Arinsal. The first line of `erl` tells you
which runtime you are on:

```text
Erlang/OTP 29 [erts-17.1] [arinsal 29.1.1-4] [64-bit] ...
```

To go back, restore the old line. Both runtimes read the same `.beam` files, so you do not have to recompile.

If your project uses an older OTP release, move it to 29.1.1 first.

## Performance

We run the same library functions on Arinsal and on Erlang/OTP, on the same machine. See the
[results](docs/benchmarks/results.md), and [how Arinsal gets there](docs/README.md#optimisations). These are
microbenchmarks, your application may behave differently.

## Compatibility

Arinsal replaces only ERTS, the runtime system of Erlang/OTP 29.1.1. `kernel`, `stdlib`, the compiler and all other
applications are those of OTP, and NIFs and drivers load without changes. [What Arinsal replaces](docs/scope.md) has the
details.

Your program should get the same results, messages and errors as on ERTS. If it does not, that is a bug:
[please open an issue](https://github.com/arinsal-io/arinsal/issues). There are two exceptions. Numbers about the runtime
itself, such as reductions or the memory of a process, can differ. And if ERTS crashes or returns a wrong result,
Arinsal usually does not copy that.

Before a release we compile and test open-source projects such as Phoenix, Ecto and Oban on both runtimes.
[Here are the results](tools/eco/README.md#result).

## Status

Erlang, Elixir and Gleam projects work, and so do releases, distribution, tracing, hot code loading, NIFs and drivers.

Not supported yet: Windows, Intel Macs and other OTP versions. Some cases of the OTP test suites still fail, and
[the recorded results](tools/otp_suites/baseline) show which.

## Contributing

[CONTRIBUTING.md](CONTRIBUTING.md) explains how to build Arinsal from source and run its tests. Please report
vulnerabilities [privately](SECURITY.md).

## License

Apache-2.0, see [LICENSE](LICENSE).
