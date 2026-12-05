# Arinsal benchmarking strategy

Status: agreed plan, 2026-09-25. Complements `docs/testing.md` (correctness) and `docs/bench/README.md` (how today's kernel runner works). Only suite A below exists today; B–E are **not built yet** and are written down so they are not forgotten.

## Three comparisons, three questions

| Comparison | Question | Role |
|---|---|---|
| **Arinsal vs Go** | Is the project a success? | **The gate.** `docs/roadmap.md` §9.0: Arinsal must be faster than Go on every benchmark, time and memory. No exceptions, no "close enough". |
| Arinsal vs erts | Are we a drop-in replacement that does not regress real Erlang/Elixir code? | Sanity floor. Being faster than erts is *not* a result on its own. |
| Arinsal vs Arinsal (history) | Did this merge make anything slower? | Regression guard; every merge. |

**Exception — `ets`** (decided 2026-09-25): ETS has no Go equivalent (`sync.Map` is only the closest idiom for the same workload). Its gate is **faster than ETS on erts** (time and memory); the Go number is shown for information and a result slower than `sync.Map` is acceptable.

**Exception: `ets`** (decided 2026-09-25). ETS has no Go equivalent; `sync.Map` is only the closest idiom for the same workload. Its gate is **faster than ETS on erts** (time and memory). The Go number is shown for information, and being slower than `sync.Map` is acceptable.

Rust is kept as a reference ceiling ("how close to native are we"), not a gate.

## Rule: canonical benchmarks, not home-made ones

Our own kernels are easy to (accidentally) tune for. Claims against Go must rest on benchmarks that other people defined and that already have idiomatic Go and Erlang/Elixir implementations written by those communities:

- The benchmark definition, input sizes and output check come from the upstream suite.
- Upstream programs are vendored **unmodified** (with their licence and source URL/revision), so anyone can reproduce the comparison. If an Erlang program needs a change to run on OTP 29 (e.g. old HiPE flags), the change is minimal, recorded in the suite's `SOURCE.md`, and applied identically on erts and Arinsal.
- For each problem we compare against the **fastest** upstream Go program (and record which one), not a convenient one.

## Suites

### A. Kernel micro-benchmarks (exists: `tools/bench/kernels/`, `tools/bench/vs-go/`, `tools/bench/vs-rust/`)

Our 17 kernels (`fib`, `trees`, `nbody`, processes, messages, maps, binaries, ETS) — see `docs/bench/README.md`. They stay: they are small, fast to run, isolate one VM subsystem each, and drive the day-to-day optimization work. `trees` and `nbody` are *derived from* Benchmarks Game problems but are not the upstream programs or sizes, so they do not count as canonical evidence — suite B does.

### B. The Computer Language Benchmarks Game (canonical CPU/memory suite)

Source: <https://benchmarksgame-team.pages.debian.net/benchmarksgame/> (programs under the Revised BSD licence). The de-facto standard for cross-language runtime comparison; has both Go and Erlang programs for the same problems, with official sizes and expected outputs. Hanabi1224's *Programming-Language-Benchmarks* reuses the same problems and is a second source of programs.

| Problem | Official size | Exercises in Arinsal |
|---|---|---|
| binary-trees | 21 | Allocation, GC (our `trees`) |
| n-body | 50,000,000 | Floats, tuples, boxing (our `nbody`) |
| spectral-norm | 5,500 | Float arithmetic, tight loops, JIT |
| fannkuch-redux | 12 | Integer/list/tuple manipulation, JIT |
| mandelbrot | 16,000 | Floats, binary construction |
| fasta | 25,000,000 | Binaries, I/O to stdout |
| k-nucleotide | fasta 25M output | Maps/ETS hashing, binaries |
| reverse-complement | fasta 25M output | Binary processing, large I/O |
| pidigits | 10,000 | Bignums |
| regex-redux | fasta 5M output | `re` (PCRE2), binaries |

Plus the retired message-passing problems that still have Go and Erlang programs: **thread-ring** and **chameneos-redux**.

Metrics as the Benchmarks Game defines them: elapsed seconds, peak RSS, CPU seconds. Output is compared byte-for-byte with the upstream expected output (a wrong answer is a failure, not a slow result).

### C. Actor benchmarks — Savina

Source: Imam & Sarkar, *Savina — An Actor Benchmark Suite* (AGERE 2014), <https://github.com/shamsimam/savina>. The canonical suite for actor runtimes (ping-pong, counting, fork-join create/throughput, thread-ring, chameneos, big, concurrent dictionary, concurrent sorted list, producer–consumer, philosophers, sleeping barber, cigarette smokers, logistic map, bank transaction, radix sort, filter bank, sieve, UCT, …). Upstream is Scala/Akka; we port each benchmark to Erlang (processes + messages) and Go (goroutines + channels) following the paper's parameters, keep both ports in the repo and have them reviewed against each other. This replaces ad-hoc process benchmarks as the canonical evidence for spawn/send/receive speed; our `pingpong`, `ring`, `fanin`, `fanout` stay in suite A.

### D. HTTP servers

Two canonical workloads, run on the local machine with the generator and server on separate core sets as far as macOS allows (results are relative, like `docs/bench/http-baseline.md`):

1. **TechEmpower Framework Benchmarks test types** (<https://github.com/TechEmpower/FrameworkBenchmarks>): plaintext, JSON, single query, multiple queries, fortunes, updates — the spec and the implementations for Go (`net/http`, `fasthttp`) and Elixir/Erlang (Phoenix, Bandit/Plug, Cowboy) exist upstream; we vendor those implementations at a pinned commit and run them with our load generator (`oha`/`k6`) instead of their Docker harness. The DB tests need PostgreSQL (stage 5, via Postgrex).
2. **Stressgrid webserver benchmark** (<https://stressgrid.com/blog/webserver_benchmark/>): many long-lived connections, each sending requests with ~900 ms think time to a handler that sleeps ~100 ms and returns 1 kB; ramp the number of connections and record throughput, p90/p99 latency, timeouts and memory. This measures what BEAM is good at (hundreds of thousands of mostly idle connections) and is where Go's per-goroutine and per-connection memory matters. Upstream compared Go `net/http`/`fasthttp` with Cowboy; we run the same Go programs and Cowboy/Bandit on Arinsal, scaled down to what one M1 Pro can generate.

Metrics: max throughput at a p99 SLO, p50/p99/p99.9 latency, error/timeout rate, peak and idle RSS, CPU time.

### E. Erlang/Elixir ecosystem benchmarks (vs erts and vs our own history)

The first part is implemented as the standalone demo comparison; methodology in [docs/bench/erts-comparison.md](bench/erts-comparison.md).

No Go counterpart; these prove that real Erlang/Elixir code gets faster (or at least not slower) on Arinsal:

- **benchee** suites (the Elixir standard) shipped with popular libraries (Jason, Decimal, NimbleParsec, Phoenix router/templating, Plug, Ecto changesets, …) and our own suite in `tools/bench/elixir/`. Use benchee's own mechanism for cross-run comparison: `save: [path: …, tag: "<runtime>-<git sha>"]` on each run and `load:` of the erts baseline and previous Arinsal runs, so benchee prints the comparison (median, deviation, ips) itself. Compare **run time only**: benchee's memory measurement uses `process_info(memory)`, which is an intentional difference between the runtimes (`docs/testing.md`); memory is compared through external peak RSS.
- **`estone_SUITE`** from `ref/otp-29/erts/emulator/test` — OTP's own emulator benchmark (estones per sub-test).
- **bencherl** (RELEASE project scalability suite for Erlang) — scalability with the number of schedulers (1…8), which Go comparisons do not show.

## Measurement rules (all suites)

- Same machine, same build, sequential runs, AC power, load average < 2, cooldown between runs; the runner warns otherwise (already done in `tools/bench/compare.py`).
- Wall time via hyperfine (≥ 5 runs + warmup), peak RSS via `/usr/bin/time -l`/`gtime`, CPU time, and the result/output check. Report median ± standard deviation; a run with coefficient of variation > 5 % is repeated, not published.
- Same parallelism everywhere: erts `+S N:N`, Arinsal `--schedulers N`, Go `GOMAXPROCS=N`; each suite states N (default 4; bencherl sweeps 1–8).
- Versions pinned: OTP 29.1.1, Elixir 1.20.4, the Go toolchain version recorded with every result, upstream suites at pinned commits.
- A regression is a median change > 5 % whose ranges (median ± 2σ) do not overlap; anything smaller is noise until reproduced.
- Performance numbers only count when the correctness check of the same run passed.

## Versioning: what results are keyed by

Everything is pinned to the **full OTP release version** (today `29.1.1`), not to the ERTS version alone:

- Our compatibility target is the whole release: the `.beam` files of `kernel`/`stdlib`/`compiler`/preloaded modules, the BIF table, `genop.tab` and the ERTS that runs them all come together as one OTP release. ERTS is a component of it: OTP 29.1.1 ships exactly ERTS 17.1, so the ERTS version follows from the OTP version and is recorded as metadata. (Not the other way round: an OTP patch that does not touch ERTS keeps the same ERTS version but ships different `.beam` files.)
- Arinsal replaces ERTS inside that release. A given Arinsal build targets exactly one OTP release (`spec/otp-<version>/`, `.tool-versions`). Supporting OTP 30 later means a new `spec/otp-30.x/`, a new erts baseline and a new results directory; the OTP 29.1.1 ones stay untouched.
- Elixir is pinned per OTP major (`1.20.4-otp-29`); its version is recorded with every result.
- **Go and Rust are pinned too** (Go 1.25.7 and Rust 1.98.1 today; Go goes into `.tool-versions` when the scoreboard lands). A newer Go is adopted deliberately: re-measure the Go baseline, and the gate then applies against the newer Go. We never hold on to an old Go to keep a PASS.
- Every result line carries: date, machine id, OTP version, ERTS version, Elixir version, Go/Rust versions, Arinsal git sha, runner settings (runs, schedulers, cooldown).
- erts-vs-Arinsal comparisons are only valid within one OTP version. Go-vs-Arinsal and Arinsal-vs-Arinsal history can continue across OTP versions, with the OTP version shown.

## Directory layout

One tree per concern, every suite with the same shape (`<problem>/<language>/` + `SOURCE.md` for anything vendored), one shared runner, and a single current kernel baseline. Raw output and generated history are disposable and git-ignored.

```
tools/bench/
  README.md
  compare.py                # shared cross-runtime kernel runner
  run.sh                    # wrapper for compare.py
  kernels/bench.erl         # suite A Erlang kernels
  vs-go/bench.go
  vs-rust/Cargo.toml, src/main.rs
  tests/                    # runner tests
  prims/                    # process and messaging primitives
  http/                     # HTTP measurement tools for examples/http/
  mnesia/                   # Mnesia and ETS probes
  nif/                      # NIF probes
  elixir/README.md           # points to the standalone demo repository
  baseline/                 # at most one current checked-in baseline
  history/                  # generated, git-ignored history
  out/                      # generated, git-ignored results and logs
examples/
  http/                     # user-facing reference HTTP services
arinsal-io/arinsal-demo     # standalone Elixir demo repository
docs/bench/
  README.md                 # methodology and how to add a benchmark
  scoreboard.md             # generated: every benchmark, Arinsal vs Go vs erts (vs Rust); PASS only if faster than Go in time AND memory
  <suite>-baseline.md       # human notes per suite (existing baseline.md, http-baseline.md, elixir-baseline.md)
docs/perf/                  # analyses (go-analysis.md, profiles), not results
```

Rules:
- `examples/` holds user-facing examples; the Elixir demo is maintained in its own repository. Benchmark programs live in `tools/bench/`, test drivers in `tests/`, developer tools in `tools/`.
- Machine id is a short stable name (`m1pro`), with the full hardware/OS description stored inside each JSON.
- `results.jsonl` line: `{date, sha, machine, otp, erts, elixir, go, rust, suite, benchmark, runtime, median_ms, stddev_ms, peak_rss_mib, cpu_ms, ok}` — small and append-only, so any later version can be compared with any earlier one without re-building old commits.
- `docs/bench/scoreboard.md` is the single answer to "are we faster than Go yet". It is generated from the latest history lines and never edited by hand. Every perf report and perf commit quotes its rows, Go first.
- Nothing generated lands outside `tools/bench/out/`, `tools/bench/history/` and generated reports in `docs/bench/`.

The Go, Rust, Erlang, NIF, Mnesia, HTTP, and primitive benchmark tools now live under `tools/bench/`. The HTTP services remain in `examples/http/`; the demo and its Elixir benchmarks live in [arinsal-io/arinsal-demo](https://github.com/arinsal-io/arinsal-demo).

## Order of adoption

| Now | Stage 2–3 | Stage 4 | Stage 5 | Stage 6 |
|---|---|---|---|---|
| Suite A on every perf task; `tools/bench/history/` + generated scoreboard | + suite B CPU problems (binary-trees, n-body, spectral-norm, fannkuch, mandelbrot, pidigits), thread-ring, chameneos; + suite C (Savina) | + suite B I/O and `re` problems (fasta, k-nucleotide, reverse-complement, regex-redux); + suite E (benchee, estone) | + suite D (TFB plaintext/JSON, then DB tests; Stressgrid) ; + bencherl | Everything on every merge; the public release requires the scoreboard to be all PASS |

## Not now

Nothing in B–E is vendored or run yet. First concrete tasks, when scheduled: the layout migration above; history + scoreboard generation in the runner; vendor the Benchmarks Game Go and Erlang programs for the CPU problems with `SOURCE.md` and expected outputs.
