# ADR: a fast baseline after Cranelift coverage

**Status:** Proposed, 2026-09-26. No production backend change is authorized.
**Reference:** OTP 29.1.1 / ERTS 17.1, Elixir 1.20.4-otp-29, M1 Pro,
Rust 1.98.1, Cranelift 0.136.1.

## Decision

Complete the current **A** work first: `jit_cov1` should make the Cranelift
baseline cover every resolved instruction through the interpreter helper ABI
and measure real execution speedup. Keep compilation lazy. After that, build
a gated **B** prototype: a one-pass AArch64 baseline emitter using the same
helper ABI, frame layout, PC maps, and deopt entry. Keep Cranelift as the
optimizing tier. Adopt B in production only after the owner approves a
measured A/B result, including an x86_64 implementation plan.

The reason is startup, not peak generated-code speed. The current accepted
real-function compiler costs **33.7 ms per 1,000 resolved operations**, while
a narrow hand-emission model costs **14 us per 1,000 modeled operations**.
Fastalloc narrows compilation by 22% but doubles code size and badly slows
one model loop. The model is not a BEAM compiler; the gap justifies a B
prototype and a decision gate, not an immediate backend replacement.

## Method and reference behavior

The full commands and sources are in
[`experiments/perf/jit_backend_adr/`](../../experiments/perf/jit_backend_adr/README.md).
The prior [execution survey](../perf/execution-survey.md) and its
[`pf_exec` mechanism probe](../../experiments/perf/pf_exec/README.md) were
copied into this worktree before this study. Timings below use five repeated
runs and medians unless noted. This shared host shows outliers, so small
differences are not grounds for a backend choice.

`erl` and `mix` used the reference OTP and Elixir. Every reference node was a
one-shot command ending in `halt()` or an ordinary CLI process. Every
Arinsal command was wrapped by `timeout`. `code:all_loaded()` recorded the
BEAM paths at process exit; a separate probe used OTP `call_count` on
already loaded and future modules. Those counters count function entries,
not backedges or the work within a function. Arinsal's loader counted
resolved `Instr` records in the recorded BEAM files. The 22 embedded
preloaded modules were mapped to the OTP-29.1.1 reference `ebin` copies,
adding 28,457 approximate resolved operations to each command's startup
set. Their embedded installed bytes may differ from those copies.

### OTP's measured load and native text

`erl -noshell -eval 'halt().'` took **176.4 and 180.4 ms wall** in two
five-run passes; the corresponding internal startup-to-eval probe was
about **151–152 ms** from `erlang:system_info(start_time)`.
The boot had 108 loaded modules: 86 file-backed with 214,069 resolved
operations and 22 preloaded with about 28,457. `erlang:memory(code)` was
about 5.587 MB. `+JDdump true` emitted assembly for all 108; counting
AArch64 instructions, data directives in `.text`, and alignment gives
about **3.671 million text bytes**, or **15.1 B/resolved operation**. This is a
reconstruction from the dump, not an executable-region allocator statistic.
Boot time includes parsing, loading, BeamAsm emission, scheduler and
application initialization; OTP has no public timer here that isolates
BeamAsm at boot.

| Module, loaded by `code:load_file/1` | Resolved ops | Load median, us | BeamAsm text B | Text B/op | `memory(code)` delta B |
| --- | ---: | ---: | ---: | ---: | ---: |
| `elixir_expand` | 4,361 | 1,583 | 53,160 | 12.2 | 76,124 |
| `compile` | 5,498 | 1,880 | 83,120 | 15.1 | 120,147 |
| `beam_ssa_codegen` | 9,204 | 2,702 | 123,152 | 13.4 | 143,106 |
| `beam_ssa_opt` | 10,829 | 3,112 | 150,696 | 13.9 | 190,092 |

