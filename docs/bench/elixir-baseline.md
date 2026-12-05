# Elixir workload baseline

Measured on the reference erts runtime on macOS, Apple M1 Pro (arm64, 10 cores), Elixir 1.20.4, Erlang/OTP 29.1.1 (ERTS 17.1), JIT enabled. Full-duration Benchee settings: 1 s measurement, 500 ms warmup, 200 ms memory measurement, and 200 ms reduction measurement per scenario. Results are single-run reference numbers; short microbenchmarks show substantial variance.

Run from a checkout of the standalone [arinsal-demo repository](https://github.com/arinsal-io/arinsal-demo):

```sh
RUNTIME=erts make compare SUITE=all
```

The tables below are the trimmed Benchee console `ips` and average columns. The complete outputs are written to the demo repository's ignored `bench/out/` directory.

## Pure

| Scenario | ips | Average |
|---|---:|---:|
| sort 1k | 271.42 K | 3.68 μs |
| Stream pipeline | 64.37 K | 15.53 μs |
| Enum pipeline | 56.12 K | 17.82 μs |
| fib 20 | 16.50 K | 60.61 μs |
| trees depth 8 | 8.35 K | 119.72 μs |
| nbody 100 | 4.37 K | 228.76 μs |

## Maps

| Scenario | ips | Average |
|---|---:|---:|
| protocol dispatch | 9550.16 K | 0.105 μs |
| small map 16 | 600.44 K | 1.67 μs |
| update loop 1k | 65.99 K | 15.15 μs |
| large map 1k | 11.23 K | 89.05 μs |
| large map 10k | 0.89 K | 1129.26 μs |

## Text

| Scenario | ips | Average |
|---|---:|---:|
| Unicode graphemes | 142.59 M | 7.01 ns |
| iodata conversion | 8.95 M | 111.72 ns |
| Unicode split and upcase | 1.06 M | 946.01 ns |
| nested inspect | 0.23 M | 4355.09 ns |
| regex scan and replace | 0.20 M | 4953.58 ns |

## Binary

| Scenario | ips | Average |
|---|---:|---:|
| parse one frame | 10.43 M | 95.90 ns |
| parse frames | 7.59 M | 131.70 ns |
| CSV line | 2.48 M | 402.53 ns |
| CRC 4KB | 0.29 M | 3446.11 ns |

## Cache

| Scenario | ips | Average |
|---|---:|---:|
| ETS cache hit | 10010.48 K | 0.0999 μs |
| cache put | 872.38 K | 1.15 μs |
| cached fetch | 837.14 K | 1.19 μs |
| cache compute miss | 592.12 K | 1.69 μs |

## Work

| Scenario | ips | Average |
|---|---:|---:|
| process fan-in 100 | 76.95 K | 13.00 μs |
| Registry pub-sub 4 | 54.08 K | 18.49 μs |
| task fan-out 8 | 39.03 K | 25.62 μs |
| GenServer 100 calls | 9.93 K | 100.70 μs |
| task fan-out 64 | 5.66 K | 176.78 μs |

## JSON

| Scenario | ips | Average |
|---|---:|---:|
| Jason encode | 425.25 K | 2.35 μs |
| Jason round trip | 226.12 K | 4.42 μs |
