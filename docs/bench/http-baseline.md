# HTTP service baseline

Measured 2026-09-25 on the shared macOS M1 Pro (arm64, Apple GPU T6000), Darwin 25.6.0, Go 1.25.7, Rust 1.98.1, OTP 29 / ERTS 17.1, Elixir 1.20.4, Bandit 1.12.5. This machine has 8 performance and 2 efficiency cores. macOS does not support pinning these processes to cores. The load generator and server share the machine; no other benchmark jobs ran concurrently. These numbers are for relative comparison only.

## Results

The table uses one short exploratory sweep (`2s` measured + `1s` warmup per rate), two oha workers, and a 256-connection minimum scaled up for higher rates. It records the greatest requested rate in the sweep with p99 below 10 ms, p99 at the shared 20k RPS point, the maximum sampled resident size for that endpoint, and the implementation's idle resident size. `—` means the implementation crossed the stop threshold before reaching the 20k point or did not have any measured rate below 10 ms.

| Implementation | Endpoint | Max rate, p99 < 10 ms | p99 at 20k RPS | Peak RSS | Idle RSS |
| --- | --- | ---: | ---: | ---: | ---: |
| Go | plaintext | 20k RPS | 9.182 ms | 99.7 MiB | 10.2 MiB |
| Go | json | 20k RPS | 5.482 ms | 99.7 MiB | 10.2 MiB |
| Go | work | 20k RPS | 9.354 ms | 109.3 MiB | 10.2 MiB |
| Go | echo | 20k RPS | 9.282 ms | 110.4 MiB | 10.2 MiB |
| Rust | plaintext | 10k RPS | 12.350 ms | 112.1 MiB | 2.2 MiB |
| Rust | json | 20k RPS | 7.540 ms | 112.1 MiB | 2.2 MiB |
| Rust | work | 10k RPS | 11.575 ms | 115.8 MiB | 2.2 MiB |
| Rust | echo | 20k RPS | 9.794 ms | 122.7 MiB | 2.2 MiB |
| Elixir / erts | plaintext | 20k RPS | 9.932 ms | 187.4 MiB | 96.6 MiB |
| Elixir / erts | json | 20k RPS | 5.619 ms | 197.6 MiB | 96.6 MiB |
| Elixir / erts | work | 40k RPS | 17.297 ms | 283.4 MiB | 96.6 MiB |
| Elixir / erts | echo | 10k RPS | 10.548 ms | 199.4 MiB | 96.6 MiB |

The largest rates in this table should be read as maxima within the tested set (5k, 10k, 20k, 40k, 80k), not as a finely located capacity limit. Each step lasted two seconds and the same-host generator affects tail latency. In particular, the short Elixir `/work` run already exceeded the 10 ms target at 5k RPS.

## Observations

- Go stayed below 10 ms at the 20k point on all four endpoints. Rust `/json` and `/echo` were below 10 ms there; `/plaintext` and `/work` were slightly above it.
- Elixir/ERTS `/json` also measured below 10 ms at 20k, while `/echo` was just above 10 ms. Its `/work` result was noisy: p99 rose at 20k and fell at 40k in this single short run.
- Idle RSS was 10.2 MiB for Go, 2.2 MiB for Rust, and 96.6 MiB for Elixir/ERTS. Peak RSS rose under the highest connection counts, especially for the Elixir run.
- High-rate steps show coordinated-overload effects: some 80k RPS requests were achieved far below the requested rate and had multi-second p99. The harness stopped each endpoint after p99 exceeded 50 ms.

## Commands

Smoke all services and compare response bytes:

```sh
tools/bench/http/smoke.sh
```

Reproduce the short sweep:

```sh
tools/bench/http/run.py --quick --implementations go,rust,elixir \
  --rates 5000,10000,20000,40000,80000 --duration 2 --warmup 1
```

The table above is from `tools/bench/out/http-20260925T073158Z.json`.

Run the longer oha sweep (20 seconds measured after a 10 second warmup for each rate):

```sh
tools/bench/http/run.py --implementations go,rust,elixir \
  --rates 5000,10000,20000,40000,80000 --duration 20 --warmup 10 --workers 2
```

Run the mixed k6 scenario after starting a service on the selected port:

```sh
PORT=8081 RATE=1000 DURATION=30s \
  k6 run --summary-export tools/bench/out/k6-http.json tools/bench/http/scenario.js
```

The runtime `arinsal` row is available when the repository's release shim exists at `target/release/arinsal-erl-shim/erl`; `run.py` reports a skip when it is absent. Oha's installed spelling for runtime workers is `--worker-threads`; `-w` means wait for in-flight requests at deadline in this version. JSON is emitted with `--output-format json`, and `--latency-correction` is enabled on measured steps.

Raw measurements are written to `tools/bench/out/http-<UTC timestamp>.json` and are ignored by git. Because this managed macOS environment blocks launching `ps`, the harness samples resident size and CPU time through Darwin `libproc` at 250 ms intervals, then converts CPU time using `mach_timebase_info`. It uses two oha worker threads by default (configurable to 2–4) and sets each server to four worker threads/schedulers. For comparison runs, close other apps and use the same generator settings for every implementation.
