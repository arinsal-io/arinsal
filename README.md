<p align="center"><img src="assets/banner.svg" alt="Arinsal" width="100%"></p>

Arinsal is a performance-focused Erlang runtime. It runs your existing Erlang, Elixir and Gleam code, and aims to run it
faster, with more operations per second and less memory.

<p align="center">
  <a href="#install">Install</a> ·
  <a href="docs/README.md">Documentation</a> ·
  <a href="docs/benchmarks/results.md">Benchmarks</a> ·
  <a href="docs/status.md">Compatibility</a> ·
  <a href="https://github.com/arinsal-io/arinsal/releases">Releases</a>
</p>

> [!IMPORTANT]
> Arinsal is alpha software and not yet a complete replacement for the runtime of Erlang/OTP. Run your own tests on it
> before you rely on it.

## Why

Erlang makes the hard parts of a service easy to think about: a million processes, a crash that stays where it
happened, an upgrade without downtime. CPU time is another matter. As long as a service waits for databases and sockets,
nobody notices. Once it spends its time on JSON, maps and ETS tables, each of the usual ways out has a price: more
servers, a NIF that can take the whole node down, or a service in another language with a network in between.

Arinsal is another way out: a faster runtime for the same code. It loads the same `.beam` files and saves work while it
runs them, so that you need the others later, or not at all. It does not replace a good NIF for heavy number crunching.

## Install

With [asdf](https://asdf-vm.com):

```sh
asdf plugin add arinsal https://github.com/arinsal-io/asdf-arinsal.git
asdf install arinsal 29.1.1-4
```

[mise](https://mise.jdx.dev) takes [the same plugin](docs/install.md#mise). The version is that of Erlang/OTP, followed by
[the number of the Arinsal release](docs/versions.md).

The installation contains the Erlang/OTP libraries and does not touch an Erlang that is already there. It runs on Linux
(x86-64 and arm64, glibc 2.39 or later) and on macOS 15 (Apple silicon). [Installation](docs/install.md) lists the
system libraries, the `-wx` build with observer, and the archives for a manual installation.

## Switch a project

Change one line in `.tool-versions`:

```diff
-erlang 29.1.1
+arinsal 29.1.1-4
 elixir 1.20.4-otp-29
```

If your project is on an older OTP release, move it to 29.1.1 first. Then work as before:

```sh
mix test
```

`erl`, `erlc` and `escript` now come from Arinsal, and so does the runtime that `mix release` packs into a release. The
first line of `erl` shows which runtime you are on:

```text
Erlang/OTP 29 [erts-17.1] [arinsal 29.1.1-4] [64-bit] ...
```

To go back, restore the old line. Both runtimes read the same `.beam` files, so nothing has to be compiled again.

## Performance

A runtime can save work that no program can see. Take a fold that counts requests in a map of eight counters. A map
never changes in Erlang, so each step copies it to change one number. Arinsal
[writes into the old map](docs/runtime/maps-in-place-update.md) when it can prove that nobody else holds it, and copies
when it cannot.

Single library functions, from the largest gain to the largest loss:

| | Input | ERTS | Arinsal | |
|---|---|--:|--:|--:|
| `lists:foldl/3` | 1,000 elements, map of 8 counters | 49.0 µs | 6.6 µs | −87 % |
| `maps:from_list/1` | 1,000 pairs | 63.1 µs | 8.0 µs | −87 % |
| `binary:match/2` | 1 KB | 158 ns | 56 ns | −64 % |
| `ets:select/2` | 100 rows | 2.56 µs | 1.31 µs | −49 % |
| `Enum.map/2` | 100 elements | 688 ns | 429 ns | −38 % |
| `ets:lookup/2` | 1,000 rows | 19.6 ns | 14.1 ns | −28 % |
| `json:decode/1` | 1 KB | 5.52 µs | 4.08 µs | −26 % |
| `lists:foldl/3` | 100 integers | 178 ns | 182 ns | +2 % |
| `Enum.reduce/3` | 1,000 elements, map of 4 statistics | 10.2 µs | 10.5 µs | +3 % |

Of [128 such cases](docs/benchmarks/results.md), 125 are faster. The other 3 are folds and take 1 to 3 % longer in this
table, which measures the first process of a node; over 12 processes the same folds are 2 and 7 % faster than in ERTS.
The geometric mean of the time is 34 % lower. These are small loops on one scheduler, without messages, sockets or
timers. They say little about your service, so measure that yourself. On an Apple M4 Pro the mean over the same cases is
44.5 % lower on macOS and 32.0 % lower on Linux.

Some things cost more than in ERTS. Under load a node can [hold more memory](docs/runtime/segment-cache.md): with heaps
of mixed sizes on 16 schedulers the peak was 323 MB instead of 254 MB. It goes back to the system two to three seconds
after the load. When there are more runnable threads than cores, a waiting process can be
[overtaken](docs/runtime/wake-affinity.md) for longer. Each [page about an optimisation](docs/README.md#optimisations)
names its price.

<sub>Arinsal 29.1.1-4 and Erlang/OTP 29.1.1, 30 December 2026, AMD Ryzen 7 9700X, Ubuntu 26.04.1. Median of 10 starts of
the runtime. [How it is measured, and how to repeat it](docs/benchmarks/README.md).</sub>

## Compatibility

The target is Erlang/OTP 29.1.1. Only its runtime system, ERTS, is replaced. `kernel`, `stdlib`, the compiler and all
other applications are those of OTP, and NIFs and drivers load without changes.
[What Arinsal replaces](docs/scope.md) has the details.

Results, messages and errors should be those of ERTS 29.1.1. If yours differ, that is a bug in Arinsal:
[open an issue](https://github.com/arinsal-io/arinsal/issues). Two things differ on purpose. Numbers that describe the
runtime itself, such as reductions and the memory of a process, can be different. And where we found that ERTS crashes
or returns a wrong result, Arinsal usually does not repeat it.

On 30 December 2026 we compiled 69 open-source projects, among them Phoenix, Ecto and Oban, and ran their tests on both
runtimes: about 56,000 tests on x86-64 Linux, with the package of this release. No test failed every time on Arinsal
and never on ERTS. [The table](tools/eco/README.md#result) has each project.

## Status

**Works today:** Erlang, Elixir and Gleam projects, releases, distribution, tracing, hot code loading, NIFs and
drivers, on the three platforms above.

**Not there yet:** Windows, Intel Macs, and OTP versions other than 29.1.1. The package has no `jinterface` and no ODBC
driver. Some cases of the OTP test suites still fail: CI runs 21 of these suites, and
[the recorded results](tools/otp_suites/baseline) show each case on both runtimes.

## Contributing

[CONTRIBUTING.md](CONTRIBUTING.md) explains how to build Arinsal from source and run its tests. Please report
vulnerabilities [privately](SECURITY.md).

## The name

ERTS is the Erlang runtime system. Erts is also a village in Andorra, right next to Arinsal. Arinsal is bigger and
sits higher up the mountain.

## License

Apache-2.0, see [LICENSE](LICENSE).
