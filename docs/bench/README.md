# Cross-language kernel benchmarks

`tools/bench/compare.py` builds and runs the same kernels on Rust, Go, Erlang/OTP 29.1.1, and, when available, Arinsal. The Erlang functions in `tools/bench/kernels/bench.erl` are pure entry points: `bench:fib(35)` and the other exported functions return a term without I/O. `main/1` is only a command-line driver. Arinsal runs the same command line as erts, `arinsal -noshell +S 4:4 +P 2000000 -pa <ebin> -run bench main <function> <arguments...>`.

## Run

```sh
python3 tools/bench/compare.py --quick
python3 tools/bench/compare.py --runtimes rust,go,erts --runs 5 --warmup 1
python3 tools/bench/compare.py --bench fib,ring --baseline tools/bench/baseline/arm64-otp29.1.1.json
python3 -m unittest discover -s tools/bench/tests -v
```

Options: `--runtimes`, `--bench`, `--runs`, `--warmup`, `--quick`, `--cooldown SECONDS`, `--baseline FILE`, and `--output FILE`. The defaults are all four runtimes, all benchmarks, five runs, one warmup, and two seconds of cooldown. `--quick` uses smaller inputs, one run, no warmup, and no cooldown. `tools/bench/run.sh` forwards arguments to this runner. Output goes to timestamped JSON in `tools/bench/out/` and a table in `tools/bench/out/latest.md`. `tools/bench/out/` is disposable; the checked-in baseline is under `tools/bench/baseline/`.

The runner uses hyperfine for process wall time, then runs the command separately under the OS time program for kernel time and peak RSS. On macOS it uses `/usr/bin/time -l` and parses resident bytes. If macOS sandboxing blocks that program's `sysctl kern.clockrate` call, it falls back to `gtime -f %M` (KiB). On Linux it uses `gtime`. Peak RSS is an external process maximum, not Erlang heap size or an in-program snapshot. JSON contains every hyperfine wall sample and every RSS/kernel sample, command lines, versions, and machine information. The table shows median wall ± sample standard deviation, median kernel time, and median peak RSS in MiB. Ping-pong adds kernel nanoseconds per round trip. With one quick run the standard deviation is zero by definition.

The runner checks the returned checksum of every RSS sample and checks across runtimes. All results are integers except n-body; n-body compares with relative tolerance `1e-9` and absolute tolerance `1e-7` because floating-point evaluation order can differ. A mismatch is reported loudly and exits nonzero. A missing Arinsal executable, unsupported kernel, or nonzero Arinsal exit becomes `n/a` without stopping the suite. `--baseline` marks wall-time or RSS regressions above 5% in the printed table.

All runs are sequential. The runner warns when on battery, when the one-minute load average exceeds 2, and when wall-time coefficient of variation exceeds 5%. Close other CPU-heavy work for useful comparisons. `--cooldown` spaces hyperfine runs through `--prepare sleep` and separately spaces RSS runs. It can be set to zero for a faster exploratory run; record this choice with the results.

Erlang always starts with `+S 4:4` and `+P 2000000`; Go uses `GOMAXPROCS=4`; Rust Tokio creates a four-worker runtime for process/message benchmarks, while ETS uses four native threads. Sequential Rust kernels run on the calling thread. Four schedulers/threads keep the parallel benchmarks comparable. The process wall figure includes language startup and shutdown, especially visible for `idle`; the kernel figure excludes startup. The test does not pin macOS processes to CPU cores.

## Workloads

| Name | Full argument(s) | Quick argument(s) | Returned result and work |
|---|---:|---:|---|
| `fib` | 35 | 20 | Naive recursive Fibonacci value |
| `trees` | 18 | 12 | Sum of node counts in full binary trees, depths 4 through max by 2 |
| `nbody` | 2,000,000 | 10,000 | X position of body zero after five-body integration |
| `idle` | 0 | 0 | Zero; startup and exit |
| `tasks_100k` | 100,000 | 1,000 | Spawn blocked processes/tasks, release, return count |
| `tasks_1m` | 1,000,000 | 10,000 | Same at one million |
| `ring` | 1,000 processes; 2,000,000 hops | 100; 1,000 | One-token ring, return hop count |
| `pingpong` | 1,000,000 round trips | 1,000 | One request and one reply per trip |
| `bigmsg` | 200 pairs | 2 | Send a 1 MiB binary and 65,536-element integer list (roughly 1 MiB of list cells) per pair, scan list contents and await acknowledgments |
| `map_update` | 4,000,000 | 10,000 | Build 1,000 keys, update round-robin, return size plus last value |
| `map_update_small` | 4,000,000 | 10,000 | Same with 32 keys |
| `binary_parse` | 128 MiB | 1 MiB | Parse 1,024-byte length-prefixed frames, sum lengths and every payload byte |
| `ets` | 12,000,000 operations | 10,000 | Four workers, 1,000 initialized keys, one write then three reads, return operation count |
| `fanin` | 2,000,000 messages | 10,000 | 1,000 producers to one consumer; return sum |
| `fanout` | 1,000,000 messages | 10,000 | One producer to 1,000 consumers; return sum |
| `forward` | 1,500 passes | 20 | 10-process chain carries a ~0.5 MB list; Go and Rust pass a pointer, while erts copies at each hop |
| `broadcast` | 12 rounds | 2 | One sender sends a ~0.5 MB list to 1,000 receivers; Go and Rust pass a pointer, while erts copies for each receiver |

The full new workload sizes were calibrated on erts on this M1 Pro for roughly 0.3–1 second of kernel time; `bigmsg` is shorter. Fixed legacy cases `fib`, `idle`, and `tasks_100k` are also shorter. Other languages may take substantially more or less time at identical inputs.

`ets` uses an Erlang `set` table with both concurrency options enabled. Go uses `sync.Map`; Rust uses `RwLock<HashMap>`. These are the closest standard-library idioms for a concurrently accessible map, though their lock and allocation strategies differ. Rust and Go maps update in place, while Erlang maps are persistent terms. The message payloads contain the same logical values. All three versions copy the list payload on send while sharing the binary payload; the language runtimes still differ in their representation and copy costs.

## Add a benchmark

1. Add an exported integer-argument kernel to `tools/bench/kernels/bench.erl`. It must return a checksum term and do no I/O; `main/1` will invoke it by name.
2. Add the same algorithm and checksum to the dispatch in `tools/bench/vs-go/bench.go` and `tools/bench/vs-rust/src/main.rs`. Keep the timed region to kernel work and print exactly `<result>\n<name> <milliseconds>ms` from each driver.
3. Register its full and quick argument lists in `CASES` in `tools/bench/compare.py`. Prefer full arguments that take around 0.5–5 seconds on erts without exhausting memory.
4. Run `python3 -m unittest discover -s tools/bench/tests -v` and `python3 tools/bench/compare.py --quick --bench <name>`. Confirm cross-language results, then run the five-run baseline command.
