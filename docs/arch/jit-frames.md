# Native frame contract for the baseline JIT

**Status:** Proposed, 2026-09-26. No code changes; this is a design document.
**Reference:** OTP 29.1.1 / ERTS 17.1, Cranelift 0.136.1, M1 Pro.

## 1. Register and state layout

**BeamAsm arm64:** Callee-saved: `x19` sched\_regs (X array base), `x20` E
(stack top), `x21` c\_p, `w22` FCALLS, `x23` HTOP, `x24` active\_code\_ix.
XREG0–5 in `x25–x28,x15–x16` (0–3 callee-saved, 4–5 caller-saved). FR0–7
in `d8–d15`. Y via `E + slot*8` (`beam_asm.hpp:83–131,264`). CP is `x30`;
pushed to `[E,-8]!`, popped to `[E],+8` (`beam_asm.hpp:429–434`). HTOP/E
flushed to `c_p` before C calls (`beam_asm.hpp:460–490`).

**Arinsal today:** All state in `JitState` (`crates/jit/src/lib.rs:33–58`),
`#[repr(C)]`, passed by C-ABI pointer. X in process array (`state.x`); up to
16 mapped to SSA Variables (`lib.rs:28`). FR as SSA f64 vars. Y via
`state.stop + slot*8`. HTOP/STOP/reds/ip/depth are `JitState` memory fields.
CP is a tagged BEAM continuation on the process stack. No dedicated hw regs.

**Decision:** Keep `JitState`. Entry wrapper loads `state`, `state.x`, `htop`,
`stop` into SSA values; Cranelift assigns hw regs. Plan B may pin to callee-
saved regs. **Flush rule:** all `JitState` fields must be memory-visible before
any helper, GC, yield, or exit. After helper returns 0, reload htop, stop,
stack\_end, reds, module, and any live SSA X/FR.

## 2. Native frame layout

**BeamAsm:** No native frames on the Erlang stack. Calls push CP via
`str x30, [E,-8]!`; returns pop with `ldr x30, [E],+8`
(`beam_asm.hpp:429–434`). `allocate N` grows E by `(N+1)*8`. C/runtime calls
use the C stack via `emit_enter_runtime_frame` (`beam_asm.hpp:437–444`).
All code is native; no interpreted/native CP distinction.

**Arinsal today:** Baseline: every call exits to `jit_step`; interpreter
pushes/pops BEAM CPs. Native code pushes no frames. Opt tier: direct Cranelift
calls (`backend.rs:898`) with `(state, budget, depth, boundary)`. On deopt,
`opt_materialize` inserts CP+Y into Erlang stack (`jit_hook.rs:830–843`).
CP encoding: `((module_id << 32) | ip) << 6 | 0x1b` (`backend.rs:911`).

**Decision:**
1. Baseline: helper for all calls; BEAM CPs only. No native frames.
2. Opt/direct-call: Cranelift C-ABI call on C stack. Callee gets
   `(state, budget, depth+1, boundary, x0..xN)`. On deopt: materialize BEAM
   CP at boundary, return status 1 up chain. Normal return: C-stack pop only.
3. CP tag: `0x1b` = BEAM PC. Future native-return tag deferred to Plan B.
4. Depth cap: `MAX_NATIVE_DEPTH=256` (`backend.rs:19`); exceeding deopts.

## 3. GC safepoints

**BeamAsm:** GC at `allocate`, `test_heap`, `gc_bif`. Slow path:
`emit_enter_runtime<eStack|eHeap|eXRegs>` flushes E, HTOP, FCALLS, and live
X regs; calls `erts_garbage_collect_nobump` with `Live` in ARG4
(`beam_asm_global.cpp:99–133`, `instr_common.cpp:137–155`). Y slots always
roots. After GC: `emit_leave_runtime` reloads all (`beam_asm.hpp:540–580`).

**Arinsal today:** `jit_ensure` (`jit_hook.rs:846–874`) syncs stack/heap,
calls `p.ensure(words, live)`, refreshes htop/stop/stack\_end. Before:
`flush_x`, `flush_y_floats`, `flush_fr`. After: `reload_x(live)`.
`x_root_window` (`lib.rs:668–844`) widens Live to cover all X indices in the
body; entry zeroes `x[arity..window]` (`lib.rs:374–377`).

**Decision:** Safepoints = `allocate`, `test_heap`, `gc_bif`, BIF/NIF via
helper, `call` via helper, `receive`, any `StepFn` call.

Invariant at every safepoint:
- `state.x[0..Live]` flushed; Y slots and CP on Erlang stack; FR flushed.
- `state.htop`, `state.stop`, `state.reds`, `state.x_live` current.

Post-safepoint rule: **no SSA value derived from a heap pointer may be used
after a safepoint without reload.** Cranelift SSA handles this via
`reload_x` redefining Variables. Treat every safepoint as clobbering all
heap-derived SSA values.

