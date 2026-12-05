# Arinsal testing strategy

Status: agreed plan, 2026-09-25. Most layers below are **not run yet**. They are written down now so none of them is forgotten when the VM is ready for them. Reference behaviour is always Erlang/OTP 29.1.1 + Elixir 1.20.4-otp-29 (see `docs/roadmap.md` §1.1).

## Principles

- **erts is the oracle.** For every test, the expected result is whatever the real erts 29.1.1 does with the same `.beam` files and inputs. A difference is a bug in Arinsal unless it is listed in `docs/differences.md` (intentional differences: exact reduction counts, `process_info(memory)`, scheduler ids, …).
- **The same test runs on both runtimes.** Every layer has a runner that executes the test on erts and on Arinsal and compares outcomes test by test, not just "all green".
- **Baseline first.** Before a layer counts for Arinsal, it is run on erts on this machine and its result is recorded (some upstream tests are flaky or need services; those are recorded once, not rediscovered each time).
- **Performance is a separate gate.** Tests prove correctness; `tools/bench/` proves speed (plan: `docs/benchmarking.md`). The project only succeeds if it is faster than Go (`docs/roadmap.md` §9.0), but a fast result that fails a test does not count.
- **No leaked `erl` nodes.** Every runner kills the reference nodes it starts (`pgrep -f beam.smp` must be 0 after a run).

## Layers

| # | Layer | What it proves | Where | Runs when |
|---|---|---|---|---|
| 1 | Crate unit + property tests | Each Rust component is correct in isolation | `crates/*/tests`, `cargo test` via `tools/check.sh` | Now, before every commit |
| 2 | Differential tests (`arinsal-difftest`) | BIFs, opcodes, term formats behave exactly like erts on generated inputs | `crates/difftest`, `tools/difftest_runner` (`difftest --vm arinsal --suite …`) | Now |
| 3 | Loader and disassembler corpus | Every `.beam` in OTP + Elixir loads; operands decode like `beam_disasm` | `crates/loader/tests/corpus.rs`, `arinsal disasm --check-all` | Now |
| 4 | **OTP's own test suites** | Documented behaviour of erts, BIFs, processes, ETS, GC, the standard library | `ref/otp-29/erts/**/test`, `ref/otp-29/lib/*/test`, driven from `tests/otp/` | After stage 3 (OTP boots, `common_test` runs) |
| 5 | Elixir's own test suite | Everything Elixir relies on, including exception texts and stack traces | Elixir v1.20.4 sources, driven from `tests/elixir/` | After stage 4 (Elixir boots) |
| 6 | **End-to-end: popular projects' test suites** | The public API works for real code: networking, databases, pub/sub, distribution | `tests/e2e/` | Progressively from stage 4 (pure libraries) and stage 5 (networking, databases) |
| 7 | Fuzzing | Rare opcode/term combinations and malformed input | `erlfuzz` on both VMs; `cargo-fuzz` for the loader and ETF | Stage 6 |
| 8 | Shadow traffic | Behaviour no test covers | The same HTTP traffic mirrored to erts and Arinsal, responses compared | Stage 6 |

## Layer 4 — OTP test suites (from `ref/otp-29`)

What exists at tag `OTP-29.1.1` (number of `*_SUITE.erl` files):

| Suite directory | Suites | Why it matters |
|---|---|---|
| `erts/emulator/test` | 104 | The VM itself: opcodes, BIFs, processes, signals, GC, ETS-adjacent BIFs, bit syntax, maps, NIFs, `estone_SUITE` (also a benchmark) |
| `erts/test` | 11 | Emulator start-up, `erlexec`, `run_erl`, `erl_crash.dump` |
| `lib/stdlib/test` | 89 | `lists`, `maps`, `binary`, `string`, `unicode`, `ets`, `gen_server`, `supervisor`, `re`, `io_lib`, … |
| `lib/kernel/test` | 64 | `code`, `file`, `gen_tcp`/`gen_udp`/`inet`, `os`, `logger`, distribution, `global` |
| `lib/compiler/test` | 49 | The compiler running on our VM, and the code it produces running correctly |
| `lib/crypto/test`, `lib/public_key/test`, `lib/ssl/test`, `lib/ssh/test` | 5, 7, 57, 21 | NIF ABI + `crypto.so`, TLS, SSH |
| `lib/mnesia/test`, `lib/inets/test`, `lib/runtime_tools/test`, `lib/tools/test`, `lib/os_mon/test`, `lib/sasl/test`, `lib/asn1/test`, `lib/eunit/test`, `lib/common_test/test` | 2, 12, 11, 13, 5, 7, 4, 1, 48 | Everything else in the distribution |

