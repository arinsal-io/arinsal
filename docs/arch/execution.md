# Execution engine architecture review (OTP 29.1.1)

Date: 2026-09-25; measurements revised 2026-09-26. Scope: numeric recursion,
tuple construction/checking, float loops, map and binary loops, reductions,
exceptions, tracing, and code loading. This is a design review; no production
implementation is implied by the targets.

## Decision

Build a **tiered execution engine**: retain the resolved-instruction interpreter
as the cold, compatibility, and deoptimization tier; add a small, rapidly emitted
baseline native tier for frequently entered functions; and compile hot
strongly-connected call/loop regions to typed SSA with guarded specialization,
cross-function inlining, virtual objects, and on-stack replacement (OSR).
**Baseline now** is lazy Cranelift: every resolved instruction gets a helper
path, and compilation stays off the load path
([baseline ADR](adr-baseline-backend.md)). A one-pass AArch64 baseline is a
gated prototype; production use waits on measured end-to-end A/B numbers and
the owner's approval. Cranelift remains the optimizing-tier backend either
way. Keep the optimized IR independent of the baseline emitter. Do not compile
every module at load.

The closest runner-up is interpreter plus a substantially improved
function-entry Cranelift compiler. It has fewer moving parts and already
executes fib, trees, and nbody, but separate compilation prevents the
cross-call escape analysis and scalar replacement needed for nbody; whole
function rejection keeps the map and binary loops interpreted. A load-time
whole-module Cranelift or LLVM tier removes dispatch but pays compilation and
code-memory costs for cold OTP modules and, without cross-instruction
optimization, repeats BeamAsm's numeric limitations.

The term ABI remains OTP's 64-bit tagged word. Optimized code may use raw i64
and f64 values and virtual tuples/lists *internally*. Every interpreter, BIF,
NIF, message, tracing, GC, and code-loading boundary sees ordinary terms.
This revises the performance premise of [ADR 0001](../adr/0001-term-format.md),
not its representation decision. The cold interpreter from
[ADR 0005](../adr/0005-interpreter-dispatch.md) remains useful.

## Measured update (2026-09-26)

The tables in the next section are the 2026-09-25 full-benchmark probes.
[Execution survey](../perf/execution-survey.md) and the
[baseline ADR](adr-baseline-backend.md) supersede them for coverage, microkernel
floors, and compile cost. [Runtime defaults](../perf/runtime-defaults.md):
`ARINSAL_JIT` defaults on at a 1,000-entry threshold; `ARINSAL_OPT` is unset.

Nanoseconds per unit, second paired five-run pass. Kernel time, startup
excluded:

| Kernel | erts | Go | Interpreter | Default JIT | Forced JIT |
| --- | ---: | ---: | ---: | ---: | ---: |
| Tail step | 3.56 | 0.338 | 33.59 | 33.17 | 33.65 |
| List element | 53.90 | 2.644 | 1,286.75 | 1,790.35 | 1,800.35 |
| fib(22) call | 8.65 | 1.110 | 57.91 | 34.23 | 32.30 |
| Tuple step | 7.22 | 4.532 | 102.08 | 100.10 | 101.44 |
| Byte | 7.95 | 0.503 | 72.65 | 73.95 | 72.14 |

Forced compilation compiled fib and rejected the other hot loops (list on
`MakeFun`, `CallFun`, `Select`, and generic instructions; tuple on a generic
update; binary on `CallExternal` and `BsStartReuse`). The fib gain is about
1.8× over its interpreter and still about 29× Go. List's forced-JIT regression
matches entry checks around a traversal that stays interpreted.

Installed-file `JitEngine::compile`, successful bodies only:

| Corpus | Functions compiled | Modules fully compiled | Unsupported resolved ops | µs / 1k accepted ops |
| --- | ---: | ---: | ---: | ---: |
| OTP 29.1.1 (1,356 files) | 4,940 / 103,394 (4.8%) | 0 / 1,356 | 71,892 / 2,169,051 (3.3%) | 34,076 (39,819 ops) |
| Elixir 1.20.4 (578 files) | 1,201 / 18,300 (6.6%) | 0 / 578 | 14,011 / 426,409 (3.3%) | 32,099 (9,821 ops) |

Neither the modeled Cranelift lowering nor the modeled AArch64 emitter compiled
an actual BEAM module. On 999 straight-line adds the survey measured Cranelift
at 4,412 µs per 1,000 ops and 11,996 B, and the one-pass emitter at 14 µs per
1,000 ops and 12,024 B. The survey's 315× compile-speed ratio is that mix only.
Hand emission
improved the native model by 0–17% outside the tail case. The ADR's accepted
real-function probe (1,943 functions, 19,148 ops, 532 modules) measured
33,726 µs/1k and 71.7 B/op at the current default, and 26,284 µs/1k and
145.0 B/op with Fastalloc.

Observed command wall, ms (OTP / current Arinsal JIT / interpreter-only):
`elixir -e ':ok'` 319.9 / 504.4 / 488.6; `mix test` 569.2 / 5,474.3 / 4,959.6;
`mix compile --force` 869.2 / 7,724.0 / 6,772.2. Projected eager Cranelift over
all loaded ops, including preloaded: `erl` boot 8.18 s (242,526 ops; OTP wall
176.4 and 180.4 ms), elixir 16.84 s, `mix test` 23.78 s, force compile 22.36 s.
Lazy hot-body lower bounds are at least 0.16 s, 2.04 s, and 2.81 s on the three
Elixir commands. `mix test` current-JIT runs ranged 4.86–7.05 s versus
4.38–5.37 s with `ARINSAL_JIT=0`; force compile ranged 7.65–10.04 s versus
6.67–6.87 s. The ADR records that this subset JIT did not improve those short
commands.

The [memory survey](../perf/memory-processes-survey.md) table measured a direct
caught throw at 3,394 ns versus erts 55 ns, a conditional throw at 1,442 ns
versus 28 ns, and the same path without a throw at 559 ns versus 12 ns. The
~883 ns matched delta covers throw dispatch and any trace construction.
`make_ref` was 414 ns versus erts 10 ns, against a 4.2 ns atomic-plus-term
prototype. Exception paths need the same native coverage as the arithmetic
loops. A later block at load average 12.74 measured the direct throw at
3,719 ns versus erts 58 ns; the survey's quieter comparison block was
3,414 ns versus 54 ns.

The Go kernel targets later in this page stay as published. The survey says to
re-measure them with production helper semantics before changing them.

## Evidence and measurement

Commands were run on the M1 Pro with the release CLI built by
cargo build --release -p arinsal-cli. The full comparison was:

    python3 tools/bench/compare.py --runtimes go,arinsal \
      --bench fib,trees,nbody,map_update,map_update_small,binary_parse \
      --runs 3 --warmup 1 --cooldown 0 \
      --output tmp/execution-baseline.json

These are **local measurements**, not published benchmarks. Each kernel number
is the median of three separate invocations; wall and RSS are measured in
other invocations. The host load average was 20.12 and wall-time CV was
15.7–34.1% for several Arinsal cases, so use large ratios and the repeated
targeted probes as directional evidence, not precise rankings. The task brief's
Go baselines differ slightly; all final gates require a quiet, paired five-run
rerun. RSS is peak process RSS in MiB.