These load timings exclude the `+JDdump` run, whose file I/O made it tens
of milliseconds slower. They include BEAM validation, loader metadata,
native emission, and publication, so 1.4–3.1 ms is an upper bound on
BeamAsm emission alone for these modules. `memory(code)` includes more than
native text. The source path for final code size is
[`asm_load.c`](https://github.com/erlang/otp/blob/OTP-29.1.1/erts/emulator/beam/jit/asm_load.c);
the dump is produced by the [AArch64 assembler](https://github.com/erlang/otp/blob/OTP-29.1.1/erts/emulator/beam/jit/arm/beam_asm.hpp).

### Workload counts and compile-cost projections

The first three columns are observed end-to-end command wall times, not JIT
phase times. The next column is recorded file-backed modules. The last two
are the static function bodies whose OTP entry count met a threshold during
the traced command. The Mix workload is `arinsal-io/arinsal-demo`, with
11 passing tests and 12 source files on `compile --force`.

| Command | OTP wall ms | Arinsal current / interpreter-only wall ms | File modules / ops | Called-body ops (`>=1`) | Hot-body ops (`>=1000`) |
| --- | ---: | ---: | ---: | ---: | ---: |
| `elixir -e ':ok'` | 319.9 | 504.4 / 488.6 | 187 / 470,995 | 124,079 | 4,764 |
| `mix test` | 569.2 | 5,474.3 / 4,959.6 | 395 / 676,546 | 253,334 | 60,544 |
| `mix compile --force` | 869.2 | 7,724.0 / 6,772.2 | 349 / 634,405 | 272,565 | 83,380 |

The Arinsal `mix test` current-JIT runs ranged 4.86–7.05 s, versus
4.38–5.37 s with `ARINSAL_JIT=0`; force compile ranged 7.65–10.04 s,
versus 6.67–6.87 s. The current JIT covers only a subset of functions,
so these are **observed current-tier costs**, not the result expected from
`jit_cov1`'s full-coverage helper path. It did not improve these short
commands before that coverage work. All 11 tests passed under both Arinsal
settings.

`ARINSAL_JIT_TRACE=1` on one successful run recorded 42 compiled and 835
skipped function attempts for `mix test`, and 126 compiled / 3,196 skipped
for force compile. Tracing itself adds overhead, so these are diagnostic
counts, not timing inputs. Rejected bodies explain why the current tier
pays entry/validation costs while much of the command stays interpreted.

The Elixir script and Mix task wrappers add some code compared with the
unmodified commands. The `call_count` setup starts after Erlang/Elixir
bootstrap and excludes preloaded-module hot bodies; both called and hot
counts are therefore lower bounds. Function entry counters also miss
single-entry hot loops. The file-backed loaded-operation counts are within
the wrapper run, and the same 22 preloaded modules add about 28,457 ops to
each startup total.

The following are **incremental compilation CPU projections**, not
predicted Arinsal wall times. A uses the measured 33.726 us per accepted
real operation from the 532-file Cranelift probe. A' compiles only observed
file-backed bodies with at least 1,000 entries, so it is a lower bound for
an all-op lazy tier. B uses 0.014 us per modeled operation from a 999-add
AArch64 emitter, including its tiny executable mapping. It omits real
helper calls, relocations, loader work, safety maps, and allocator sharing;
its numbers are emission floors, not a full-BEAM forecast.

| Command | A: Cranelift all loaded, including preloaded | A': lazy at 1,000 entries | B: model floor, all loaded | B: model floor, first call |
| --- | ---: | ---: | ---: | ---: |
| `erl` boot, 242,526 ops | 8.18 s | not observed | 3.4 ms | not observed |
| `elixir -e ':ok'`, about 499,452 ops | 16.84 s | at least 0.16 s | 7.0 ms | at least 1.7 ms |
| `mix test`, about 705,003 ops | 23.78 s | at least 2.04 s | 9.9 ms | at least 3.5 ms |
| `mix compile --force`, about 662,862 ops | 22.36 s | at least 2.81 s | 9.3 ms | at least 3.8 ms |

Using the measured Fastalloc rate in A' would make the three hot-body
figures about 0.13, 1.59 and 2.19 s, with the code-size and model-runtime
costs below. For completeness, the C and D mechanical floors applied to
the same operation counts are:

| Command | C x64 encode-only at load / first call | D single-stencil copy-and-patch at load / first call |
| --- | ---: | ---: |
| `elixir -e ':ok'` | 3.8 / at least 0.9 ms | 14.4 / at least 3.6 ms |
| `mix test` | 5.4 / at least 1.9 ms | 20.3 / at least 7.3 ms |
| `mix compile --force` | 5.0 / at least 2.1 ms | 19.1 / at least 7.9 ms |

C encoded x64 instructions on an AArch64 host and cannot be used as an
AArch64 backend in pinned Cranelift. D joined no control flow and applied
no helper relocation. These cells expose only raw byte-generation scale;
they are not comparable executable BEAM startup forecasts.

Full helper coverage will change A's per-operation cost, so the linear
projection must be replaced by production instrumentation. Even a several
fold improvement leaves eager Cranelift far above OTP's entire command
time. A lazy tier avoids the eager startup disaster but can still add
seconds of CPU to short Mix commands if many bodies become hot. An
off-scheduler worker can move that work out of the foreground critical
path, but does not remove CPU or publication cost.

Applying the accepted-function code density (71.7 B/op) to every loaded
operation gives another **illustrative bound**, not a measured resident
size: about 34 MiB native code for Elixir, 48 MiB for demo tests and
45 MiB for force compile. Fastalloc's measured density would make those
about 69, 98 and 92 MiB. Helpers, metadata, arena rounding and the very
different unsupported bodies can shift these substantially; instrument
actual all-op coverage before budgeting RSS or a disk cache.

## How far A can go without a backend swap

Cranelift 0.136.1 already defaults to `opt_level=none` and the backtracking
allocator. Its `regalloc_algorithm=single_pass` selects regalloc2 Fastalloc
([codegen source](https://docs.rs/cranelift-codegen/latest/src/cranelift_codegen/machinst/compile.rs.html);
confirmed in the locally pinned 0.136.1 crate).
The isolated copy of the current JIT compiled the same 1,943 accepted
functions and 19,148 resolved operations in 532 OTP/Elixir modules per mode.
Compilation includes each entry wrapper and code finalization; the time
excludes failed attempts and loader time.

| Settings | Successful compile median | us / 1k accepted ops | Generated code | B / accepted op |
| --- | ---: | ---: | ---: | ---: |
| Current default | 645,795 us | 33,726 | 1,372,920 B | 71.7 |
| `single_pass` | 503,289 us | 26,284 | 2,775,720 B | 145.0 |
| Reuse primary `Context` and `FunctionBuilderContext` | 634,778 us | 33,151 | 1,372,920 B | 71.7 |
| Reuse plus `single_pass` | 468,416 us | 24,462 | 2,775,720 B | 145.0 |

The current `JitEngine` already shares the `JITModule`, imported helper
declarations, and ISA setup across functions in a module. Creating those
engines for 532 modules took about 2.5 ms total in the default probe;
sharing more setup cannot plausibly close the order-of-magnitude gap.
Reusing the primary compiler contexts saved about 2% at default settings.
Wrapper contexts remain per function in this probe. `single_pass` saves
about 22% in isolation and 27% with reuse, while doubling generated bytes.
All accepted bodies are small (9.9 ops on average), so per-function cost
dominates these normalized figures. Full-coverage helper bodies may differ.

On the copied `pf_exec` **model**, default → fastalloc medians in ns/unit
were tail **0.566 → 2.141**, list **4.795 → 4.816**, fib
**8.309 → 9.761**, tuple **3.832 → 3.833**, and binary
**2.382 → 2.607**. Code grew from 44→136, 168→248, 348→500,
148→216, and 128→200 bytes, respectively. The model has neither BEAM
terms nor GC, so this is a warning against globally enabling fastalloc,
not a full-runtime quality verdict. For 999 straight-line adds plus return,
default Cranelift took 4,821 us / 11,996 B, fastalloc 4,062 us /
20,060 B, and the hand AArch64 emitter 14 us / 12,024 B.

The current lowering creates a Cranelift block for each resolved operation.
An isolated 999-add probe with the same memory load/add/store semantics
compiled in **4,103 us** with one block per operation versus **2,921 us**
in one straight-line block. With Fastalloc it was **3,502 → 2,314 us**;
single-block code also shrank from 20,060 to 12,056 B. Basic-block
coalescing is a worthwhile A improvement to test after full coverage, but
even the 2.3 ms synthetic result remains over 160 times the 14 us hand
emitter on this mix. It does not erase the need to investigate B.

A separate off-caller-thread probe compiled 1,768 functions in the same
532 modules without dependency retries. One worker returned control after
32 us and finished in 856 ms median; two independent workers returned
after 43 us and finished in 438 ms. This proves independent modules can
compile in parallel in the isolated probe. The VM still needs a bounded
queue, generation-safe publication, priority for the process that became
hot, and a way to avoid starving schedulers. The current hook compiles
synchronously; no scheduler latency improvement is claimed yet.

## Candidate backends

All compile speeds below are on this M1 Pro. A/B numbers refer to different
instruction sets; compare mechanisms and orders of magnitude, not ratios
as if they compiled equivalent BEAM semantics.

| Choice | Compile evidence | Code quality evidence | x86_64 and maintenance | Safety and helper-ABI fit |
| --- | --- | --- | --- | --- |
| **A / A': Cranelift eager / lazy** | 33,726 us/1k accepted real ops; 26,284 with Fastalloc | 71.7 B/op default; model ns/unit above | Both host ISAs already supported; least backend maintenance | Existing `NativeFn`/`JitState` and Cranelift JIT page protection; helper ABI is being added by `jit_cov1`. Eager startup is untenable. |
| **B: own one-pass emitter** | 14 us/1k modeled adds, 12,024 B, AArch64 only | Five-run model AArch64 medians in ns/unit: tail 0.412, list 4.356, fib 7.441, tuple 3.696, binary 2.518 | A separate x86_64 emitter, branch/relocation tests, and dual-ISA upkeep are required. BeamAsm and [Sparkplug](https://v8.dev/blog/sparkplug) show the frame-compatible approach; [Liftoff](https://v8.dev/blog/liftoff) does a one-pass baseline. | Directly call the shared `StepFn` and reuse state/PC maps. Own executable allocator, W^X transitions, unwind/root metadata and cache flush. |
| **C: Cranelift encoder layer / Winch style** | Public `cranelift-assembler-x64` encoded 999 x64 adds plus return in 7.6 us, 5,995 B, on this AArch64 host; no execution | No code-quality measurement; no BEAM lowering | x64 encoder is callable at pinned 0.136.1 but has no cross-version stability promise. Pinned AArch64 `Inst` emission depends on private `machinst`, with no standalone encoder crate, so C cannot serve both host ISAs without vendoring/upstream work. Winch's [design](https://github.com/bytecodealliance/wasmtime/blob/main/winch/README.md) validates the concept, not an API promise. | Same helper contract as B; Cranelift's internal encoder does not provide the VM's executable memory manager or deopt maps. Medium to high version-coupling cost. |
| **D: Rust stencil copy-and-patch** | 28.8 us to clone and patch 1,000 twelve-byte Rust stencils; one patched function executes. One helper relocation found but unresolved. | No joined control flow, helper call, or BEAM runtime quality measurement | Rust emits Mach-O here and can target x86_64 separately; object parsing and relocation rules must cover Mach-O, ELF, and likely COFF. Stable Rust 1.98.1 rejects `extern "ghccc"` (`E0703`), so a fall-through convention needs assembly/LLVM or a costly C ABI call boundary. CPython's [stencil pipeline](https://github.com/python/cpython/blob/main/InternalDocs/jit.md) and [Deegen/LuaJIT Remake](https://arxiv.org/abs/2411.11469) use build-time compiler machinery beyond this Rust probe. High toolchain and ABI maintenance. | Shared `JitState` can be a stencil argument, but patch sites, branch ranges, literal pools, safepoints, W^X and relocation validation are ours. Current probe patches only `MOVZ`, not the external relocation. |
| **E: on-disk native-code cache**, paired with any backend | No hit-time measurement. A successful cache hit avoids that backend's compilation, while deserialization, relocation, page protection and I-cache work remain. | Same code quality as the producer; disk and resident bytes grow. | Per-ISA, CPU-feature, ABI and compiler-version artifacts. [.NET ReadyToRun](https://learn.microsoft.com/en-us/dotnet/core/deploying/ready-to-run), [Leyden/CDS](https://openjdk.org/projects/leyden/), and [V8 code caching](https://v8.dev/blog/code-caching) are precedents. Medium cost, not a first-run fix. | Key by `.beam` digest, module generation, backend/ABI version, ISA features and codegen flags; validate relocations and maps before making pages executable. |

Interpreter quickening is a useful independent improvement but is not a
replacement for native baseline coverage: the copied `pf_exec` fusion
improved its tail model from 5.03 to 3.46 ns/step and barely moved its
list or binary models. A native disk cache should wait until the ABI and
backend output stabilize; `mix compile --force` invalidates generated
application modules on every run anyway. Leyden/CDS and V8's JavaScript
code cache demonstrate caching startup artifacts; they are not evidence
that those products persist exactly the native BEAM form proposed here.

On macOS AArch64, B/D need a `MAP_JIT` code arena, thread-scoped write
protection or Apple's callback form under the relevant entitlement, and
`sys_icache_invalidate` before publication. Apple documents the
[entitlement and callback rules](https://developer.apple.com/documentation/apple-silicon/porting-just-in-time-compilers-to-apple-silicon).
On Linux/x86_64, allocate/write under RW and publish RX (or use a reviewed
dual mapping); never expose writable executable code to guest threads.
The existing B prototype uses `MAP_JIT` and write protection, but allocates
one mapping per function and does not establish a production lifetime or
cross-thread publication contract. Neither a copied stencil nor Cranelift's
encoder alone solves executable-memory safety.

## Contract to preserve during `jit_cov1`

The current `jit_cov1` worktree uses a `#[repr(C)] JitState`, C-ABI
`NativeFn(*mut JitState)`, `EnsureFn`, `MaterializeFn`, and
`StepFn(*mut JitState, pc)`. Its slow path flushes X/Y/FR and the root
window, calls one interpreter semantic step, then resumes at a mapped PC
or exits on a status code. Keep this **backend-neutral**. In particular:

1. Put `JitState` layout, version/offset tests, the helper table and a typed
   status enum in a shared VM/JIT contract. A backend should receive an
   opaque process pointer and documented fields, not Rust-private `Vm` or
   Cranelift `FuncRef` details. Preserve exact exception class/reason/PC,
   wait/yield status, reductions, and module generation on every helper exit.
2. Define one BEAM frame layout and continuation representation for the
   interpreter, B, and optimized Cranelift tier. Publish live X/Y/FR,
   heap/stack cursors and a GC root map before a helper, allocation,
   safepoint, exception, trace, or yield. Make unwind/materialization work
   from any tier, including non-tail native calls.
3. Make PC maps bidirectional: BEAM PC → baseline native entry for OSR;
   native safepoint/return address → BEAM PC plus live values for deopt and
   stack traces. The optimizing tier's deopt recipe must materialize the
   same frame that baseline/interpreter expect. A helper may resume at a
   non-entry PC, so entry-only native addresses are insufficient.
4. Keep counters, code generations, and publication outside the backend.
   Count entries **and backedges**; a single long loop otherwise never
   tiers up. Pin old code on frames and reject or deopt stale generations
   on reload/purge. Give every backend one executable arena API that owns
   protection, I-cache flush, metadata lifetime, and retirement.

These are contract requirements, not claims that the current `jit_cov1`
implementation already meets all of them. The present `StepFn` numerical
status codes and `JitState` additions are still in flight; freeze their
meaning and representation before producing another backend.

## Migration in reviewable iterations

Each iteration should fit within about one hour and have a stopping gate.
The owner approves replacing A only after B's end-to-end gates pass.

| Iteration | Work | Gate |
| --- | --- | --- |
| 1 | Land A full-helper coverage, add compile us, generated bytes, helper count, native share and scheduler-stall counters. Measure straight-line block coalescing after coverage. | All 1,934 installed OTP/Elixir BEAM files load and every valid resolved function has a native entry; malformed input has a typed error; differential behavior passes. |
| 2 | Move `JitState`, helper statuses, frame and PC-map schemas to a backend-neutral contract with layout tests. | Interpreter ↔ baseline ↔ optimized-tier round trips preserve roots, PC, reductions, exception and code generation on focused OTP differentials. |
| 3 | Add an AArch64 executable arena and B skeleton with entry/return, branch fixups, one `StepFn` helper and PC map. | W^X/MAP_JIT and I-cache tests pass; no stale executable pages; one module's helper-only result matches `erl`. |
| 4 | Directly emit move, small arithmetic, branch, call and return, with slow fragments for every other op. | Whole-function helper fallback keeps 100% compilation; measured full-BEAM compile target under 100 us/1k resolved ops and native text under 32 B/op on the sampled corpus. These are gates, not current results. |
| 5 | Compare A and B on `elixir -e ':ok'`, demo `mix test` and `mix compile --force`, plus `pf_exec` real kernels and RSS. | Five-run quiet-host medians: B startup and warm-up materially improve, no behavioral failures, no >10% regression on warmed real kernels; report code/RSS budget and scheduler stalls. |
| 6 | Port the same lowering table to x86_64 and run the same corpus/behavior suite on x86_64. | x86_64 parity and W^X tests on an actual x86_64 host. This M1 cannot satisfy that gate. |
| 7 | Submit A/B evidence and explicit backend-swap request to the owner; after approval, route baseline selection behind one interface and keep A as rollback. | Owner approval, clean differential/CI evidence, and no ABI fork between interpreter, baseline and optimizing tier. |
| 8 | Consider E after code format settles. | Cache hits are faster end to end; misses and version invalidation remain correct, with bounded disk/RSS. |

## Open limits

The current JIT accepts only a small subset of installed BEAM functions;
`jit_cov1`'s all-op helper compiler has not yet been measured here. No
prototype compiles real BEAM through B, C, or D. C's x64 bytes were encoded
but cannot execute on the M1; D's helper relocation is observed, not
resolved. No x86_64 or Linux safety test was possible. OTP boot's BeamAsm
phase was not isolated from the rest of initialization. Call-count traces
miss pre-trace boot and loop backedges. All startup projections omit native
runtime gains, slow helper time, cache effects, and code-publication costs.
