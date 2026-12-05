# Runtime defaults on the reference machine

The reference is OTP 29.1.1 and Elixir 1.20.4-otp-29 on the M1 Pro host.
The numbers below were obtained with one-shot `erl -noshell -eval ... halt().`
on 2026-09-26. Counts can change when CPU affinity or the host changes.

| `erlang:system_info/1` key | No-flag erts value |
| --- | --- |
| `schedulers`, `schedulers_online` | 10, 10 |
| `dirty_cpu_schedulers`, `dirty_cpu_schedulers_online` | 10, 10 |
| `dirty_io_schedulers`, `thread_pool_size` | 10, 1 |
| `process_limit`, `port_limit`, `atom_limit` | 1,048,576 each |
| `ets_limit` | 8,192 |
| `min_heap_size`, `min_bin_vheap_size`, `fullsweep_after` | `{min_heap_size,233}`, `{min_bin_vheap_size,46422}`, `{fullsweep_after,65535}` |
| `max_heap_size` | `#{size => 0, kill => true, error_logger => true, include_shared_binaries => false}` |
| `message_queue_data`, `scheduler_bind_type`, `multi_scheduling` | `on_heap`, `unbound`, `enabled` |
| `time_warp_mode`, `time_correction`, `kernel_poll` | `multi_time_warp`, `true`, `true` |
| `os_monotonic_time_source` kind | `clock_gettime`, `CLOCK_UPTIME_RAW` |
| `emu_flavor`, `emu_type` | `jit`, `opt` (D6) |

`erlang:system_info(stack_size)` raises `badarg` on this release. Stack size
reported through `process_info(Pid, stack_size)` is a memory observation under
D2; multiply words by `erlang:system_info(wordsize)` to compare bytes.

## Arinsal environment switches

These are source-level switches, not emulator `+` flags. An unset switch is the
normal default. Diagnostics and test probes have no intended program effect.

| Switch | Unset default | Effect when set |
| --- | --- | --- |
| `ARINSAL_JIT` | `1` | `0` disables JIT; `always` uses threshold 1. |
| `ARINSAL_JIT_THRESHOLD` | `1000` | Positive JIT hot-entry threshold. |
| `ARINSAL_OPT` | unset | `1` enables the optimizing tier. |
| `ARINSAL_OPT_FORCE_DEOPT` | unset | Forces optimizing-tier deoptimization. |
| `ARINSAL_JIT_TRACE` | unset | Prints JIT diagnostics. |
| `ARINSAL_TRACE_BOOT` | unset | Prints boot diagnostics. |
| `ARINSAL_VALIDATE` | unset | `1` enables debug term validation. |
| `ARINSAL_OTP_ROOT` | unset | Overrides OTP library root. |
| `ARINSAL_ELIXIR_ROOT` | unset | Test loader override for Elixir root. |
| `ARINSAL_DIFFTEST_UNSCHEDULED` | unset | Differential test scheduling mode. |
| `ARINSAL_CASES` | unset | Differential test case count. |
| `ARINSAL_ZLIB_CASES`, `ARINSAL_ZSTD_CASES` | unset | Compression test case counts. |
| `ARINSAL_TEST_DUMP`, `ARINSAL_TEST_WORKER_PANIC` | unset | Test-only diagnostics and injected panic. |

The default JIT compiles the same BEAM semantics as the interpreter. The
optimizing tier is disabled by default. No Arinsal switch intentionally changes
observable term results, exceptions, or message order by default.

## Comparison harness

The Elixir comparison suite lives in the standalone [arinsal-demo repository](https://github.com/arinsal-io/arinsal-demo). Run `make compare QUICK=1 SUITE=pure` once with reference ERTS selected, then again with the asdf Arinsal runtime selected. `RUNTIME` labels each result; Mix uses the runtime found on `PATH`. The scripts save their Benchee output under the demo's `bench/out/` directory and load the erts result when comparing Arinsal.

The current Arinsal CLI applies `+S` to worker count, but its `system_info/1`
implementation does not yet read all parsed emulator flags. Until that is
connected, use the header to detect mismatched measurements and do not treat
flagged comparisons as equivalent.

## Emulator flag audit

`crates/args` recognizes the OTP launcher spellings. Parsing alone does not
configure the VM. The following accepted families have observable effects in
erts and need integration work before flagged comparisons are valid:

| Flags | Current Arinsal behavior | Required observable result |
| --- | --- | --- |
| `+S`, `+SDcpu`, `+SDPcpu`, `+SDio` | `+S` sets worker count; the others are recorded | Scheduler counts and online counts must follow the requested values. |
| `+A`, `+P`, `+Q`, `+t`, `+e` | Parsed or accepted, but resource settings stay at defaults | Thread pool and resource limits must change. |
| `+hms`, `+hmbs`, `+hmax`, `+hmaxk`, `+hmaxel`, `+hmaxib`, `+hmqd` | Parsed or accepted, but new process defaults stay unchanged | Heap and queue defaults must apply to new processes and reported settings. |
| `+C`, `+c`, `+K`, `+sbt`, `+zdbbl` | Parsed or accepted, but runtime settings stay unchanged | Time, kernel polling, scheduler binding, and distribution limit must follow flags. |
| `+ec`, `+fn*`, `+R`, `+pc`, `+pad` | Accepted without the corresponding runtime behavior | ETS compression, filename encoding, and the remaining documented behavior need review. |

`+sbwt` and allocator `+M*` options tune internal scheduling and allocation;
their exact tuning is not exposed through the default probe. The parser now
checks OTP diagnostics for invalid `+hmbs`, `+hmax`, `+hmqd`, `+hmaxk`,
`+hmaxel`, `+hmaxib`, and `+zdbbl` values. Valid values still need the
runtime wiring above.
