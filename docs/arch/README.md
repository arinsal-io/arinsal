# Arinsal target architecture (synthesis, 2026-09-25; measurements revised 2026-09-26)

Four reviews compared Arinsal's erts-derived design with the fastest runtimes and replaced it where the gap to Go was several times (`docs/roadmap.md` §9.0.1). This page is the decision summary and the work order; the reviews hold the evidence:

- [execution.md](execution.md) — interpreter, JIT tiers, calling convention, reductions, code generations.
- [memory.md](memory.md) — process layout, heaps, GC, JIT root maps, startup.
- [messaging.md](messaging.md) — shared regions, mailbox, scheduler.
- [data.md](data.md) — maps, ETS, binaries, lists.

The compatibility contract they rely on is [../differences.md](../differences.md): exact reduction counts, memory sizes, GC timing and sharing identity (`erts_debug:same/2`) are not part of it; everything else matches erts exactly.

## Decisions

| Area | Was (erts-like) | Now |
|---|---|---|
| Execution | Interpreter + per-function Cranelift at entry; X/FR/Y flushed around every call; whole function rejected if one op unsupported | **Tiers**: resolved-instruction interpreter (cold + deopt target) → baseline native → **optimizing tier** over hot call/loop regions: typed SSA from BEAM + `Type` chunk, guards with deopt maps, direct native calls with register-carried reduction budget, raw `i64`/`f64`, inlining across the region, virtual (non-allocated) tuples/lists, OSR. OTP tagged words stay the only materialized term format (no NaN-boxing). **Baseline now:** lazy Cranelift, one helper path per resolved instruction ([ADR](adr-baseline-backend.md)). A one-pass baseline is a prototype; adopting it waits on end-to-end A/B numbers and the owner's approval. The optimizing tier stays on Cranelift. |
| Process memory | Eager heap, 1024 X + 1024 FR per process, fresh zeroed allocations, broad GC roots | **Compact cold process** (design budget ≤768 B; measured `Process` value **352 B**, excluding owned boxes and the scheduler record), nursery on first allocation from **worker-local pooled chunks**, private moving generational heaps kept, **precise JIT root maps**, lazy startup tables (idle < 3 MiB). Spawned processes already start with a zero-word heap. |
| Large data sharing | Deep copy on every send; planned shared area with copy-on-first-send | **Immutable shared regions** with one refcount per region, region DAG, allocation-time placement of large immutable values (size-based, generic), O(1) interior-pointer ownership via page metadata, incremental virtual accounting. Used for messages and, allowed by D4, for ETS reads later. Small terms keep inline/receiver-owned fragments. |
| Scheduling | Global `Mutex<Vm>`; boxed messages reversed into a `VecDeque` | No global VM lock; the VM uses `arinsal-sched`. Worker-local queues + bounded `runnext` wake of the receiver on the sender's worker; work stealing; worker-local message slabs with ordered block publication; lazy PID table pages; stable per-process register storage. First measured follow-up: drop the retained receive-marker key on bind. |
| Maps | Persistent flatmap/HAMT only | Persistent representation for aliased values **plus** a process-owned **editable map** (key/value array + Swiss-style fingerprint index) for values proven consumed by load-time linearity analysis; freeze to canonical OTP layout on escape. |
| ETS | Copy in/out, crate not wired | Registry is wired (`Table` under a registry mutex; `ConcurrentTable` is not the active path). The per-operation bucket scan is fixed. Next: sharded handles that do not hold that mutex across ops; shared-region reads stay a later step. |
| Binaries/lists | Materialized intermediate lists, `Vec`-based list BIFs | Native bounded byte cursor; **virtual-list fusion** of pure producers and read-only folds in the optimizing tier (materialize on escape/exception/trace); list BIFs as direct cons traversals with chunked traps. |

Nothing may special-case benchmark code shapes; every mechanism is judged on variant kernels too.

## Predicted outcome (not measured yet)