| Work (count) | Go kernel / RSS | Arinsal kernel / RSS | Arinsal kernel per unit |
| --- | ---: | ---: | ---: |
| fib(35), 29,860,703 calls | 31.7 ms / 3.6 | 158.5 ms / 5.6 | 5.31 ns/call |
| trees(18), 66,759,344 Go-equivalent nodes | 1243.5 ms / 25.7 | 3935.8 ms / 83.5 | 59.0 ns/node-equivalent |
| nbody(2M), 20M pairs | 313.0 ms / 3.6 | 2107.3 ms / 11.7 | 105 ns/pair |
| map_update, 4M updates | 25.0 ms / 3.7 | 2111.4 ms / 7.2 | 528 ns/update |
| map_update_small, 4M updates | 21.4 ms / 3.5 | 1965.8 ms / 6.6 | 491 ns/update |
| binary_parse, 131,072 frames / 128.5 MiB stream | 61.9 ms / 132.7 | 3850.7 ms / 264.1 | 29.4 us/frame |

The unusually high binary_parse kernel sample is noisy. A fresh single
ARINSAL_STATS probe took 2418 ms (18.4 us/frame), still 39 times Go. The
trees result includes a slow high-load sample; a fresh probe took 3989 ms.
The local Go fib probe repeated five times at 31.95–32.30 ms; JIT Arinsal
was 154.31–155.64 ms and interpreter-only Arinsal was 660.15–662.75 ms.
This establishes that native compilation removes much dispatch, yet still
needs about a fivefold gain to reach Go. The 36.8 ms Go figure in the task
brief is a less strict gate than the current local 32.1 ms.
Single gtime probes measured Arinsal idle at 3.5 MiB with JIT disabled,
3.8 MiB with JIT enabled, and fib at 5.6 MiB with JIT versus 3.5 MiB
without it. The compiler/runtime memory budget is therefore a separate
gate, even if generated code becomes fast.

The CLI's ARINSAL_STATS counters provide **measured wall fractions for GC**
in fresh single runs, not sampled CPU attribution:

| Path | Kernel ms | GC ms / fraction | Residual if GC were free | What the residual contains |
| --- | ---: | ---: | ---: | --- |
| fib JIT | 155 | 0 / 0% | 155 | native calls, tagged arithmetic, reductions, entry/exit |
| trees JIT | 3989 | 985 / 24.7% | 3004 | tuple build/check, calls, interpreter library work |
| nbody JIT | 2254 | 300 / 13.3% | 1954 | boxed tuples/floats, calls, checks, virtualizable work |
| nbody interpreter | 19079 | 860 / 4.5% | 18219 | dispatch dominates; high host contention affected wall |
| map_update | 2114 | 987 / 46.7% | 1127 | persistent map operations and interpreted call loop |
| binary_parse | 2418 | 36 / 1.5% | 2382 | binary match/list creation/sum/general dispatch |

GC time is collected inside the process; subtraction only establishes a
best-case lower bound for the **unchanged remaining code**, not a forecast
for a redesigned collector. Instrumentation itself can change timings.
The current frozen non-GC paths cannot win nbody, maps, or parsing by GC
tuning. For trees, even zero GC leaves 2.4 times Go's whole kernel.
The interpreter-only trees probe was 4890 ms, so its current JIT saves only
about 18% there. The JIT trace confirms mk/check/tree_loop compile, while
tree setup and library calls do not. map_loop is rejected on generic gc_bif2
and binary_parse on an external call and MapsBits; their hot loops remain in
the interpreter. The CLI counters and JIT reasons are reproducible with
ARINSAL_STATS=1 and ARINSAL_JIT=always ARINSAL_JIT_TRACE=1, respectively.

A scratch recursion cost probe at tmp/execution_fib_floor.rs was built with
rustc -O -C target-cpu=generic. Five fib(35) runs had medians of 29.3 ms
for a plain native recursive i64 function, 56.7 ms with a mutable-memory
reduction budget and small-range fallback check, and 37.1 ms when the budget
was threaded through return registers. Removing the range check from the
register-budget version did not improve its 37.0 ms median. These are
**measured prototypes**, not BEAM-compatible implementations: they omit
tracing, hot code, process switching, and real bignum fallback. They show
that a per-call accounting path alone can exceed Go's entire fib budget.
The prototype is intentionally ignored by Git and is not a production trick.

