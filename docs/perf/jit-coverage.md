# Where time goes in the baseline JIT

Date: 2026-09-26. Apple M1 Pro, Rust 1.98.1 release build, OTP 29.1.1,
Elixir 1.20.4-otp-29. This is a performance measurement of the existing
Cranelift tier and its one-instruction interpreter helper, not a backend
decision. The ABI constraints in [the baseline ADR](../arch/adr-baseline-backend.md#contract-to-preserve-during-jit_cov1)
apply to every proposed lowering below.

## Method and coverage counters

`ARINSAL_JIT_STATS=1` now reports distinct entered function bodies, entry
events, successful/rejected compilations, compile time, code bytes, native
templates executed, interpreter-helper instructions, ordinary interpreter
instructions, helper calls by *all* opcodes, helpers that bailed before the
op, and native entry/exit transitions. A resolved `Instr` is the unit; fused
instructions and BIF work can represent more than one semantic operation.
Function counts are per VM instance; a module reload can reset its entry
slots. Transition counts are native invocations, not every helper call.
`ARINSAL_JIT_TIME=1` enables separate callback timers without native template
counting. Both switches are off in normal use.

The full command was `ARINSAL_DEMO_DIR=<checkout> ARINSAL_JIT_STATS=1 python3 tools/profile/jit_coverage.py suites`
with a checkout of [arinsal-demo](https://github.com/arinsal-io/arinsal-demo); Arinsal starts under `timeout`. It checked all 87
scenario results against erts. Cold benchmarking completed, but the warm
phase aborted at Enum pipeline with `invalid boxed subtag 0x2f` in
`crates/term/src/hamt.rs`. The same default setting had completed all 12
suites in *separate* `make compare QUICK=1 SUITE=<suite>` runs in the
continuation worktree. A repeat of the pure suite on the final rebuilt
binary also passed its result check and cold phase, then aborted at the
warm Enum pipeline. Repeating pure without `ARINSAL_JIT_STATS` hit the same
abort, so it is not confined to the counter build. The per-suite warm table
below comes from the earlier
successful runs and is conditional on avoiding this warm-phase abort.
Their independent process startup is counted 12 times;
totals are useful for opcode mix, not the throughput of a single full run.
The fresh full run recorded 16.6% native / 3.4% helper / 79.9% interpreter
instructions during the 87-result check, and 38.8% / 6.7% / 54.5% across
all cold benchmarks. It spent 866 and 778 ms compiling, respectively.

Instrumenting every native template adds a host callback and changes timing.
Use instruction counters for *coverage*, uninstrumented runs for kernel
speed, and the separate sampler for CPU attribution. Benchee quick mode uses
0.15 s measurement and 0.05 s warmup per job, with no warmup for cold jobs.

## Default-threshold warm suites

The default entry threshold is 1,000. `Entered` and `compiled` count
distinct bodies in each suite process, while instruction shares count dynamic
execution. No compilation attempt was rejected in these runs.

| Suite | Entered | Compiled | Inline native % | Helper % | Interpreter % | Native enters / leaves | Compile ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| pure | 2,240 | 34 | 77.6 | 0.9 | 21.4 | 132,043 / 132,043 | 263.7 |
| maps | 3,395 | 86 | 26.7 | 6.7 | 66.6 | 868,937 / 868,937 | 229.1 |
| lists | 3,149 | 13 | 26.6 | 4.2 | 69.2 | 110,141 / 110,141 | 12.6 |
| text | 2,321 | 31 | 16.5 | 3.4 | 80.2 | 121,218 / 121,218 | 31.9 |
| binary | 2,708 | 36 | 15.8 | 5.1 | 79.1 | 332,147 / 332,040 | 33.6 |
| tuples | 912 | 2 | 44.4 | 10.1 | 45.5 | 109,111 / 109,111 | 1.5 |
| control | 2,657 | 18 | 23.4 | 1.3 | 75.3 | 123,181 / 123,181 | 66.0 |
| processes | 2,961 | 215 | 19.3 | 3.7 | 77.0 | 494,063 / 494,063 | 681.7 |
| ets | 1,964 | 9 | 19.6 | 3.4 | 77.1 | 70,786 / 70,786 | 7.7 |
| cache | 4,137 | 26 | 23.0 | 2.1 | 75.0 | 122,213 / 122,213 | 73.3 |
| work | 4,340 | 215 | 17.7 | 3.7 | 78.6 | 484,993 / 484,761 | 693.8 |
| json | 2,151 | 24 | 22.7 | 3.2 | 74.1 | 229,585 / 229,585 | 71.9 |
| **Sum of separate runs** | **32,935** | **709** | **29.3** | **3.9** | **66.8** | **3,198,418 / 3,198,079** | **2,166.8** |

The summed instruction denominator is 89,946,228: 26,348,064 inline,
3,480,937 through the helper, and 60,117,227 in the interpreter outside
the tier. Of the 32,935 entered bodies across independent runs, only 709
(2.2%) compiled. There were 97,589 depth-related helper bails. Native exits
can terminate a slice without returning to interpreter dispatch, so entry
and leave counts need not be equal.

### Top 30 helper opcodes across the 12 warm suites

The share denominator is 3,480,937 executed helper instructions. Bails are
reported separately and are not included in these opcode counts.

| Rank | Opcode | Calls | Helper share % | Rank | Opcode | Calls | Helper share % |
| ---: | --- | ---: | ---: | ---: | --- | ---: | ---: |
| 1 | `call_fun` | 599,753 | 17.23 | 16 | `bs_match` | 44,450 | 1.28 |
| 2 | `maps_bits` | 420,118 | 12.07 | 17 | `select_tuple_arity` | 28,493 | 0.82 |
| 3 | `call` | 344,368 | 9.89 | 18 | `make_fun3` | 26,606 | 0.76 |
| 4 | `is_map` | 323,356 | 9.29 | 19 | `apply` | 25,472 | 0.73 |
| 5 | `call_ext` | 297,406 | 8.54 | 20 | `bs_start_match3` | 23,288 | 0.67 |
| 6 | `specialized` | 246,846 | 7.09 | 21 | `try` | 20,854 | 0.60 |
| 7 | `call_ext_only` | 224,181 | 6.44 | 22 | `is_function` | 15,275 | 0.44 |
| 8 | `call_only` | 161,966 | 4.65 | 23 | `is_atom` | 11,981 | 0.34 |
| 9 | `is_lt` | 143,185 | 4.11 | 24 | `is_list` | 10,714 | 0.31 |
| 10 | `bif2` | 128,749 | 3.70 | 25 | `update_record` | 10,297 | 0.30 |
| 11 | `gc_bif2` | 94,381 | 2.71 | 26 | `gc_bif1` | 6,415 | 0.18 |
| 12 | `is_function2` | 93,886 | 2.70 | 27 | `try_end` | 6,308 | 0.18 |
| 13 | `call_last` | 56,840 | 1.63 | 28 | `gc_bif3` | 4,509 | 0.13 |
| 14 | `move` | 51,949 | 1.49 | 29 | `is_eq_exact` | 4,271 | 0.12 |
| 15 | `select_val` | 49,682 | 1.43 | 30 | `bif1` | 2,630 | 0.08 |

The opcode name `specialized` is a resolved-instruction umbrella and needs
subtype counters before choosing its lowering. `call_fun` accounts for
53,980 of the 97,589 bails; `call_ext` 20,321 and `call` 18,005. Those
bails cause a transition without executing the requested opcode in the
helper.

## Low threshold and kernel ceiling

`ARINSAL_JIT_THRESHOLD=10` checked all 87 demo results against erts. During
that check it compiled 2,728 of 4,552 entered bodies and executed 41.1%
inline / 7.9% helper / 51.0% interpreter (compile time 4,549 ms). At the
default threshold the full check had compiled 216 of 4,389 and executed
16.6% / 3.4% / 79.9%. Lowering the entry threshold therefore exposes much
more native code, but still leaves about half the dynamic work outside the
tier. The threshold-10 full compare completed cold benchmarking: 1,189 of
3,312 entered bodies compiled, with 43.8% / 3.5% / 52.7% shares and
2,358 ms compilation. Its warm phase hit the same `invalid boxed subtag`
abort at Enum pipeline as the default full run. Threshold 1 and 2 failed
during Mix startup in the continuation runs;
threshold 5 aborted in term handling. These are the known low-threshold Mix
correctness problem, not performance data. `ARINSAL_JIT=always` was not used
for Mix: it can pass a bad argument to `Elixir.Access` from
`Mix.PubSub.Subscriber.start_link/1`. This report does not investigate that
correctness bug.

For isolated code, `tools/profile/jit_coverage.py kernels --runs 5` compiled
the same `kernels.erl` for both runtimes and checked all results against
one-shot erts. These are medians from five uninstrumented executions; the
unit is one loop step, input element, recursive fib call, tuple update, or
matched byte, respectively. Values in parentheses are **ns per counted BEAM
op equivalent**, using the dynamic counts in the earlier
[execution survey](execution-survey.md). They include calls, allocation,
GC, and BIF work, so are not an isolated dispatch latency.

| Kernel | JIT off ns/unit (ns/op) | Default ns/unit (ns/op) | Threshold 1 ns/unit (ns/op) | erts ns/unit (ns/op) | Earlier survey forced ns/unit |
| --- | ---: | ---: | ---: | ---: | ---: |
| tail, 200k | 32.785 (8.20) | 32.805 (8.20) | 35.390 (8.85) | 2.935 (0.73) | 33.65 |
| list map/fold, 20k | 2,783.500 (89.07) | 2,846.300 (91.08) | 3,049.700 (97.59) | 44.550 (1.43) | 1,800.35 |
| fib(22), 57,313 calls | 54.717 (7.30) | 35.193 (4.69) | 33.832 (4.51) | 6.560 (0.87) | 32.30 |
| tuple, 50k | 102.200 (14.60) | 100.720 (14.39) | 113.800 (16.26) | 7.640 (1.09) | 101.44 |
| byte match, 80k | 70.662 (8.57) | 70.537 (8.55) | 104.888 (12.71) | 7.000 (0.85) | 72.14 |

Threshold 1 helps fib 4% versus default and 38% versus JIT off. It slows
tail 8%, list 7%, tuple 13%, and byte match 49% versus default. The
threshold-1 instruction shares explain why: tail is still 98.0%
interpreted because its long loop enters only once and cannot OSR; list is
73.1% inline / 5.0% helper / 21.9% interpreter; tuple is 28.4% / 4.7% /
66.9%; byte match is 12.2% / 18.7% / 69.1%. The earlier survey used a
different compiler coverage state; the list regression also appears with
JIT off and cannot be assigned to this JIT from these data.

The same standalone demo functions at 400 repetitions, with three
uninstrumented runs per mode, show that early tiering is not a speed ceiling
for these call-heavy workloads. All modes returned the same values as erts.

| Scenario | JIT off median ms (range) | Default median ms (range) | Threshold 1 median ms (range) |
| --- | ---: | ---: | ---: |
| Enum pipeline | 570.6 (568.2–571.5) | 689.4 (681.6–690.8) | 705.0 (699.3–713.1) |
| Map.put 1k | 502.4 (498.5–509.8) | 563.2 (552.6–567.3) | 562.2 (558.8–570.1) |

Threshold 1 is about 24% slower than JIT off for Enum and 12% slower for
Map.put in this pass. It increases native instruction coverage without
removing the helper, call, and interpreter costs below.

## Two scenario CPU attributions

The continuation run used macOS `sample` at 1 ms for 3 seconds on an
*uninstrumented* threshold-1 Arinsal process repeatedly invoking each demo
function. `tools/profile/jit_sample.py` classifies exclusive active-worker
samples by stack. It excludes the waiting CLI thread. This is a statistical
and symbol-based classification; `sample` sees generated code as an unknown
binary, and allocation reached from calls can cross category boundaries.
The two functions returned `751500` and `{1000,1,1000}`, equal to erts.
The saved samples precede the final cleanup that removed two unused
thread-local reads when timing is off. A repeat `sample` attempt on the final
binary was denied by macOS (`cannot examine process`); the timer runs below
and final uninstrumented kernel runs succeeded.

| Scenario | Active samples | Inline native | Helper entry/exit/sync | Interpreter, including helper semantics | Call and tier dispatch | Runtime: BIFs, map/heap/alloc/GC |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Enum pipeline | 2,225 | 8.9% | 4.2% | 43.6% | 30.6% | 12.7% |
| Map.put 1k | 2,267 | 2.1% | 1.1% | 31.4% | 18.4% | 47.0% |

The call/tier bucket includes repeated environment lookups at function
entry; `__findenv_locked` alone held 276 Enum and 279 Map top-of-stack
samples in the saved profiles. This is a measurement of dispatch overhead,
not a reason to alter the backend contract. In Map.put, persistent map work
dominates and cannot disappear just by moving its BEAM call instruction
inline. In Enum, both interpreter work and call dispatch dominate native
arithmetic.

As a cross-check, `ARINSAL_JIT_TIME=1` measured 400 calls minus a one-call
control. Its Enum delta was 1,048.6 ms: 89.4 native, 106.2 callback sync,
8.5 other helper semantics, 327.0 calls/tier, 115.5 runtime helpers, and
402.0 ms outside these hooks. Map delta was 627.6 ms: 20.5, 29.6, 4.5,
278.3, 0.2, and 294.6 ms in the same order. The outside residual contains
ordinary interpreter work, runtime work called from it, and scheduler
overhead; the sampler separates those. Timers raised Enum wall time from a
684.8 ms final-binary uninstrumented median to 1,062.5 ms and Map from
553.1 to 639.2 ms. Timer percentages are not an unperturbed CPU profile.

## Next lowerings, ranked

The helper share is the fraction of the 3.48 million warm-suite helper
instructions above, not a wall-time fraction. Expected gains below are
scenario estimates from the sampled time buckets, not measured speedups.
For example, halving all call/tier time would yield at most 18% Enum and 10%
Map end-to-end speedup by Amdahl's law. Eliminating *all* helper sync would
yield at most 4.4% and 1.1%. Real instructions and runtime semantics still
cost time, and the buckets span multiple opcodes.

| Rank | Mechanism | Measured share and evidence | Expected gain from inline lowering |
| ---: | --- | --- | --- |
| 1 | Native-to-native local, external, and fun calls; `call_fun`, `apply`, and tail calls | Local/external forms: 1,084,761 calls (31.2% of helpers). `call_fun`: 599,753 (17.2%). Together, call forms cause nearly all 97,589 bails. Call/tier is 30.6% of Enum and 18.4% of Map samples. | Largest target. Halving the sampled call/tier cost models +18% Enum / +10% Map. Preserve reductions, generations, exceptions, and frame materialization. |
| 2 | Map operations and opaque `specialized` instructions | `maps_bits`: 420,118 (12.1%); `specialized`: 246,846 (7.1%). Runtime work is 47.0% of Map samples. | A 10% reduction of the sampled Map runtime bucket models +5% end-to-end. This requires faster map semantics, not just an inline call. Split `specialized` by subtype first. |
| 3 | Moves, tests, branches, and arithmetic | `is_map`, `is_lt`, `is_function2`, `select_val`, `select_tuple_arity`, and `move` alone are 690,551 helper calls; the full test/move group is 733,496 (21.1%). | Removing every helper sync is bounded at +4.4% Enum / +1.1% Map; this subset yields less unless its semantics also speed up. Keep exact BEAM term and failure behavior. |
| 4 | BIF call setup and `gc_bif` fast paths | `bif*` plus `gc_bif*`: 237,053 (6.8%). Map runtime samples are 47.0%, Enum runtime 12.7%. | A 10% reduction of all sampled runtime work would model +1.3% Enum / +5% Map; call setup alone captures less. Keep GC roots and exception PC exact. |
| 5 | Tuple/list operations and constructors | `update_record` plus the measured `get_*`/`put_*` helper names: 10,301 (0.3%); list kernel is already 73.1% native at threshold 1 but slower. | Likely below 1% from helper elimination alone; allocation and call costs need a separate measurement before adding templates. |
| 6 | Returns, `deallocate`, allocation, `test_heap` | Zero occurrences under these helper names in the warm mix. Returns and common heap checks already have native paths in covered bodies; 60.1 million instructions are outside the tier. | No measured helper-coverage gain. A later allocation fast path must preserve root maps, GC, and the shared frame ABI. |

The near-term design bottleneck is therefore entry-only tiering plus native
call boundaries, not just the count of successfully compiled functions.
Backedge tier-up/OSR is needed for one-entry loops; direct calls require a
backend-neutral continuation and state-sync contract. Neither result argues
for changing the backend on its own.