GC-stress mode: `ARINSAL_GC_STRESS=1` forces full minor collection on every
`p.ensure()` call. Validates root completeness.

## 4. Call conventions

**BeamAsm:** Local: `bl label` + CP push (`instr_call.cpp:73–75`). Return:
pop CP, `subs FCALLS,1`, `ret x30` (`instr_call.cpp:59–66`). Tail:
leave frame, `b label` (`instr_call.cpp:117–121`). External: dispatch via
Export+`active_code_ix` (`instr_call.cpp:150–170`). `call_fun`: validate
header, dispatch to fun code (`instr_fun.cpp:130–250`). `apply`:
enter runtime, call C `apply()`, leave runtime, dispatch
(`instr_call.cpp:212–243`). BIF: `emit_enter_runtime<eHeapAlloc>`, call,
leave (`instr_bif.cpp`).

**Arinsal today:** All baseline calls: `emit_helper` → `StepFn` → interpreter
one-step (`jit_hook.rs:629–756`). If `depth != 0` and call/return instr, bail
status 1 (`jit_hook.rs:689–696`). Opt: Cranelift `call` with
`(state,budget,depth+1,boundary,args)`; on deopt materialize CP
(`backend.rs:898–923`). Self tail: jump to entry block (`backend.rs:890–896`).

**Decision — phased:**
- **Phase 1:** All calls via `StepFn`. No native-to-native calls.
- **Phase 2 non-tail:** Push BEAM CP on Erlang stack, Cranelift `call` on C
  stack. On return: reload all X from `state.x`. On deopt: materialize, return
  status 1. Cross-function tail: pop BEAM frame, jump, same depth.
- **External/`call_fun`/`apply`:** Flush state, exit to helper always.
- **BIF:** Flush live X, direct C-ABI call, reload. No GC in BIFs (ADR 0007).
- **Return:** `(status, x0, budget)` via Cranelift return values. Status 0 =
  normal. Deopt'd callee: interpreter returns via BEAM CP; native C-frames
  already unwound by status propagation.

## 5. Reductions and yield

**BeamAsm:** `FCALLS` (w22) from `c_p->fcalls` at schedule
(`process_main.cpp:229`). `i_test_yield`: `subs FCALLS,1; b.le yield`
(`instr_common.cpp:3097–3118`). `dispatch_return`: `subs FCALLS,1; b.mi yield`
(`instr_call.cpp:51–54`). Yield: flush all to `c_p`, `erts_schedule`
(`process_main.cpp:101–303`).

**Arinsal today:** `state.reds` from `p.reductions` (`jit_hook.rs:528`).
Baseline: no inline checks; helper runs interpreter accounting. Opt:
`budget` SSA value, polls at backedges/calls, deopts when ≤ 0
(`backend.rs:827–844`).

**Decision:** Baseline: `state.reds` via helper. When inlining more ops,
decrement at entry and backedges. Opt: budget SSA, poll at entry/backedge/call.
Resume: VM reads `p.ip`; if native entry exists, re-enter via jump table
(`lib.rs:447–473`).

## 6. Exceptions and deopt

**BeamAsm:** Set `freason`/`fvalue`, jump to `raise_exception_shared`
(`instr_common.cpp:78–88`). Stack walk via Erlang stack CPs. No interpreter
deopt; all code native. Trace: patch function trampoline.

**Arinsal today:** Baseline: exceptions via `jit_step` → interpreter (status
6/1). Opt: materialize frames, return status 1; interpreter resumes at
`state.ip`.

**Decision:**
1. Deopt = materialize + return status 1. Store live X to `state.x`, Y to
   Erlang stack, `state.ip` = current BEAM PC, return.
2. Exceptions: native code detects failure → deopt. Interpreter re-executes
   failing instruction and raises with correct PC/class/reason/trace.
3. No native try/catch. `try`/`catch` boundaries deopt to interpreter.
4. Stack traces correct because Erlang stack has proper materialized BEAM CPs.

## 7. Comparison summary

| Aspect | BeamAsm | Arinsal | Decision |
|---|---|---|---|
| X regs | 6 hw (`x25–x28,x15–x16`) | 16 SSA | Keep SSA; Cranelift assigns |
| E/HTOP | `x20`/`x23` | `JitState` mem | SSA values, reload after helpers |
| FCALLS | `w22` | `state.reds` mem | SSA/budget; inline at entry+backedge |
| CP | `x30` → Erlang stack | BEAM CP word | No change |
| FR | `d8–d15` | SSA f64 | Flush at safepoints |
| Frame | CP at `[E-8]` | BEAM CP via interp | Helper does it; materialize on deopt |
| GC roots | Flush X + `Live` | `flush_x` + root window | Keep window; add GC\_STRESS |
| Local call | `bl` + CP push | `StepFn` helper | Phase 1: helper; Phase 2: direct call |
| External | Export dispatch | Helper | Always helper |
| Reductions | Inline `subs` | Helper accounting | Inline at entry/backedge (Phase 2+) |
| Exception | Native handler | Deopt to interp | Same: deopt + interpreter raise |

