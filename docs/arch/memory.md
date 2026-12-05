# Memory architecture review (OTP 29.1.1)

Measurements revised 2026-09-26 from the
[memory and process survey](../perf/memory-processes-survey.md).
Host defaults (`min_heap_size` 233 words, `process_limit` 1,048,576) are in
[runtime defaults](../perf/runtime-defaults.md).

## Decision

Keep **private, moving process heaps**, but change their physical allocation and
the JIT contract. A cold process should be a compact slab record with a small
inline register and stack area; allocate a private nursery only on demand. Give
active processes reusable, worker-local heap chunks and retain the per-process
generational copying collector. Make JIT liveness maps precise enough to reclaim
an empty nursery in constant time, and publish large immutable messages into a
separate, refcounted graph area with no pointers back into private heaps.
Use an arena reset at a safe point when the live young set is empty; never infer
this from benchmark code shape. This revises [ADR 0006](../adr/0006-process-memory.md)
and extends [ADR 0007](../adr/0007-gc-points.md) while retaining their isolation
and instruction-boundary requirements.

The runner-up is a Go-like, global non-moving mark/sweep heap with per-worker
size-class caches. It would simplify sharing but charge every live process to
global scans and introduce pointer barriers, ownership/accounting tables, and
harder local pause and `process_info` semantics. No measured evidence here
shows that its allocation path beats the existing bump cursor. The present
copying *policy* and root representation, rather than copying collection
itself, explain much of the current cost.