| Benchmark | Go (ms / MiB) | Target (ms / MiB) | Owner review |
|---|---|---|---|
| fib | 31.7–36.8 / 3.5 | 30 / 3.3 | execution |
| nbody | 313 / 3.6 | 280 / 3.4 | execution |
| trees | 1178–1243 / 26 | 980–1100 / 22 | execution + memory |
| map_update / _small | 24.7 / 3.6, 20.3 / 3.5 | 21 / 3.2, 18 / 3.1 | data |
| binary_parse | 62.4 / 132.8 | 50 / 132 | data + execution |
| ets (gate: erts ETS; Go informational) | 246 / 10 | 205 / 8.5 | data |
| pingpong / ring | 306 / 3.6, 383 / 6.5 | 250 / 3.2, 300 / 5.2 | messaging |
| fanin / fanout | 962 / 6.6, 158 / 6.6 | 750 / 5.5, 130 / 5.0 | messaging |
| forward / broadcast / bigmsg | 47.6 / 4.3, 3.9 / 7.1, 15 / 10 | 40 / 4.0, 3.4 / 6.5, 13 / 7.5 | messaging + data |
| tasks_100k / tasks_1m | 99 / 259, 1206 / 2567 | 80 / 100, 950 / 940 | memory + messaging |
| idle | 3.3 wall / 3.5 | 2.7 / 3.0 | memory |

## Measured confirmation (2026-09-26)

The 2026-09-25 confirmation predates the coverage measurements. Sources: [execution survey](../perf/execution-survey.md), [baseline ADR](adr-baseline-backend.md).

On five `.beam` kernels the current JIT leaves the interpreter floor in place except fib. Tail step: interpreter 33.59 ns, default JIT 33.17, forced JIT 33.65, against erts 3.56 and Go 0.338. Byte match stays at 72.14–73.95 ns (erts 7.95, Go 0.503). fib(22) drops from 57.91 ns/call interpreted to 32.30 forced (~1.8×) and is still about 29× Go (1.110 ns). List map/fold gets slower under forced JIT (1,286.75 → 1,800.35 ns/element) because the hot traversal stays interpreted.

Current `JitEngine::compile` covers OTP 4,940/103,394 functions (4.8%) and Elixir 1,201/18,300 (6.6%), and **no** module in either corpus. Successful compiles cost 34,076 µs per 1,000 accepted OTP ops and 32,099 µs per 1,000 accepted Elixir ops. The ADR's 532-module probe measured 33,726 µs/1k accepted ops and 71.7 B/op (Fastalloc 26,284 µs/1k and 145.0 B/op: 22% less compile time, about twice the code). A straight-line model costs 4,412 µs/1k on Cranelift and 14 µs/1k on a one-pass AArch64 emitter (the survey's 315× ratio on that mix only).

Eager Cranelift over every loaded operation, including preloaded, projects to 8.18 s for an `erl` boot, 16.84 s for `elixir -e ':ok'`, 23.78 s for `mix test`, and 22.36 s for `mix compile --force`. Observed OTP walls were 176.4–180.4 ms, 319.9 ms, 569.2 ms, and 869.2 ms. The ADR's Arinsal table is 504.4 / 5,474.3 / 7,724.0 ms with the current JIT and 488.6 / 4,959.6 / 6,772.2 ms interpreter-only. `mix test` current-JIT runs ranged 4.86–7.05 s versus 4.38–5.37 s interpreter-only; force compile ranged 7.65–10.04 s versus 6.67–6.87 s. That JIT did not improve these short commands.

**Baseline now:** lazy Cranelift with a helper for every resolved instruction. **One-pass baseline:** prototype only, until end-to-end A/B numbers and the owner decide. Hot call and loop regions still go to the optimizing tier. Interpreter polishing is not the performance strategy.