## 8. Most likely cause of `wip/jit_calls` corruption

**Root cause:** When the opt tier makes a direct native call
(`backend.rs:898`), the callee may trigger GC (via `test_heap` or BIF).
GC rewrites roots in `state.x[0..live]` and Y slots — but `live` is the
**callee's** root window, not the caller's. The caller holds pre-call SSA
values derived from heap pointers in Cranelift registers. After the
callee returns status 0, the caller resumes using these stale values
(`backend.rs:928–936`, esp. `out[n] = original[n]` at line 933). Those
point into evacuated from-space. 0x31 = cons-cell primary tag in
reclaimed memory. Fix: reload all heap-derived values from `state.x`
after any call that may GC; treat calls as clobbering all heap SSA.

## 9. Implementation plan

**Step 1 — GC-stress mode.** `ARINSAL_GC_STRESS=1`: force minor collection
on every `p.ensure()`. Gate: `ARINSAL_GC_STRESS=1 ARINSAL_JIT=always
cargo test -p arinsal-vm --test stage1`.

**Step 2 — Fix opt post-call reload.** Reload all live X from `state.x`
after direct native call returns status 0. Gate: stage-1 under GC-stress
with `ARINSAL_OPT=1`.

**Step 3 — Shared `JitState` contract.** Extract `JitState`, status codes,
offsets, helper types to `jit-contract` module. Add layout tests.
Gate: `cargo test -p arinsal-jit -p arinsal-vm`.

**Step 4 — Inline reduction checks.** Emit `reds -= 1; if ≤ 0 return 1` at
function entry and backedges. Gate: stage-1 + reduced helper counts for
`loop`/`deep` kernels.

**Step 5 — Direct intra-module calls.** Push BEAM CP, Cranelift `call` to
callee fast fn. Reload all X on return. Materialize on deopt.
Gate: stage-1 under GC-stress; `fib` perf improvement.

**Step 6 — Self/cross-function tail calls.** Self: branch to entry block.
Cross: pop frame, jump. Gate: `loop(1M,0)` matches OTP; stack constant.

**Step 7 — Direct BIF calls.** Safe BIFs: flush X, C-ABI call, reload.
GC-BIFs: full flush, call, ensure, reload. Gate: stage-1 GC-stress.

**Step 8 — External/`call_fun` via helper.** Always exit to helper. Re-enter
native on return if entry exists. Gate: stage-1.

**Step 9 — Exception materialization.** Verify stack traces match OTP at deopt
points. Gate: `raise(1)` difftest; `try`/`catch` after callee deopt.

**Step 10 — PC maps and code reload.** Bidirectional BEAM PC ↔ native address.
Module generation check on entry. `soft_purge` succeeds only when no frame
refs old code. Gate: `code_fix` test + hot-reload difftest under GC-stress.

## 10. Supervisor review (2026-09-26)

Accepted as the phase plan, with these corrections:
1. **§8 is a hypothesis, not a finding.** It cites `crates/opt/src/backend.rs`, but `wip/jit_calls` changed the *baseline* (`crates/jit`). The mechanism (caller keeps heap-derived SSA values across a callee that may GC) is plausible for the baseline too and must be confirmed with the GC-stress mode (step 1) on `wip/jit_calls` before step 5.
2. **External calls and `call_fun` cannot stay "always helper".** `call_fun` is 17% and `call`/`call_ext*` 31% of helper executions (`docs/perf/jit-coverage.md`); Elixir's `Enum` is cross-module plus funs. After steps 5–6 are proven under GC-stress, add: step 8a — external calls through the export entry's native pointer with a code-generation check (BeamAsm: `instr_call.cpp:150–170`); step 8b — `call_fun` through the fun entry's native pointer with arity/type checks and the helper as the error path (`instr_fun.cpp:130–250`).
3. **C-stack native frames (§2.2, §4 Phase 2) are a baseline-only compromise.** Deep non-tail recursion hits `MAX_NATIVE_DEPTH` and deopts; yields and exceptions unwind by materialization. Measure the cost on deep recursion (`lists:map` over 100k) before committing to it for the optimizing tier; the long-term target remains BeamAsm-style frames on the Erlang stack (CP pushed to the Erlang stack, no C-stack recursion).
4. Every step's gate includes stage-1 difftest under `ARINSAL_GC_STRESS=1 ARINSAL_JIT=always` and kernel ns/op before/after.
