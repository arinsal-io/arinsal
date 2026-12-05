<!-- generated — do not edit -->
# Benchmark scoreboard

Date: 2026-09-25 · SHA: `baseline` · Versions: otp 29.1.1, erts 17.1, elixir Elixir 1.20.4 (compiled with Erlang/OTP 29), go go version go1.25.7 darwin/arm64, rust rustc 1.98.1 (48a229cea 2026-09-01)

| Benchmark | Go (kernel, RSS) | Arinsal (kernel, RSS) | erts (kernel, RSS) | Rust (kernel, RSS) | Gate | Verdict |
|---|---:|---:|---:|---:|---|---|
| bigmsg | 16.89 ms, 10.17 MiB | — | 154.81 ms, 92.11 MiB | 11.06 ms, 4.66 MiB | go | FAIL (n/a) |
| binary_parse | 62.00 ms, 132.73 MiB | — | 524.84 ms, 214.00 MiB | 17.96 ms, 130.16 MiB | go | FAIL (n/a) |
| ets | 182.19 ms, 10.00 MiB | — | 353.36 ms, 85.62 MiB | 577.33 ms, 1.75 MiB | erts | FAIL (n/a) |
| fanin | 795.36 ms, 6.53 MiB | — | 656.00 ms, 221.64 MiB | 1076.75 ms, 2.66 MiB | go | FAIL (n/a) |
| fanout | 149.56 ms, 6.58 MiB | — | 679.67 ms, 88.89 MiB | 219.80 ms, 3.47 MiB | go | FAIL (n/a) |
| fib | 33.78 ms, 3.67 MiB | — | 73.84 ms, 85.31 MiB | 30.96 ms, 1.62 MiB | go | FAIL (n/a) |
| idle | 0.00 ms, 3.62 MiB | — | 0.00 ms, 85.38 MiB | 0.00 ms, 1.62 MiB | go | FAIL (n/a) |
| map_update | 24.71 ms, 3.58 MiB | — | 651.04 ms, 90.06 MiB | 34.79 ms, 1.70 MiB | go | FAIL (n/a) |
| map_update_small | 20.32 ms, 3.53 MiB | — | 499.99 ms, 87.55 MiB | 32.91 ms, 1.64 MiB | go | FAIL (n/a) |
| nbody | 302.87 ms, 3.56 MiB | — | 1821.97 ms, 85.06 MiB | 82.18 ms, 1.66 MiB | go | FAIL (n/a) |
| pingpong | 298.40 ms, 3.69 MiB | — | 1121.29 ms, 85.42 MiB | 7705.52 ms, 2.09 MiB | go | FAIL (n/a) |
| ring | 299.74 ms, 6.55 MiB | — | 560.46 ms, 88.77 MiB | 212.47 ms, 3.45 MiB | go | FAIL (n/a) |
| tasks_100k | 85.17 ms, 259.34 MiB | — | 149.05 ms, 359.66 MiB | 52.08 ms, 27.39 MiB | go | FAIL (n/a) |
| tasks_1m | 1111.00 ms, 2567.12 MiB | — | 1638.94 ms, 2604.16 MiB | 517.11 ms, 255.00 MiB | go | FAIL (n/a) |
| trees | 1160.49 ms, 25.50 MiB | — | 480.92 ms, 132.23 MiB | 1751.15 ms, 9.75 MiB | go | FAIL (n/a) |