Other corrections from the same wave: the VM `Process` value is **352 bytes**, not the older 672-byte reading ([memory survey](../perf/memory-processes-survey.md)). The VM uses `arinsal-sched`; four-worker atom ping-pong is 1,225 ns/round trip (erts 485; Go gate 306) and the one-thread mailbox primitive is 23–26 ns. ETS lookup in the quick suite is 0.0363× erts after the flag fix; `lists:reverse` is 0.149× erts after block allocation, 0.151× on a later rebuild ([data survey](../perf/data-survey.md)).

## Performance research index

- [execution-survey.md](../perf/execution-survey.md) — Interpreter and current-JIT floors on five kernels; OTP/Elixir functions compiled 4.8%/6.6%; modeled Cranelift versus one-pass AArch64 compile cost.
- [memory-processes-survey.md](../perf/memory-processes-survey.md) — Cons, tuple, GC sizing, 352-byte `Process`, mailbox, monitor-marker growth, and exception cost versus erts.
- [data-survey.md](../perf/data-survey.md) — ETS `info()` scan and `lists:reverse` fragment fixes; BIF-call envelope; map and binary per-op cost versus erts.
- [runtime-defaults.md](../perf/runtime-defaults.md) — OTP 29.1.1 `system_info` defaults on this host, Arinsal environment switches, and emulator flags whose runtime effect is still incomplete (`+S` sets the worker count).
- [go-analysis.md](../perf/go-analysis.md) — Five-run Go 1.25.7 kernel, wall, and peak-RSS gates for the `tools/bench/compare.py` suite.

Same-wave architecture notes, not under `docs/perf/`: [safety.md](safety.md), [adr-baseline-backend.md](adr-baseline-backend.md).

## Work order

**Wave 0 — independent, start now** (no overlap with in-flight work):
- `opt_ir`: new optimizing-tier crate — SSA IR from resolved instructions, deopt/state maps, direct-call ABI with register-carried budget; first gate fib < Go (execution §migration 2–3).
- `regions`: shared immutable regions in `arinsal-term` — region allocator, page metadata ownership, seal, refcount DAG, virtual accounting; micro gate: first and repeated send of a 65,536-cons list < 0.1 ms (messaging §migration 2).
- `sched_mailbox`: `arinsal-sched` — worker-local message slabs, block publication, bounded `runnext`, local work without global injector, lazy PID pages (messaging §migration 3).
- `term_ops`: `arinsal-term` general term operations — exact equality separate from ordering, child iteration without host vectors, bulk contiguous-list copy (data 1F).
- Benchmark history is regenerated under ignored `tools/bench/history/`; the current checked-in kernel baseline is under `tools/bench/baseline/`.

**In flight, kept:** `s2_proc2` (global lock removal; its deep-copy envelope and register copies get replaced later), `maps_transient` (must meet data.md's alias/escape/path-ownership proof gate), `vm_binparse2` (cursor + generic fusion), `gc_trees` (GC sizing; feeds memory M2). The baseline tier is lazy Cranelift full-helper coverage ([ADR](adr-baseline-backend.md)); per-function rejection is not the final design. A one-pass emitter becomes the baseline only if end-to-end numbers say so.

**Wave 1 — after `s2_proc2` merges:** compact process layout (memory M1; spawned heaps are already zero-word, the measured header is 352 B, cold RSS is unmeasured), pooled heap chunks (M2), ETS handles that do not hold the registry mutex (data 1C; the registry and the `info()` fix are in), remaining list BIFs (data 1E; `lists:reverse` block allocation is in), startup/idle (M5), integrate `regions` into send/receive, mailbox slabs and bounded `runnext` (`sched_mailbox`; the VM already uses `arinsal-sched`). Release the reserved receive-marker key on bind before the next mailbox rewrite.

**Wave 2 — on top of `opt_ir`:** float/virtual-object regions (nbody), precise root maps + allocation grouping (trees, memory M3), editable map index in the optimizing tier (data 1B), virtual-list fusion (binary_parse), code generations/tracing deopt (execution §migration 8).

Each task's acceptance gate is the Go number (time and RSS) on unmodified benchmarks plus variant kernels, with erts-differential correctness.
