# Execution engines: coverage before peak speed

Date: 2026-09-26. Reference: OTP 29.1.1 / ERTS 17.1, Elixir
1.20.4-otp-29, Rust 1.98.1, Go 1.25.7, Apple M1 Pro. This is a research
report, not a VM behavior change. The complete reproducible probes are in
[`experiments/perf/pf_exec/`](../../experiments/perf/pf_exec/README.md).

## Question 1: where is the execution floor?

The [loader](../../crates/loader/src/lib.rs) turns BEAM instructions into
fixed-size `Instr` records with resolved labels, imported call slots, side
tables, register-specific variants, and some [load-time fusion](../../crates/loader/src/fusion.rs).
The [VM loop](../../crates/vm/src/lib.rs) fetches and matches those records. It
also checks the instruction budget, publishes module and PC state, and runs
term, heap, call, and scheduling logic. The [JIT hook](../../crates/vm/src/jit_hook.rs)
observes **function entries** and defaults to 1,000 entries before attempting
compilation. A failed attempt marks a function rejected. The current
[Cranelift JIT](../../crates/jit/src/lib.rs) validates an entire function
before emitting it; one unhandled instruction or unresolved native callee
prevents compilation. The separate [optimizing tier](../../crates/opt/src/lib.rs)
is gated by `ARINSAL_OPT=1` and shares the same entry threshold. These are
observations from source, not sampled CPU attribution.

I compiled [`kernels.erl`](../../experiments/perf/pf_exec/kernels.erl) with
OTP's `erlc`, ran the exact `.beam` under erts and Arinsal, and checked equal
results. `measure.py` runs each case five times, alternating erts, Go, and
Arinsal modes. Arinsal's timer starts after loading the benchmark module;
erts uses `timer:tc` inside a one-shot node. The times are kernel times and
omit runtime startup. The machine was shared, so the ranges matter more than
small differences. The table uses the second paired five-run pass; an earlier
pass gave similar large ratios (for example tail 32.2 vs 3.0 ns, binary 69.6
vs 7.8 ns).

| Work / unit | Counted BEAM ops / unit | erts ns | Go ns | Arinsal interpreter ns | Default JIT ns | Forced JIT ns | Aggregate interpreter ns / counted op |
|---|---:|---:|---:|---:|---:|---:|---:|
| Tail counter / step (200k) | 4.00 | 3.56 | 0.338 | 33.59 | 33.17 | 33.65 | 8.40 |
| `seq → map → fold` / input element (20k) | 31.25 | 53.90 | 2.644 | 1,286.75 | 1,790.35 | 1,800.35 | 41.17 |
| fib(22) / recursive call (57,313 calls) | 7.50 | 8.65 | 1.110 | 57.91 | 34.23 | 32.30 | 7.72 |
| tuple `setelement`/`element` / step (50k) | 7.00 | 7.22 | 4.532 | 102.08 | 100.10 | 101.44 | 14.58 |
| Byte match / byte (80k bytes) | 8.25 | 7.95 | 0.503 | 72.65 | 73.95 | 72.14 | 8.81 |

The Go programs use idiomatic arrays, slices, and loops; the Erlang list and
tuple operations have different allocation and persistence semantics. Go is
therefore a useful target bound, not an equivalent-runtime comparison. The
`instr-count` build produced 800,005, 625,037, 429,842, 350,007, and 660,011
executed BEAM operation equivalents in the table's case order. The
`instr-count` feature charges an additional logical operation for some fused
instructions, so these are dynamic semantic counts rather than raw fetches.
Timings used a separate **uninstrumented** release build. The rightmost column divides total
kernel time by counted op count; it includes semantic work, calls, GC, and
helpers, so it is not a pure dispatch latency. List ran seven collections and
tuple ran 25 in the instrumented pass. No allocation count was available.