How it will run:
- Build the test suites once from `ref/otp-29` with `make release_tests` (target in `Makefile.in`) into `ref/otp-29-tests/` (git-ignored). This compiles the suites and their data directories against OTP 29.1.1.
- `tests/otp/run.py --runtime erts|arinsal --suite <dir or SUITE> [--case …]` runs `ct_run` with the chosen `erl` (for Arinsal: the `erl` shim first in `PATH`), collects the Common Test result logs and writes `tests/otp/results/<runtime>.json` (per test case: ok / failed / skipped + reason).
- `tests/otp/expected.toml` records, per test case, the erts baseline on this machine and any accepted difference (with a link to `docs/differences.md` and a reason). Anything not listed must match erts.
- Dashboard: `tests/otp/report.md` generated after each run — pass rate per application, newly failing cases, newly passing cases.
- Order of adoption: `erts/emulator/test` and `lib/stdlib/test` first (they exercise exactly what stages 1–3 build), then `lib/kernel/test`, `lib/compiler/test`, then the rest.

## Layer 5 — Elixir test suite

- Clone Elixir `v1.20.4` into `ref/elixir-1.20.4` (git-ignored), build it on erts once, then run `make test` (or the per-app ExUnit suites: `elixir`, `ex_unit`, `mix`, `iex`, `logger`, `eex`) with Arinsal's `erl` first in `PATH`.
- `tests/elixir/run.py` compares ExUnit results per test between runtimes and writes the same kind of JSON/report as layer 4.

## Layer 6 — End-to-end projects (`tests/e2e/`)

The public API is proven when real projects' own test suites pass on Arinsal exactly as on erts.

Layout:

```
tests/e2e/
  projects.toml        # manifest: one entry per project (see below)
  run.py               # runner
  results/             # git-ignored raw results
  report.md            # generated summary
  cache/               # git-ignored: cloned sources, deps, _build
```

Manifest entry (per project): git URL, **pinned tag/commit** (never "latest"), language (Elixir/Erlang), build tool (`mix` / `rebar3`), external services needed (e.g. PostgreSQL), environment variables, test command, per-test expected failures on erts (upstream flakiness) with reasons.

Runner flow per project:
1. Clone at the pinned ref into `cache/`, fetch dependencies and compile **on erts** (network access, hex, compiler all on the reference runtime).
2. Start required services (PostgreSQL via Homebrew or a container; ports and credentials from the manifest).
3. Run the test command on erts, then on Arinsal (same `_build`, Arinsal's `erl` first in `PATH`).
4. Compare per test (ExUnit `--formatter` JSON output / Common Test logs), write `results/<project>-<runtime>.json`, update `report.md`.
5. Kill every node and service it started.

Initial project list (pinned versions to be chosen when the layer is enabled; ordered by the stage that can support them):

| Stage | Project | What it exercises |
|---|---|---|
| 4 (pure) | Jason, Telemetry, Decimal, NimbleParsec, StreamData | Maps, binaries, bit syntax, protocols, compile-time code |
| 4 | GenStage, Broadway (without external queues) | Processes, back-pressure, supervisors |
| 4 | `syn` | Process registry, ETS, monitors (and distribution in stage 5) |
| 4 | Phoenix.PubSub (local adapter) | Registry, ETS, message fan-out |
| 5 | Ranch, Cowboy | `gen_tcp` over our `inet` port emulation, `{packet, http}`, acceptors |
| 5 | Bandit, Plug, Thousand Island | HTTP/1.1 and HTTP/2 servers, `ssl` |
| 5 | Mint, Finch | HTTP clients, TLS |
| 5 | Postgrex, Ecto SQL | TCP + binary protocol parsing, connection pools; needs PostgreSQL |
| 5 | Phoenix (+ LiveView test suite) | The full web stack |
| 5 | Mnesia (OTP) multi-node tests, `libcluster`, Horde, Phoenix.PubSub with PG2 adapter | Distribution, `epmd`, TLS distribution |
| 5 | Oban | Postgres-backed job processing under load |

Acceptance for a project: every test that passes on erts passes on Arinsal, and nothing that fails on erts starts failing differently. A project counts as supported only then.

## What runs where, and when

| Now | After stage 3 | After stage 4 | After stage 5 | Stage 6 |
|---|---|---|---|---|
| Layers 1–3 (every commit, `tools/check.sh`) | + layer 4 for `erts/emulator/test`, `lib/stdlib/test`, `lib/kernel/test` | + layer 5, + layer 6 pure-Elixir and process-heavy projects | + layer 6 networking, databases, Phoenix, distribution; the rest of layer 4 | + layers 7–8; all layers on every merge; target 100% (minus documented differences) |

## Not now

None of layers 4–8 is implemented or run yet. The first concrete tasks when stage 3 lands: build `release_tests`, write `tests/otp/run.py`, record the erts baseline, then run `erts/emulator/test` on Arinsal. The e2e manifest and runner are written when stage 4 lands.