macOS sample could neither enumerate processes (sysctl operation not
permitted) nor examine a known child PID; xctrace could not write its
Instruments cache. Thus there
is no honest instruction-level CPU sample. The table above identifies GC
fractions exactly as the in-VM counter reports them and leaves other cost
as residual; it does not invent percentages for dispatch versus arithmetic.

## Comparative mechanisms

Costs in this table are either local observations above or sourced
throughput/compile results. A direct ns/op for V8, HotSpot, and LuaJIT on
these particular BEAM programs is unavailable; cross-language numbers
would conflate program representation, GC, and semantics.

| Runtime / source | Mechanism and available cost evidence | BEAM transfer and semantic constraint |
| --- | --- | --- |
| Go 1.25.7 | Ahead-of-time SSA and register ABI. The local fib kernel is 1.06 ns/call; nbody 15.7 ns/pair; maps 6.25/5.35 ns/update; parse 472 ns/frame. The fib arm64 objdump shows register argument R0, two direct calls, one stack/preemption guard at entry, and no heap operation. Escape analysis keeps the five-body nbody slice local; SSA can prove bounds. Sources: [bench.go](../../tools/bench/vs-go/bench.go), ref/go-1.25.7/src/cmd/compile/internal/escape/escape.go:182, src/cmd/compile/internal/ssa/prove.go:1248, src/runtime/proc.go:6495–6520, src/runtime/preempt.go:293–310. | Numeric machine values and local storage can be matched; Erlang still requires tagged heap values at observable boundaries, exact exceptions, and reduction accounting. Go's stack-guard preemption is not a replacement for an exact BEAM reduction count. |
| OTP 29 BeamAsm | Load-time per-instruction native emission removes dispatch and uses BEAM X/Y storage. It does little cross-instruction optimization; call/return reduction checks remain. The task brief gives about 600 ms for fib, roughly 20 ns/call and **16.3 times** its 36.8 ms Go baseline. Sources: [BeamAsm design](https://www.erlang.org/doc/apps/erts/beamasm.html), OTP 29 source erts/emulator/beam/jit/arm/instr_call.cpp:45–68 and instr_arith.cpp:35–70. | Nearly direct semantic transfer, but memory X operands, tagged arithmetic, boxed floats, no call-region scalar replacement, and reduction/stack machinery explain the gap. The brief's “about 4×” applies approximately to **Arinsal versus Go** (166/36.8 = 4.5), not BeamAsm versus Go; it conflicts with the supplied BeamAsm timing. |
| V8 Sparkplug / Maglev | Fast bytecode-to-native baseline preserves frame shape; Maglev builds typed SSA with guards, deopt frame state and unboxed representations. V8 reports Sparkplug 5–15% end-to-end gains in its own browsing workloads and Maglev compile cost about 20x Sparkplug but 10–100x faster than its top tier; these are **cited relative results**, not ns/op for BEAM. Sources: [Sparkplug](https://v8.dev/blog/sparkplug), [Maglev](https://v8.dev/blog/maglev), [V8 2023](https://v8.dev/blog/holiday-season-2023). | Applicable if every optimized PC has a BEAM state map. V8's JS value/exception rules are not reusable; tracing and hot code need additional generation guards. |
| HotSpot JVM | Interpreter, fast C1, optimizing C2 with profiling; escape analysis and scalar replacement plus safepoint/deopt maps. No comparable ns/op here; Oracle reports tiering improves startup and peak behavior rather than a per-call bound. Sources: [tiered compilation](https://docs.oracle.com/en/java/javase/12/vm/java-hotspot-virtual-machine-performance-enhancements.html), [OpenJDK escape analysis](https://cr.openjdk.org/~cslucas/escape-analysis/EscapeAnalysis.html). | Object virtualization and materialization transfer; BEAM's per-process moving heap and code purge require process-local root and generation metadata. |
| LuaJIT 2.1 | Hot-loop traces, side exits, SSA optimizations including allocation sinking, bounds-check removal, and loop hoisting. Defaults include 56 iterations to detect a hot loop and 10 exits for side traces (cited thresholds, not ns/op). Sources: [LuaJIT options](https://luajit.org/running.html), [LuaJIT overview](https://luajit.org/luajit.html). | Attractive for nbody's small-list recursion and binary fusion. Pure trace recording alone can fail on branching recursion such as fib and complex exceptions; use region SSA with side exits and direct call compilation. |
| Koka / Perceus | Reuse analysis permits an unaliased functional value to be updated in place and copies when persistence is needed. Its paper reports tree insertion within 10% of mutable C++ on its benchmark (cited relative result, not a BEAM ns/op). Source: [Perceus paper](https://xnning.github.io/papers/perceus.pdf). | This motivates a guarded transient map. BEAM bytecode has no Koka ownership type, so last use of one register alone cannot prove that a map is unaliased in tuples, closures, messages, or another X/Y slot. Avoid a global per-object reference count without a separate cost study. |
| Cranelift versus LLVM | Cranelift targets quick JIT compilation; its maintainers cite about one order of magnitude faster code generation than equivalent LLVM in a published comparison, with less aggressive optimization. No equivalent BEAM ns/op is published. [Cranelift project](https://cranelift.dev/). Current nbody(100) with forced JIT took 10.8 ms including compilation on this host. | Keep backend replaceable. Cranelift's compiler pages contribute to the current 5.6 MiB fib RSS; whole-module LLVM-at-load is especially implausible for a 20–30 ms map gate. |

BeamAsm's own description explicitly says X and Y arrays retain interpreter
shape and that cross-instruction optimization is limited. Its arm64 small-int
arithmetic fast path still tests tags and branches to generic arithmetic
(instr_arith.cpp:35–70); emit_return checks FCALLS (instr_call.cpp:45–68).
This is the architectural difference from Go's register-resident i64 fib.
OTP's Type metadata can eliminate some guards, but it cannot by itself
promote heap tuples across calls or eliminate FP boxes.

## Runtime representation and calling convention

| Choice | Decision |
| --- | --- |
| OTP tag word | Keep as the only materialized Term. Small integers are 60-bit signed values here (crates/term/src/lib.rs:48–50); floats are boxed with FLOAT_SUBTAG (OTP erl_term.h:70–159). It preserves heap, ETF, NIF, comparisons and GC APIs. |
| Global NaN boxing | Reject. It sacrifices small-int range or NaN payload space, changes every term traversal and NIF interface, and does not remove float boxing across call/loop boundaries unless the compiler already tracks unboxed values. Ordinary FP operations are handled as f64 in SSA instead. |
| Global pointer tagging with unboxed floats | Reject as a universal one-word format: a full f64 plus arbitrary pointer/atom/small-int variants cannot all fit without NaN boxing or an extra word. A 16-byte variant would worsen RSS. |
| Native values | Optimize a tagged small-int to i64 only after Type-informed and/or runtime shape/range guards. Hoist a guard to region entry where valid; produce bignum via cold fallback on overflow. Keep float FR/SSA values as f64, preserve BEAM operation order, explicit finite/badarith checks, and avoid FMA unless OTP produces the same result. |
| X and Y | Baseline keeps X in memory for easy interoperability. Optimized regions assign live X values to SSA/machine registers; Y and continuation are logical BEAM locations described by deopt maps. Flush only at exits, safepoints, and observable BIF calls. The current JIT holds at most 16 X SSA values, but flushes X/FR/Y around native calls (crates/jit/src/lib.rs:24, 2250–2305). |
| Stack | Use direct native calls for short compiled activation chains, with per-PC stack/root maps and bounded native depth. Keep the process stack as the authoritative materialized BEAM stack on yield, GC, interpreter transfer, NIF/BIF, tracing, and exception. A yield unwinds native frames into BEAM continuations; OSR can resume compiled code later. Do not leave a scheduler's native stack attached to a suspended process. Deep recursion falls back before native stack exhaustion. |

The loader already parses Type and retains per-operand entries
(crates/beam/src/lib.rs:144–162, 613–666;
crates/loader/src/lib.rs:187–188, 334–338). The current JIT uses
the table for a tuple proof (crates/jit/src/lib.rs:1470–1476),
but its numeric arithmetic still checks tags and overflow per operation
(lib.rs:2688–2748). Treat Type as a hint/loader-verified proof, never as a
reason to skip a guard on data received from another process, a NIF, or
new code. A speculative region carries a guard at every entry path and
a map that reconstructs all terms and virtual objects on side exit.

## Reductions, observability, and code generations

Charge the same logical reduction units at the same BEAM events as OTP 29.
Track the remaining budget in a dedicated native register across an
optimized call region, but record exact counts at each observable
boundary. Poll at every call or bounded backedge unless a proved block
can reserve a known number of reductions and deopt before the budget is
crossed. Merely polling every several thousand operations is not enough:
process_info(Pid, reductions) reads the current process count in OTP
(erts/emulator/beam/erl_bif_info.c:2114–2120). A competing scheduler may
request a safepoint; a running process must publish an exact count before
that query completes. Unlike Go's async preemption, BEAM yield points
affect process ordering. Validate counts and scheduling with OTP using
generated multi-process tests, including busy recursive loops.

There must be no implicit exception edge that loses the offending BEAM
instruction or the call chain. Each optimized instruction that can fail
has a cold path carrying its BEAM PC and operands to the existing
exception machinery; virtual frames are materialized before a catch or
stacktrace. Observe exact error class/reason/stack location and
backtrace_depth behavior. On trace/breakpoint enable, invalidate optimized
entries and handshake running processes at bounded safepoints; compile
traced functions through the baseline or interpreter. process_info(memory,
heap_size, stack_size, current_stacktrace) needs virtual-state accounting
or forced materialization. Exact OTP memory/heap-size numbers are a
**contract blocker** for allocation elision: virtual objects do not occupy
the heap, and even an unoptimized collector with different sizing will
report different bytes. If byte-for-byte OTP resource counts are required,
implement a virtual shadow allocator that reproduces OTP allocation/GC
decisions before enabling scalar replacement; otherwise the supervisor
must explicitly amend that part of the compatibility contract. The numeric
reduction count remains an exact target.

Code-loading preparation can compile off-thread without blocking running
code, but publication must switch the active export generation atomically.
Local calls from old native code stay in that generation; external calls
resolve through the current export table. Every native frame, inlinee,
OSR point, and deopt recipe pins its module generation so soft_purge can
find old-code references; hard purge must force a safepoint/deopt or
follow OTP's termination behavior. Native pages are reclaimed only after
the old generation has no frame/reference through the epoch scheme of
[ADR 0011](../adr/0011-epoch-reclamation.md). This extends
[ADR 0012](../adr/0012-code-versions.md) and follows OTP's
erts/emulator/internal_doc/CodeLoading.md:30–55, 90–150. The present
module-ID and raw function-pointer cache in
crates/vm/src/jit_hook.rs:15–166 is not generation-aware.

## Cost model and falsification gates

The following are **engineering targets with wide uncertainty**, not measured
results. Counts and Go medians are from the local comparison; targets
include JIT compilation inside Vm::eval. The range is a plausible first
optimized implementation, so a range crossing Go is a material risk.
RSS requires a smaller startup baseline and a compact resident compiler,
not just faster generated code. The gate is lower median kernel **and wall**
time and lower median peak RSS than Go on a clean paired five-run test.

| Benchmark | Go local kernel / RSS | Optimized target kernel / RSS | Plausible first result | Cost assumptions |
| --- | ---: | ---: | ---: | --- |
| fib | 31.7 ms / 3.6 | 30 ms / 3.3 | 30–39 ms | 29.86M calls at at most 0.94 ns each plus 2 ms compilation; direct fast ABI, register-resident i64, native return, exact reductions. The 37 ms scratch budget prototype currently misses Go: **highest-risk gate**. |
| nbody | 313 ms / 3.6 | 280 ms / 3.4 | 250–360 ms | 20M pairs at about 12 ns, plus 20–40 ms entry/GC/compile; trace/region spans pair, advance, move, steps and virtualizes short lists/7-tuples. Hardware sqrt, same FP order; no per-pair box. |
| trees | 1243.5 ms / 25.7 | 1100 ms / 23 | 1000–1350 ms | 66.76M Go-equivalent nodes at about 13–14 ns plus 150–230 ms local GC; inline construction/check; bounded heap growth and exact roots. |
| map_update | 25.0 ms / 3.7 | 23 ms / 3.4 | 21–34 ms | 4M existing-key updates at at most 5.25 ns plus about 2 ms compilation; one guarded unique transient HAMT/table for the loop, no copy or ownership check per iteration. |
| map_update_small | 21.4 ms / 3.5 | 19 ms / 3.3 | 17–27 ms | 4M updates at at most 4.25 ns plus about 2 ms compilation; guarded compact 32-key transient index. |
| binary_parse | 61.9 ms / 132.7 | 57 ms / 131.5 | 50–75 ms | 128.5 MiB copy/stream at about 8–15 ms, byte scan plus frame decode about 38–43 ms, 2–4 ms compile; fusion of bin_to_list plus sum only under general purity/escape proof. One retained stream. |

These targets are deliberately close to Go. The fib prototype implies
that merely translating the existing JIT to a custom ABI may still lose;
the first migration gate below must demonstrate a genuine sub-32-ms
implementation with exact reduction semantics. If it does not, revise
the architecture or explicitly report that the project gate is unmet.
Similarly, map uniqueness and small-list scalar replacement must be
proved by differential tests, not recognized by benchmark names.

## Migration in parallel work packages

1. **Contract and measurement, independent task.** Pin the Go/Arinsal
   clean-host five-run results, add in-VM counters for JIT compilation,
   native/cold execution, GC, deopts, boxed-float and tuple allocations,
   map copies, binary-list bytes, and reduction polls. Record both kernel
   and wall time, RSS including any compiler helper, and exact outputs.
   Acceptance: a trustworthy breakdown for all six benchmarks and no
   regression in the existing differential suite; merge with package 3
   only when the measured fib time and RSS beat Go. This work can
   proceed beside all compiler work.
2. **Execution IR and state maps, compiler task.** Lower resolved Instr
   arrays to typed SSA regions with BEAM-PC, live X/Y/FR, virtual-object,
   GC-root, exception, and generation maps. Reuse arinsal-beam parsing,
   arinsal-loader resolution, term tags, and cold VM handlers. Keep the
   current per-function JIT as an oracle/fallback while proving round-trip
   deoptimization and OSR. Acceptance: differential generated tests for
   bignum overflow, float badarith/NaN, exception/catch/stacktrace, GC at
   every safepoint, tracing, and old-code purge; integrated with package 3,
   faster than Go on fib with time and RSS. Failure here is a stop signal
   for the numeric performance premise.
3. **Fast native call/reduction ABI, compiler/runtime joint task.** Direct
   recursive call and tail call, register-carried budget, frame maps and
   native-depth guard; remove per-call X/FR flush in proven regions.
   Acceptance: fib(35) output/exception/reduction differential plus
   kernel and wall below fresh Go (about 32 ms), RSS below 3.6 MiB.
   The scratch prototype gives a cheap rejection test before full coding.
4. **Float and virtual-object region, compiler task.** Inline across
   SCCs, keep float arithmetic in FPRs, virtualize private short tuples
   and lists, emit exact FP and materialization/deopt logic. Pair with a
   GC-root task described next; their interfaces can be specified first
   and implemented in parallel. Acceptance: nbody(2M) under Go's 313 ms
   kernel and 3.6 MiB RSS with differential values across input sizes,
   trace toggles and forced GC.
5. **Heap/root/GC support, memory task.** Precise native stack maps,
   process-local GC at safepoints, optimized bump allocation and heap
   sizing. Reuse ProcessHeap and its collector interface until root-map
   validation passes. Acceptance: trees(18) under Go's 1243 ms and
   25.7 MiB with forced collections; nbody GC roots survive every exit.
6. **Maps, independent data-structure task after ownership contract.**
   Implement a conservatively proved unique transient path and existing-key
   update, with persistent fallback for aliases, closures, sends and BIFs;
   compiler task inlines the fast table access. Acceptance: both map cases
   below Go's 25.0/21.4 ms and 3.7/3.5 MiB; alias/exception/GC
   differential tests. The current generic map handler stays as fallback.
7. **Bits/fusion, independent task after IR escape contract.** Native
   bounded cursor and proven producer-consumer fusion for binary-to-list
   and numeric fold, with deopt before any effect or exception divergence.
   Acceptance: binary_parse(128) below Go's 61.9 ms and 132.7 MiB,
   with malformed/truncated/unaligned binaries and overflow differential
   tests. Retain the general arinsal-bits implementation.
8. **Publication/observability, independent task after state-map format.**
   Versioned native code, trace epoch, purge pinning, process_info and
   exception materialization. Acceptance: concurrent hot-load/soft-purge,
   process_info and tracing differentials under forced OSR/yield/GC,
   with no stale native pointer or leaked old code; with tracing disabled,
   retain the already achieved faster-than-Go fib and nbody gates.

Work that becomes obsolete: the all-or-nothing native-subset validation,
per-function dependency ordering, 16-X fixed SSA cap, and eager flushes
around every native call in crates/jit/src/lib.rs; the
module-ID-only compiled cache and entry counters in
crates/vm/src/jit_hook.rs; the roadmap's assumption that merely
adding opcodes to early function-level Cranelift completes the JIT track.
Retain the current JIT temporarily as a correctness and performance
baseline. No active work in another worktree has been inspected, so the
supervisor should redirect overlapping JIT tasks before implementation.
The baseline choice is [adr-baseline-backend.md](adr-baseline-backend.md):
lazy Cranelift coverage first; a one-pass emitter only after end-to-end
numbers. That proposal would revise the Cranelift-only library choice in
[ADR 0018](../adr/0018-libraries.md); no production backend swap is authorized.
The process_info resource-count
conflict above also needs a supervisor decision before work package 4.

## Sources and limits

Primary local sources: [execution survey](../perf/execution-survey.md),
[baseline ADR](adr-baseline-backend.md),
[runtime defaults](../perf/runtime-defaults.md),
[tools/bench/kernels/bench.erl](../../tools/bench/kernels/bench.erl#L6),
[tools/bench/vs-go/bench.go](../../tools/bench/vs-go/bench.go#L14),
[Go analysis](../perf/go-analysis.md),
[interpreter](../../crates/vm/src/lib.rs#L593),
[JIT hook](../../crates/vm/src/jit_hook.rs#L24),
[JIT emitter](../../crates/jit/src/lib.rs#L164),
[loader Type metadata](../../crates/loader/src/lib.rs#L187),
OTP-29.1.1 erts/emulator/beam/erl_term.h:70–159,
erts/emulator/beam/jit/arm/instr_call.cpp:45–68,
erts/emulator/beam/jit/arm/instr_arith.cpp:35–70, and
erts/emulator/internal_doc/CodeLoading.md:30–150.
Roadmap §2, §9.0/§9.0.1 and plan §Architecture/§Acceleration techniques
set compatibility and performance goals; this review challenges their
assumed route, not their behavioral target.