The project gate is **strictly lower median kernel time, wall time, and peak
RSS than Go for every case in [`tools/bench/compare.py`](../../tools/bench/compare.py#L24)**,
with exact results from the unmodified BEAM. `idle` uses wall time because
its printed kernel time rounds to zero. This is the rule in
[`docs/roadmap.md` §9.0](../roadmap.md) and the more precise
[`docs/perf/go-analysis.md`](../perf/go-analysis.md). The requested §9.0.1
does not exist in this checkout; §9.1 follows §9.0.

## Evidence and measurement quality

All local measurements below are from this worktree on the M1 Pro on
2026-09-25. `tmp/memory/measure.py` (ignored scratch artifact) runs the
release CLI or a release Go binary under `gtime -f %M`; `ARINSAL_STATS=1`
provides elapsed GC time. The three runs were **diagnostic**, not gate runs:
the load average was 14.6 and Go's `trees` time varied by 2.6×.
The gate reference is the earlier five-run measurement in
[`go-analysis.md`](../perf/go-analysis.md#trees), made with
`tools/bench/compare.py --runs 5 --warmup 1`.

| Case | Go gate, kernel / wall / peak RSS | Arinsal supplied | Local diagnostic (3 runs) |
|---|---:|---:|---:|
| trees 18 | 1177.8 / 1186.1 ms / 26.4 MiB | 3453–4244 ms / 81.7 MiB | kernel 4424, 7832, 5179 ms; RSS 82.6, 82.3, 81.9 MiB |
| idle | 0.0 / 3.3 ms / 3.5 MiB | 3.1 MiB | RSS 3.88–3.89 MiB; Python+`gtime` wall is not comparable to hyperfine |
| tasks_100k | 99.0 / 102.5 ms / 259.3 MiB | no integrated value | VM cannot execute full case here |
| tasks_1m | 1205.6 / 1203.9 ms / 2567.2 MiB | 2174 ms / 1914 MiB | VM cannot execute full case here |

`trees 18` makes **33,204,912 Erlang two-tuples**, 760.0 MiB of term
payload allocation, versus **66,759,344 Go nodes**, 1018.7 MiB of 16-byte
payload. These counts follow directly from [the two kernels](../../tools/bench/kernels/bench.erl#L9)
and [Go's leaf allocation](../../tools/bench/vs-go/bench.go#L21); the Erlang `nil`
leaf is immediate. Thus the 3× RSS gap is not explained by a larger total
payload allocation. A depth-18 Erlang tree occupies about 6.0 MiB while
being built; repeated collections and simultaneously resident young,
old, and to-space capacities can account for much more. The precise peak
space split was not observable with the current counters.

The three local `trees` runs each did **7,087 collections**. Measured
`GC_NS` was 1169, 2061, and 1037 ms: **26.4%, 26.3%, and 20.0%** of
the paired kernel time. The remaining 73.6–80.0% contains JIT tuple
construction, recursive calls, check traversal, reductions, and any
unmeasured runtime work. The fastest run's non-GC residual was
**3254 ms**; even perfect elimination of GC from that run would still
be 2.76× the Go gate. This is an Amdahl bound for a **GC-only change**,
not a fundamental lower bound for private heaps. The current JIT did
compile `mk/1`, `check/1`, and `tree_loop/3`
(`ARINSAL_JIT_TRACE=1`). macOS `sample` could not examine the process,
and `xctrace` could not create its Instruments cache in this sandbox,
so finer wall-time attribution remains unmeasured.

The code explains plausible costs:

* [`ProcessHeap::alloc`](../../crates/term/src/heap.rs#L251) is
  already a bump/check path. The JIT also writes tuples in place
  ([`put_tuple`](../../crates/jit/src/lib.rs#L1477)), but it
  checks space and can flush X registers at every allocation
  ([`ensure_space`](../../crates/jit/src/lib.rs#L1343)).
* [`collect`](../../crates/term/src/gc.rs#L518) can first
  traverse the young graph into a `HashSet` to determine its size,
  then allocate and zero a fresh `ProcessHeap`, and then copy the
  graph. It may perform a second copying pass on a sparse full sweep.
  These are source observations, not separately timed fractions.
* The collector's explicit roots are a slice of X registers plus Y
  stack words. The JIT asks for **1024 live X registers** at tuple
  allocation ([source](../../crates/jit/src/lib.rs#L1490)),
  while [`Process::ensure`](../../crates/vm/src/lib.rs#L224)
  scans the supplied prefix. Conservative root retention can keep
  trees alive after their last use. A liveness map is therefore
  necessary for both speed and heap reset.
* The 2026-09-25 assembly reading (672-byte `Process`, 472-byte
  `ProcessHeap`) is superseded for the header. On 2026-09-26,
  `size_of::<Process>()` is **352 bytes**, excluding owned
  allocations and the scheduler record
  ([survey](../perf/memory-processes-survey.md)). `Process::new`
  still boxes 1,024-entry X and FR arrays (8 KiB each), a 64-word
  initial heap, and an 8,192-word policy minimum. Isolated
  create/drop is 466–485 ns. Spawned children use
  `with_registers` with a zero-word heap and a 64-word growth
  minimum; a feature counter measured ~115–130 ns per construction
  including a clock read, about 4% of the 2,923 ns linked
  spawn/exit cycle. A zero-word `ProcessHeap` create/drop is 5.9 ns
  versus 33.6 ns for an eager 64-word block. The 472-byte heap-struct
  figure was not repeated in that survey. The 352-byte value still
  excludes the scheduler record; cold-process RSS is unmeasured, and
  the supplied 1914 MiB `tasks_1m` result cannot validate the
  integrated budget.

The isolated `tmp/memory/allocator.c` proxy measured three repeats on
this host: 24-byte arena writes **0.55–0.56 ns/op**, 24-byte
`malloc`/`free` **27.65–27.72 ns/op**, and a relaxed atomic
increment/decrement pair **3.94–3.98 ns/op**. The arena fit in cache,
had no GC, and used volatile fields to prevent elimination. These
numbers bound simple mechanisms; they are **not** predicted BEAM costs
or cross-runtime benchmark results.

For an OTP semantic anchor, one-shot
`erl -noshell -eval 'P=spawn(fun()->receive go -> ok end end), io:format("~p~n",[process_info(P,[memory,heap_size,total_heap_size,stack_size,garbage_collection])]), P ! go, halt().'`
reported `memory=2624`, `heap_size=233`,
`total_heap_size=233`, and `stack_size=1` on OTP 29.1.1.
The **233-word reported minimum is already 1864 bytes**. Exact
numeric introspection can still coexist with a sub-1-KiB physical
process if the runtime reserves **logical** capacity and materializes
backing storage before the process actually uses it. That is a design
hypothesis: physical growth within the logical capacity must not
emit a visible GC event or alter the reported values. It needs an
OTP differential test at each transition.

## Measured update (2026-09-26)

[Memory and process survey](../perf/memory-processes-survey.md). One
representative paired block, median of three runs, shared host. These are
subsystem diagnostics, not five-run Go gates. The 2026-09-25 `trees` / `idle`
table above stays that day's diagnostic.

| Kernel | Arinsal | ERTS |
| --- | ---: | ---: |
| Cons, 100k | 196 ns | 17 ns |
| Nested two-tuple, 100k | 215 ns | 29 ns |
| Minor GC, 1 MiB live cons | 1.50–1.63 ms/MiB | — |
| Same collector, sizing pass skipped | 0.77–0.79 ms/MiB | — |
| Minor GC, 1 MiB dead cons | 0.006 ms/MiB | — |

Checked bump plus writes is 3.5 ns/cons and a local cursor is 2.8 ns, so the
word allocator does not explain 196–215 ns/object. A wider bump range in the
same survey is 3.1–3.7 ns, and the cursor saves 0.6–0.9 ns. On a 100k cons
run, recorded GC was 20.6% of 20.27 ms (`GC_NS=4166916`); on the tuple run,
25.7% of 21.54 ms (`GC_NS=5543956`). A 20-million-cons run took 7.45 s with
1.08 s recorded GC (14.5%). A later block at load average 12.74 measured
219/24 ns (Arinsal/erts) for cons. A later busy-host GC run measured 2.24
versus 1.03 ms/MiB and kept the roughly twofold ratio.

Private heaps, lazy spawn storage, precise roots, and dropping the redundant
sizing pass stay the plan (M2, M3). Further header compaction waits: the
constructor is about 4% of linked spawn/exit, and cold-process RSS was not
remeasured. Mailbox, monitor-marker, and `gen_server:call` numbers are in
[messaging.md](messaging.md).

## Runtime survey

The costs in this table are either source-derived object payloads, the
local proxy above, or workload-level measurements. A missing portable
ns/op value is stated rather than manufactured.

| Runtime | Mechanism and cost evidence | What transfers to BEAM |
|---|---|---|
| **ERTS 17.1** | Private stack/heap, generational Cheney copying, off-heap large objects; a two-tuple is 3 words = **24 B**. The OTP [GC design](https://github.com/erlang/otp/blob/OTP-29.1.1/erts/emulator/internal_doc/GarbageCollection.md#the-collector) explains local roots, high-water promotion, and fragments. The measured empty waiting process reports **2624 B**, not a physical RSS delta. | Preserve local collection and immutable old-to-young invariant. Avoid blindly preserving its heap sizing: this project's 81.7 MiB trees peak loses to Go. |
| **Go 1.25.7** | Concurrent, non-moving, precise mark/sweep; per-P size-class caches and a free-slot bitmap fast path ([`mgc.go:5–10`](../../ref/go-1.25.7/src/runtime/mgc.go#L5), [`malloc.go:931–946`](../../ref/go-1.25.7/src/runtime/malloc.go#L931)). A tree node is **16 B**; measured trees is **17.6 ns/Go node** inclusive of check and GC. Mark-phase barriers and assists are conditional ([`malloc.go:1046–49,1310–15`](../../ref/go-1.25.7/src/runtime/malloc.go#L1046)). `stackMin=2048` bytes ([source](../../ref/go-1.25.7/src/runtime/stack.go#L75)); measured tasks is **~2.63 KiB/goroutine** above idle. | Borrow per-worker caching and batch reclamation. A global heap would weaken process-local GC pauses and complicate exact per-process memory/GC accounting; its 16 B node is not a directly comparable representation because Erlang needs half as many objects here. |
| **OCaml 5** | Each domain bump-allocates in a private minor arena; minor collection is parallel but globally synchronized, and the shared major is mostly concurrent ([manual](https://ocaml.org/manual/5.3/parallelism.html), [design](https://github.com/ocaml-multicore/docs/blob/main/ocaml_5_design.md#garbage-collection)). A two-field block has one header plus two words, **24 B** on 64-bit OCaml ([layout](https://ocaml.org/docs/memory-representation)); no comparable ns/op measured here. | Use worker-local nursery chunk supply. A shared major for arbitrary BEAM terms introduces cross-process pointers and a shared pause/accounting problem; restrict sharing to immutable published graphs. |
| **GHC RTS** | Allocation goes straight through a nursery cursor, supplied in blocks; the [RTS guide](https://ghc.gitlab.haskell.org/ghc/doc/users_guide/runtime_control.html) gives **4 MiB default nursery per capability** and explains the GC/cache trade-off. [Storage source](https://github.com/ghc/ghc/blob/master/docs/storage-mgt/sm.tex#L2581) describes block refill. The local 24 B arena proxy is **0.55 ns/op** for a cache-resident write, not GHC throughput. | Borrow chunk reuse and cheap bulk reset. A fixed multi-MiB nursery *per process* would destroy `tasks_1m` RSS; chunks must be private only for active allocators and returned to worker pools. |
| **HotSpot** | Default thread-local allocation buffers in the young generation ([Java option](https://docs.oracle.com/en/java/javase/22/docs/specs/man/java.html#xxusetlab)); generational collectors evacuate survivors. With compressed references, a two-reference object is approximately **24 B** after header and alignment ([OpenJDK layout study](https://cr.openjdk.org/~shade/papers/2013-shipilev-fieldlayout-rc3.pdf)); this varies with VM flags. No Java ns/op measurement here. | Borrow batched cursor checks/TLAB refill. A TLAB per BEAM process wastes memory; a TLAB per scheduler worker can supply process-owned chunks while it runs. |
| **Pony ORCA** | Actor-owned reclamation combines local mark/sweep and cross-actor reference accounting without a global collector or read/write barriers ([paper](https://www.ponylang.io/media/papers/orca_gc_and_type_system_co-design_for_actor_languages.pdf), §§4–6). Its paper reports **21% mutator tracing overhead** for a large mutable graph in `heavyRing`; read-only graphs avoid that traversal (§6.5). The local atomic ref pair proxy is **~3.96 ns** before queue or graph costs. | Keep the insight that published immutable graphs need handle-level ownership, not per-edge copy. ORCA's zero-copy mutable transfer relies on Pony capability proofs unavailable to unmodified BEAM modules and NIFs; wholesale adoption is a semantic risk. |
| **Region/arena lifetime** | Bump allocation and release a whole chunk at once; the local proxy gives **0.55 ns/24 B write** and **27.7 ns** for a matched allocator call/free. No language runtime or GC overhead is included. | Use for a process that exits and for a nursery proved dead at a safe point. An unbounded receive loop or escaped message needs normal tracing GC; an arena-only runtime leaks. |

These mechanisms do not supply a transferable absolute ns/op for arbitrary
term creation. In particular, Go's measured `trees` result includes work
that Erlang's `nil` leaves avoid, while Pony's paper compares different
languages and message semantics. The source-derived bytes and our proxy
costs are useful constraints, not a substitute for integrated benchmarks.

## Proposed physical layout and collection

For a process with no links, monitors, timer, float use, or allocated term
graph, a **plausible engineering floor is ~384–512 B**, before allocator
slack and the parent process's PID lists. It is not an achieved or proven
minimum. A lower figure would require measuring a concrete compact
header plus mailbox protocol, because signal ordering and process-table
reclamation cannot disappear. The acceptance target is **at most 768 B
physically resident per cold waiting process**:

| Cold-process component | Design budget |
|---|---:|
| PID, state, reductions, code/continuation, group leader | 96 B |
| MPSC input and private receive queue heads | 64 B |
| Eight inline X registers | 64 B |
| Contiguous inline stack/heap prefix, 32 words | 256 B |
| Compact GC/heap descriptor; optional owner lists elsewhere | 48 B |
| Process-table slot and slab metadata | 32 B |
| Optional-state pointers, accounting, alignment | 128 B |
| Additional fragmentation headroom | 80 B |
| **Target total** | **768 B** |

The prefix is owned by the process and may be smaller for a pure
receive-only task; 32 words is a capacity assumption for the budget,
not a claim about OTP's 233-word reported minimum. On first growth,
the process pays for a separately allocated chunk. The `tasks` RSS
model adds parent lists and temporary allocator slack to this budget.

1. **Cold process slab.** Target **704–768 physical bytes per waiting
   process**, including process table, scheduler/mailbox header, eight
   inline X words, a few Y/continuation words, and allocator slack.
   Store sparse links, monitors, timers, tracing state, large X and FR
   arrays, and full GC ownership lists behind optional pointers.
   A process that only receives an atom need not allocate a term heap.
   Track the OTP-compatible logical initial heap capacity separately
   from the physical inline prefix, and materialize the rest before
   an instruction can exceed that prefix without charging a GC cycle.
   A function's verified register demand triggers extension; the VM
   still supports 1024 registers. An active heap begins with a small
   inline or pooled chunk and grows under `+h` and
   `min_heap_size`. This is a **budget**, not an achieved measurement.
   The measured header is 352 B and excludes owned allocations and the
   scheduler record; a compact record's RSS effect is still unmeasured.
   Spawned processes already start with a zero-word heap.
2. **Private nursery from worker pools.** Retain tagged terms and tuple
   layouts. Allocate into one current process-owned chunk with a
   top/limit pair and batch a BEAM `test_heap` reservation over the
   following allocation sequence. Return empty chunks to the worker
   pool; retain a bounded recent high-water size for a hot process.
   Size from live bytes *after* collection, not an extra `HashSet`
   graph pass. Reuse/commit destination pages only as copied. Cap
   retained old space and force a full sweep when old occupancy is
   mostly dead, so the peak is bounded by live graph + active nursery
   + one destination + shared data. Process exit frees chunks in bulk.
3. **Precise JIT safe points.** For every potentially collecting
   instruction, call, allocation slow path, reduction yield, and
   deoptimization exit, emit a map of tagged X/Y values and machine
   spills. Materialize only those roots to a shadow frame before a
   moving GC; reload rewritten pointers afterward. Keep raw interior
   pointers out of safe points or describe base+offset. Pin the code
   version/module referenced by the frame across hot loading.
   The current [JIT state](../../crates/jit/src/lib.rs#L27)
   and [callback](../../crates/vm/src/jit_hook.rs#L220)
   are a useful interface, but `live=1024` is not a stack map.
   A fast path can execute between safe points; long loops and calls
   must still poll reductions, pending signals, and tracing at the
   correct BEAM boundary. On a slow path, materialize before GC or
   interpreter fallback; never move a heap while untracked Rust BIF
   or NIF locals exist.
4. **Shared immutable graph area.** Keep ADR 0003's boxed handle.
   Copy/freeze a graph once at publication, and allow a shared segment
   to point only to older shared segments, literals, and immutable
   binary owners, never into a private heap. The process heap and
   mailbox hold root handles. Each send/receive transfers or increments
   a *handle* reference, not every cons; local GC updates root
   accounting on a collection and process exit releases all roots.
   Use epoch protection while a mailbox producer publishes and while
   a receiver detaches. Forbid inter-segment cycles by creation order,
   or trace them explicitly; plain reference counts would leak cycles.
   This is coordinated with the messaging review, not a license to
   share mutable sub-binaries, NIF environment storage, or partially
   built terms.

### Semantic constraints

* **Isolation and copying.** Erlang cannot mutate normal terms, so
  pointer identity should not be observable through ordinary term
  operations. Nonetheless `process_info(messages)`, tracing,
  `erts_debug`, NIF term access, and binary ownership can reveal
  representation effects. Differential-test these at publication and
  after sender death. Preserve the logical copied value even when
  physical storage is shared. Off-heap writable binaries must freeze
  or copy before publication.
* **GC controls.** `garbage_collect/1,2`, `fullsweep_after`,
  `max_heap_size`, `hibernate`, `+h`, and GC trace events apply to
  the private heap. Count reachable shared storage in a documented
  virtual budget to trigger GC and max-heap checks; specify and test
  the exact `process_info(heap_size)`, `total_heap_size`,
  `memory`, and binary-owner reports. ERTS reports allocator accounting,
  not RSS: a logical 233-word reserve may be reported before all of
  its backing is resident. Test whether OTP's values remain stable
  through physical materialization. Any remaining numeric difference
  requires a documented compatibility decision in
  `docs/differences.md`; RSS itself must always be measured from the OS.
* **Exceptions and code loading.** A failed allocation returns the
  same `system_limit`/max-heap error path with the correct frame,
  after making the JIT state inspectable. A code-version pin prevents
  GC walking obsolete stack-map metadata. Tracing or NIF entry
  materializes terms before exposing them.
* **No global stop.** Local heap collection pauses only its process.
  Shared-area reclamation must not require a global safepoint; root
  publication and epoch reclamation are the synchronization boundary.

## Cost model and falsifiable targets

These are **predictions**, not achieved results. Times include the
unmodified BEAM workload. The required gate uses five quiet runs and
the actual Go median on the same machine. RSS includes runtime
startup, live process state, allocator slack, and shared data.

| Case | Go gate, kernel / wall / RSS | Predicted Arinsal kernel / wall / RSS | Derivation and main uncertainty |
|---|---:|---:|---|
| `trees 18` | 1178 / 1186 ms / 26.4 MiB | **980 / <1186 ms / 22 MiB** | 33.2M tuples × **29.5 ns/tuple** inclusive of check: ~780 ms native build/traverse, ~150 ms GC, ~50 ms JIT/runtime. Requires 4.2× reduction of the fastest measured non-GC residual; high risk. 8 MiB active nursery + 8 MiB evacuation capacity + ~6 MiB startup/slack; avoid simultaneously retaining dead old trees. |
| `tasks_100k` | 99 / 102.5 ms / 259.3 MiB | **80 / <102.5 ms / 100 MiB** | ~0.8 µs per spawn, wait, atom send, wake, exit; ~0.75 KiB cold process plus parent lists, tables, and slab slack. Integrated VM/scheduler currently absent; high risk. |
| `tasks_1m` | 1206 / 1204 ms / 2567 MiB | **950 / <1204 ms / 940 MiB** | ~0.95 µs per task; ~0.75 KiB cold process + ~0.19 KiB/task transient parent lists and allocator slack. Scaling and reclamation must be measured, not extrapolated from scheduler-only dummy tasks. |
| `idle` | 0 / 3.3 ms / 3.5 MiB | **0 / 2.7 ms / 3.0 MiB** | No process term heap, lazy JIT and register storage, lazy code tables. Startup shifts must be counted in every non-idle wall gate. |

The `trees` prediction aligns with the earlier
[`go-analysis.md` estimate](../perf/go-analysis.md#trees) for time but
uses a less aggressive 22 MiB RSS. `tasks` predictions assume a
sub-1-KiB *integrated* cold process; they should be rejected if the
layout prototype or five-run gate cannot achieve it. If the tree
native path remains above ~3.25 s after GC optimization, the
remaining work is in JIT calls/root traffic and traversal, not an
argument for global mark/sweep.

The shared-area path also has memory gates outside the four primary
cases: `forward` **<4.3 MiB** and `broadcast` **<7.1 MiB**
while beating the corresponding Go time gates
([analysis](../perf/go-analysis.md#forward)). A root-handle send
should be O(1) in graph size; the local ~4 ns atomic pair proxy omits
mailbox work. `binary_parse` must stay below **132.8 MiB**, and
`bigmsg` below **10.0 MiB**. These are *gate values*, not achieved
shared-heap predictions.

## Migration work and parallel ownership

First freeze the interface between the compact process header, root
maps, and heap chunks. Then independent owners can work in parallel
on layout, GC, JIT, and shared-message publication, integrating each
behind the same benchmark gate. Every task requires differential
tests against OTP 29.1.1 where terms or introspection change.

| Task | Keep / replace | Acceptance gate |
|---|---|---|
| **M1: Process layout + scheduler integration** | Keep PID, mailbox ordering, reductions. Replace eager 1024 X + 1024 FR boxes and eager `ProcessHeap` with a compact inline prefix and optional extensions; unify VM and scheduler process records. | Unmodified `tasks_100k` **<99.0 ms kernel, <102.5 ms wall, <259.3 MiB RSS**; then `tasks_1m` **<1205.6 / <1203.9 ms, <2567.2 MiB**. Also measure <1 KiB physical cold-process delta and verify `process_info`, links, monitors, tracing. |
| **M2: Pooled private heap + GC sizing** | Keep term tags, copying scan, fragments, off-heap owners, per-process controls. Replace fresh zeroed heap allocation, graph-sizing `HashSet`, and excessive old/young retention with pooled, page-committed chunks and measured live-byte growth. | `trees` **<26.4 MiB RSS**, GC time **<200 ms**, exact result and OTP GC-control differentials. Combined JIT+GC task must pass **<1177.8 ms kernel / <1186.1 wall**. |
| **M3: Precise JIT maps + allocation grouping** | Keep Cranelift and explicit instruction-boundary GC. Replace `live=1024`, broad X flush/reload, and per-tuple slow checks where a verified BEAM reservation covers several allocations. | Unmodified `trees` **<1177.8 ms kernel, <1186.1 ms wall, <26.4 MiB RSS**; force GC/deopt at every map, compare results, reductions, exceptions, stack traces, and hot-code loading with OTP. |
| **M4: Immutable publication** | Keep ADR 0003 tag and per-process private heaps. Replace repeated large-message copies with graph segments and root handles, coordinated with mailbox owner. | `forward` **<47.6 / <50.4 ms, <4.3 MiB** and `broadcast` **<3.9 / <8.2 ms, <7.1 MiB**; sender death, receiver exit, NIF and tracing differential tests. |
| **M5: Startup + universal RSS gate** | Keep CLI protocol. Defer JIT engine and optional VM tables until first use; extend comparison reporting to reject any case with median kernel, wall, or RSS at/above Go. | `idle` **<3.3 ms wall and <3.5 MiB RSS**. Run all 17 cases in `tools/bench/compare.py` with ≥5 samples, equal results, and a quiet rerun for CV >5%; publish each RSS gate, including fib 3.5, nbody 3.6, map cases 3.6/3.5, ring 6.5, pingpong 3.6, ETS 10, fanin/fanout 6.6, and binary_parse 132.8 MiB. |

M1's compact process interface and M3's root-map format need one
short design freeze; M2's chunk allocator and M5's startup work can
proceed independently, and M4 can proceed with the messaging owner
once root handles are defined. The old S1.2/S2.5 copying collector
**algorithm remains useful**, but its eager contiguous-allocation
implementation and the unverified assumption that generational GC
alone wins `trees` are obsolete. S2.8's one-time large-message copy
remains useful but must become a graph-lifetime protocol; a raw
refcounted pointer in a term is insufficient. The present standalone
scheduler's dummy-task memory result does not close either integrated
`tasks` gate.

## Validation needed before implementation is accepted

Run unmodified `tools/bench/kernels/bench.erl` and Go with the same release builds
and arguments, five or more runs, a warmup, stable host load, and
median kernel/wall/peak RSS from separate measurements as
[`tools/bench/compare.py`](../../tools/bench/compare.py#L164) does. Require
strict RSS wins on **every** row, not merely on `trees` and
`tasks`. The present Go RSS gates, in MiB, are:

| Benchmark | RSS gate | Benchmark | RSS gate | Benchmark | RSS gate |
|---|---:|---|---:|---|---:|
| fib | 3.5 | trees | 26.4 | nbody | 3.6 |
| idle | 3.5 | tasks_100k | 259.3 | tasks_1m | 2567.2 |
| ring | 6.5 | pingpong | 3.6 | bigmsg | 10.0 |
| map_update | 3.6 | map_update_small | 3.5 | binary_parse | 132.8 |
| ets | 10.0 | fanin | 6.6 | fanout | 6.6 |
| forward | 4.3 | broadcast | 7.1 | | |

These are measured reference medians from
[`go-analysis.md`](../perf/go-analysis.md#measurement-and-interpretation);
recompute them when the Go toolchain or machine changes. For
moving-heap safety, force collection on each safe point
in debug runs, and verify every JIT exit, interpreter transition,
signal/tracing interruption, BIF/NIF call, hot-code purge, and
stack-map rewrite against one-shot OTP references. Record GC cycles,
copied/promoted words, nursery/old/to-space peak capacities,
per-process resident bytes, and JIT time by category in a future
instrumented build; the current counters expose only aggregate GC
time.