`ARINSAL_JIT_TRACE=1` explains the cold≈warm result. Forced compilation
compiled fib, but the tail wrapper awaited a local callee, list/`lists`
rejected `MakeFun`, `CallFun`, `Select`, and generic instructions, tuple rejected
a generic update, and binary rejected `CallExternal` and `BsStartReuse`.
List's forced JIT regression is consistent with entry checks, compilation,
and native/interpreter transitions while the hot traversal remains
interpreted; these measurements do not isolate those costs. The real fib gain
is about 1.8× over its interpreter, yet remains about 29× Go on this small
case. This pinpoints **coverage and ABI quality** as separate problems.

Hardware retired-instruction counts and sample percentages are absent:
`xctrace list templates` crashed because Instruments could not create its
`com.apple.dt.InstrumentsCLI` cache, and `ps`/`pgrep` process inspection is
restricted on this host. The table's instruction counts are dynamic **BEAM
operation equivalents**, not AArch64 retirement counts. No machine instruction count
or profiler fraction is inferred from source inspection.

## Question 2: how do other runtimes get broad native coverage?

| Runtime | Source mechanism | Implication for Arinsal |
|---|---|---|
| **BeamAsm, OTP 29** | A module assembler emits a specific template for each BEAM operation; the arm64 backend keeps up to six X registers in machine registers, `FCALLS` in `w22`, and uses `x0` onward for runtime call arguments. Return decrements `FCALLS` in module code, branching to a scheduler fragment when exhausted. [emission switch](https://github.com/erlang/otp/blob/OTP-29.1.1/erts/emulator/beam/jit/arm/beam_asm_module.cpp), [register ABI and runtime sync](https://github.com/erlang/otp/blob/OTP-29.1.1/erts/emulator/beam/jit/arm/beam_asm.hpp), [call/return](https://github.com/erlang/otp/blob/OTP-29.1.1/erts/emulator/beam/jit/arm/instr_call.cpp). | Copy its completeness and explicit slow fragments, but optimize across instructions and calls to exceed BeamAsm's ceiling. |
| **V8 Ignition → Sparkplug → Maglev** | Ignition is register bytecode with an accumulator; handlers [tail-call the next dispatch target](https://github.com/v8/v8/blob/main/src/interpreter/interpreter-assembler.cc#L1272-L1298). Sparkplug emits native code in a near-linear bytecode pass without an optimizing IR and keeps interpreter-compatible frames. Maglev adds a fast graph IR, type feedback, guards, and deopt state. [Ignition](https://v8.dev/blog/ignition-interpreter), [Sparkplug](https://v8.dev/blog/sparkplug), [Maglev](https://v8.dev/blog/maglev). | Baseline frame compatibility and a separate optimized region tier are more valuable than rewriting the Rust interpreter's branch dispatch. |
| **JavaScriptCore** | LLInt is generated from offline assembly and shares a calling convention with Baseline. Baseline emits one template per bytecode and acts as a deopt target for DFG/FTL. [WebKit's tier description](https://webkit.org/blog/10308/speculation-in-javascriptcore/), [LLInt source](https://github.com/WebKit/WebKit/blob/main/Source/JavaScriptCore/llint/LowLevelInterpreter.asm). | Make the baseline frame and PC map a stable deopt target; keep side exits cheap. |
| **LuaJIT** | The interpreter core is handwritten in DynASM assembly; hot-loop trace recording builds optimized traces with side exits. [LuaJIT overview](https://luajit.org/luajit.html), [DynASM architecture](https://luajit.org/dynasm.html). | Traces can accelerate numeric/binary loops, but branchy recursion and full BEAM observability require region/call handling beyond a single trace. |
| **CPython 3.11 / 3.13** | 3.11 periodically specializes adaptive bytecodes, including calls. 3.13 added an experimental tier-2 uop JIT using build-time machine-code stencils and copy-and-patch. [3.11 specialization](https://docs.python.org/3.11/whatsnew/3.11.html#pep-659-specializing-adaptive-interpreter), [CPython JIT internals](https://github.com/python/cpython/blob/main/InternalDocs/jit.md), [3.13 release notes](https://docs.python.org/3.13/whatsnew/3.13.html#an-experimental-just-in-time-compiler). | Stencils make native coverage cheap to compile, but BEAM helper and deopt contracts remain the hard part. |
| **V8 Liftoff / Wasmtime Winch** | Both compile Wasm in one pass without an optimizing IR. Liftoff tracks values in machine registers/stack and defers to TurboFan; Winch emits directly using Cranelift's assembler components. [Liftoff](https://v8.dev/blog/liftoff), [Winch README](https://github.com/bytecodealliance/wasmtime/blob/main/winch/README.md). | Prefer direct, predictable lowering of each resolved op for baseline; retain Cranelift for optimization. Winch shows a direct emitter can reuse a maintained assembler. |
| **HotSpot** | Generated template interpreter feeds C1 profiling and C2 optimization. Invocation and backedge counters select tiers; backedges enable OSR. [OpenJDK template table](https://github.com/openjdk/jdk/blob/master/src/hotspot/cpu/aarch64/templateTable_aarch64.cpp), [tier threshold policy](https://cr.openjdk.org/~xliu/8165056/v4/webrev/src/hotspot/share/compiler/tieredThresholdPolicy.hpp.html). | Count backedges as well as entries; do not strand one-shot hot loops in the interpreter. |
| **.NET CoreCLR** | Quick Tier 0 code is replaced by optimized Tier 1 code. OSR transfers an already active loop to newer code; without it, call-site tiering cannot help one long-running method. [.NET tiering design](https://github.com/dotnet/runtime/blob/main/docs/design/features/tiered-compilation.md), [OSR details](https://github.com/dotnet/runtime/blob/main/docs/design/features/OsrDetailsAndDebugging.md). | The same entry-only failure exists in Arinsal. Backedge counters and OSR are required even with full baseline coverage. |
| **OCaml native** | `ocamlopt` compiles ahead of time; immediates use a one-bit tagged integer representation and allocations use native runtime blocks. [native compiler](https://ocaml.org/manual/native.html), [value representation](https://ocaml.org/docs/memory-representation). | Direct tagged arithmetic and allocation show that a term tag does not force interpreter-speed loops; BEAM reductions and observable process state add work OCaml does not have. |
| **GHC** | Native STG code uses eval/apply entry conventions and pointer tags to avoid entering known constructors. [RTS apply code](https://gitlab.haskell.org/ghc/ghc/-/blob/master/rts/Apply.cmm), [pointer tagging](https://gitlab.haskell.org/ghc/ghc/-/wikis/commentary/rts/haskell-execution/pointer-tagging). | Keep the common term format at boundaries, but use proven type/tag information to avoid repeated tests in optimized regions. |
| **Go** | Ahead-of-time compiled functions use a register argument/result ABI. Stack-bound checks provide synchronous preemption; signals can interrupt at asynchronous safepoints. There is no BEAM-style reduction budget on each call. [ABIInternal](https://go.dev/src/cmd/compile/abi-internal), [preemption implementation](https://go.dev/src/runtime/preempt.go). | A register-carried BEAM reduction budget and native direct calls are necessary for fib. Async signals alone would not preserve BEAM scheduling and reduction observability. |

This comparison identifies a common pattern: cheap **complete** lower tier,
then type-specialized optimizing tier with OSR and deopt. It does not imply
cross-language benchmark times are directly transferable.

## Question 3: what did the prototypes actually prove?

The standalone probe runs the same five algorithm families through a Rust
`match` interpreter, a loader-time fused interpreter, a one-pass Cranelift
lowering, and a hand-emitted AArch64 baseline. Every modeled operation is
lowered: arithmetic and branches directly, list/tuple/byte operations and
frame changes through one out-of-line helper. The AArch64 emitter is a
measurement only; production adoption requires the project owner's approval.
All engines returned equal values at multiple input sizes. It models **16
source operation variants plus two fusion-only variants**, not actual BEAM terms, GC, reductions, exceptions,
tracing, or hot code. Thus its ns values are a mechanism comparison and a
best-case bound, not a promised Arinsal speedup.

| Model kernel / unit | Executed model ops / unit | Rust match ns | fused ns | Cranelift ns | AArch64 ns | Cranelift / AArch64 bytes |
|---|---:|---:|---:|---:|---:|---:|
| tail / step | 4.00 | 5.18 | 3.57 | 0.584 | 0.412 | 44 / 76 |
| list map/fold / element | 7.00 | 9.60 | 9.79 | 4.95 | 4.26 | 168 / 168 |
| fib / recursive call | 5.50 | 16.20 | 16.19 | 8.71 | 7.45 | 348 / 308 |
| tuple / update | 6.00 | 7.04 | 6.64 | 3.94 | 3.67 | 148 / 152 |
| binary / byte | 5.25 | 8.01 | 7.96 | 2.42 | 2.44 | 128 / 128 |

These are medians of three independent runs, each taking the median of five
executions at N=200,000; fib remains fib(22). Fusing a general
decrement/increment/backedge sequence helps the tail loop by about 1.45× but
does little for collection/binary work. Cranelift removes most dispatch and
hand emission improves the native model by only 0–17% outside the tail case.
This argues against interpreter polishing as the route to Go on the real
workloads. Rust 1.98.1 rejects `become` as experimental (`E0658`), so a
stable-Rust tail-call-threaded interpreter was not benchmarked.

| Compile probe | Time per 1,000 modeled operations | Generated code size |
|---|---:|---:|
| Cranelift, 999 adds + return | 4,412 us median, five runs | 11,996 B |
| AArch64 one-pass emitter, same operations | 14 us median, five runs | 12,024 B |

The **315× compile-speed ratio applies only to this straight-line modeled
mix**. The source is small and has none of the real VM's exception, GC,
reduction, register-allocation, or relocation work. The small-kernel compile
times printed by the probe are dominated by module setup; they are not
normalized to 1,000 instructions here. The Cranelift-produced code is often
as fast as the hand emitter in this model, so backend replacement is not
justified by execution quality. Full production compile cost and code size
still need direct measurement after helper integration.

### Real `.beam` coverage

The corpus scanner parsed and resolved every installed OTP and Elixir file.
It then repeatedly called the **current** `JitEngine::compile` on every
function, retrying pending local dependencies until no more bodies compiled.

| Corpus | `.beam` files parsed/loaded | Current JIT functions compiled | Modules with every function compiled | Generic or unsupported resolved op records | Successful JIT compile us / 1k accepted ops |
|---|---:|---:|---:|---:|---:|
| OTP 29.1.1 | 1,356 / 1,356 | 4,940 / 103,394 (4.8%) | 0 / 1,356 | 71,892 / 2,169,051 (3.3%) | 34,076 (39,819 accepted ops) |
| Elixir 1.20.4 | 578 / 578 | 1,201 / 18,300 (6.6%) | 0 / 578 | 14,011 / 426,409 (3.3%) | 32,099 (9,821 accepted ops) |

The modeled Cranelift and AArch64 compilers accept 100% of their 16 source
operations. **No actual BEAM module was compiled by either prototype.** The
current-JIT compile cost sums only successful calls to `JitEngine::compile`;
it excludes failed attempts, engine creation, and runtime integration. Its
accepted bodies are small, so this normalization is not comparable to the
1,000-op straight-line model. A
future all-op baseline can structurally process 100% of these *loaded* modules
only if every resolved instruction gets a correct helper path; actual native
coverage and execution correctness remain unmeasured. Treating the loader's
100% success as JIT success would conceal the central engineering work.

## Recommendation and relation to `docs/arch/execution.md`

1. **Confirm the three-tier direction, but put coverage first.** Keep the
   resolved interpreter as an exact fallback and deopt target. Implement a
   complete baseline that emits native code for simple instructions and calls
   the VM's existing semantic handler for complex ones. A function should not
   be rejected for one slow op. First build an explicit helper ABI carrying
   process, module generation, PC, X/Y/FR roots, heap cursors, reduction
   budget, and exception status; validate each helper against `erl` before
   widening coverage. Cranelift remains the backend under the existing owner
   decision. Gate this tier on **100% module compilation in the 1,934-file
   corpus**, plus generated exception/GC/tracing differentials.
   This refines the narrow early-JIT expectation in
   [`roadmap.md` §9.1](../roadmap.md): that track can help fib, but cannot
   deliver warm native coverage of OTP and Elixir by itself.
2. **Count backedges and use OSR.** The current 1,000-entry threshold leaves
   one-shot long loops cold; whole-function rejection makes it worse. As an
   initial policy to test, compile small functions (up to 128 resolved ops)
   after eight entries **or** 64 backedges, queue larger functions when
   accumulated interpreted work exceeds roughly 4,000 op executions, and
   switch active loops at a mapped backedge. These are provisional thresholds,
   not measured optima. Record actual compile microseconds, execution savings,
   code bytes, and skipped/entered PCs to tune the break-even point. Never
   compile all OTP modules at load: the simplified Cranelift probe costs
   4.4 ms per 1,000 operations, and current accepted real functions cost
   roughly 32–34 ms per 1,000 accepted operations including per-function
   setup.
3. **Keep the optimizing region tier for Go-class kernels.** Compile hot
   strongly connected call/loop regions with direct native calls, register
   X values, raw guarded i64/f64, private tuple/list virtualization, and a
   register-carried reduction budget. Check at calls and bounded backedges;
   publish exact process-visible counts at safepoints. Give every guard and
   helper exit a BEAM PC plus X/Y/FR/heap/root map. On deopt, materialize
   ordinary tagged terms and frames, then resume the resolved interpreter.
   On code reload or tracing, invalidate the generation and enter baseline or
   interpreter at a mapped point. This confirms the core of
   [`execution.md`](../arch/execution.md), but its proposed baseline should
   explicitly prioritize all-op coverage and loop-triggered OSR before peak
   numeric tuning.
4. **Keep the AArch64 emitter as a contingency.** Its 14 us/1k modeled-op
   compile time is worth investigating if measured production Cranelift cost
   prevents fast coverage or exceeds RSS budgets. Its runtime gain is modest
   on four of five models, and a full backend adds architecture-specific
   maintenance, code-memory protection, and GC/deopt obligations. Adopting it
   would require the owner's approval and a fresh ADR; this report requests
   no backend change.

The following are **engineering target ranges**, not measured forecasts.
They express the optimized tier's needed scale using this run's erts and Go
analogs. No model here proves full-semantics Arinsal can achieve them.

| Kernel | Tentative optimized target | Versus measured erts | Versus measured Go | Key missing mechanism |
|---|---:|---:|---:|---|
| tail | 1–3 ns/step | 1.2–3.6× faster | 3–9× slower | tagged arithmetic and reduction checks |
| list map/fold | 20–40 ns/element | 1.3–2.7× faster | 8–15× slower | cons allocation and cross-call fusion |
| fib | 1–2 ns/call | 4.3–8.7× faster | 0.55–1.1× Go speed | direct register ABI and cheap reduction accounting |
| tuple | 3–6 ns/update | 1.2–2.4× faster | 0.76–1.5× Go speed | scalar replacement with alias/deopt proof |
| binary | 0.5–1 ns/byte | 8–16× faster | 0.5–1× Go speed | native byte cursor and fused match loop |

In particular, beating Go on the tail microkernel is **not supported** by the
present data: even the semantically incomplete AArch64 model takes 0.41 ns
per step against Go's 0.34. The project's overall Go benchmark gate can
still be approached through richer workloads; claiming a per-kernel victory
now would be speculation. Re-measure these targets with production semantics,
RSS, code size, and quiet-host paired runs before changing `execution.md`'s
published Go targets.

## Open measurements

- Retired AArch64 instruction counts and CPU samples remain unavailable under
  the current Instruments sandbox. Dynamic BEAM operation counts are recorded.
- A correct all-op BEAM baseline was not built in this research worktree. The
  VM would need an out-of-line single-instruction semantic helper and native
  state maps before the model's 100% opcode lowering could become real module
  coverage. The model's 16-op coverage must not be reported as OTP coverage.
- Generated code bytes and RSS for the current production JIT are not exposed
  by its API. Only model code sizes and successful production compile time
  were measured.
- The shared machine produced visible timing ranges, especially for erts and
  list traversal. All ratio and threshold decisions need quiet-host reruns
  with production helper semantics.
