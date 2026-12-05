# Data architecture: maps, ETS, binaries, and lists

Status: architecture recommendation, 2026-09-25; measurements revised 2026-09-26.
Reference behavior is Erlang/OTP 29.1.1. Performance estimates below are
targets, not achieved results, except where the
[data survey](../perf/data-survey.md) records a landed fix. This review
changed no production crate; the survey's ETS-flag and `lists:reverse`
fixes landed in the VM after it.

## Decision

Use **two representations for maps**: the existing canonical persistent flatmap/HAMT for observable, aliased values, and a process-owned editable map for a *proved consumptive* value. The editable map keeps a compact key/value array and a Swiss-style fingerprint index; an existing-key update overwrites one value word. Small maps need this index too: a 32-key sorted flatmap still performs a linear or binary search on every update. Freeze an editable map to the OTP layout before aliasing or exposure where its representation or iteration is observable. This extends the in-flight `maps_transient` idea; the load-time linearity bit and epoch owner alone are insufficient without an escape barrier and exclusive ownership of the edited path.

The VM registry is wired to `Table` under a registry mutex; `ConcurrentTable` is not the active path ([data survey](../perf/data-survey.md)). Direct option flags replaced a per-operation full-bucket `info()` scan. Next, use the crate's sharded immediate-pair slots without holding that mutex across operations. General objects remain copied on insert and lookup until a logical-copy view can reproduce `erts_debug:same/2`, process memory accounting, GC and NIF lifetimes. A guarded, epoch-reclaimed read path is a later experiment after that handle path is measured. For binary parsing, keep refcounted off-heap bytes and sub-binary semantics, but add a native bounded byte cursor and generic producer/consumer fusion: a short-lived `binary:bin_to_list` result consumed by a proven list fold can be represented as a virtual list and materialized on escape, tracing, deoptimization, or exception. Make list BIFs direct, reduction-bounded cons traversals without host `Vec` intermediates. For large messages, trial a shared immutable list slab with per-view identity; this is the highest-risk part of the recommendation.

**Runner-up:** refcounted copy-on-write HAMT nodes (Lean/Swift style), a compact COW index for small maps, ordinary ETS copy-out, and bulk list copying on send. It is easier to make alias-safe than a load-time ownership proof, but each map edit still pays uniqueness checks along a trie path; a 10–20 ns/update [P] large-map range means 40–80 ms for `map_update`, and list copying remains a risk for `bigmsg`. It is therefore a correctness fallback, not the performance plan. Do not add refcounts to every private cons/tuple just to enable map reuse.

### Conditional performance model

Same M1 Pro; kernel time and peak RSS. Go figures are the supplied gates (`docs/perf/go-analysis.md` has a separate, noisier five-run set). Arinsal figures are **predictions contingent on native/JIT integration**, proof guards, and a startup RSS below 3 MiB. The last column is the minimum acceptance gate; measure wall time as well, using `tools/bench/compare.py` on a quiet host.

| Case | Go gate: ms / MiB | Arinsal now: ms / MiB | Predicted: ms / MiB | Required mechanism |
| --- | ---: | ---: | ---: | --- |
| `map_update` 4M, 1,000 keys | 24.7 / 3.6 | 2,092 / 7.2 supplied; 2,104 / 7.2 local | **21 / 3.2** (5.25 ns/update) | guarded owned Swiss index, no per-update allocation, native loop |
| `map_update_small` 4M, 32 keys | 20.3 / 3.5 | 1,071 / 6.3 supplied; 1,765 / 6.6 local | **18 / 3.1** (4.50 ns/update) | owned compact index and inline immediate-key probe |
| `ets` 12M, 4 workers | 246 / 10 | crate-only 138–474 ms on 2026-09-25; the 12M case was not rerun after the VM lookup fix | **205 / 8.5** (68 ns/op/worker) | direct VM table handle, immediate tuple/list construction, sharded fast slots |
| `binary_parse` 128 MiB | 62.4 / 132.8 | 2,879 / 264 supplied; 2,911 / 264.2 local | **50 / 132.0** (381 ns/frame including stream build) | byte cursor, virtual list/fused fold, native loop |
| `bigmsg` 200 iterations | 15.0 / 10.0 [G] | VM unsupported here | **13 / 8.5** (65 µs/iteration) | shared immutable list spine or equivalent proof-backed copy elimination |

`bigmsg` is a **research gate**: no prototype in this review validates its shared-list identity machinery. If that machinery cannot preserve the semantics below, keep the copy path and revise the prediction rather than accepting an incompatible fast path. No case-specific code recognition is allowed. Each mechanism must apply to all programs with the same proven ownership and producer/consumer properties.

The map prediction budgets roughly 1.3 ns for the indexed integer probe [measured scratch], 0.5–1 ns for an ownership/version guard [P], 1–1.5 ns for tag checks and value store [P], and 1–1.5 ns for native loop/reduction work [P]. A 1,000-key map has about 16 KiB of key/value words plus index metadata; a 32-key map is under 1 KiB. RSS targets assume transient storage is reused and the VM base stays below 3 MiB. ETS's 205 ms target corresponds to 75% lookups at 60 ns and 25% writes at 90 ns per worker: `12M / 4 × (0.75×60 + 0.25×90) = 202.5 ms`, plus a small integration margin. Each lookup must still allocate a fresh three-word tuple and two-word cons, **40 bytes** of process-heap cells. Binary's 50 ms target assigns about 12 ms to stream construction [measured native], 5–7 ms to byte reading [measured native], and about 31–33 ms [P] to BEAM guards, checksum arithmetic, calls, and reduction polls; the 128.5 MiB stream leaves about 3.5 MiB for the rest of the process at the predicted 132.0 MiB RSS. `bigmsg` assumes one 1 MiB shared list slab and one 1 MiB refc binary, about 13.1M list elements scanned across 200 sends, and no list copy per send. These are deliberately explicit assumptions, not measurements of an implemented design.

## Measured update (2026-09-26)

Source: [data survey](../perf/data-survey.md). Quick-suite times are warm
iterations/second converted by that survey. Shared host; diagnostic, not a
five-run Go gate. The 2026-09-25 "Arinsal now" column above is that day's
full-benchmark snapshot.

**ETS lookup** (`make compare QUICK=1 SUITE=ets`, 2,000 keys). Before the flag
fix: 7.84 ips, 127.51 ms, 0.00058× erts (13.45K ips, 74.37 µs). After: 499.94
ips, 2.000 ms, **63.8×**, **0.0363×** erts (13.76K ips, 72.67 µs). A later
release rebuild measured 514.49 ips against 14.17K erts, still 0.0363×. Direct
`info()` scans of 500 / 2,000 / 8,000 row tables took 33.6–34.1, 129.3–132.0,
and 506.2–519.1 ms for 2,000 reads; direct flag reads were about 0.001 ms at
every size. Crate immediate-pair lookup is **32.0 ns**; the full VM is about
**1,000 ns** per lookup. The remaining gap is import dispatch, BEAM loop work,
result construction, and the registry mutex.

**`lists:reverse`** (`SUITE=lists`, 10,000 cells). Before block allocation:
51.25 ips, 19.51 ms, 0.00265× erts (19.32K ips, 51.75 µs). After: 2,960.42 ips,
0.338 ms, **57.8×**, **0.149×** erts (19.86K ips, 50.35 µs). A later rebuild
measured 3,055.11 ips against 20.20K erts (0.151×). A standalone prototype,
excluding later VM GC, took 1.72–2.33 ms versus 0.40–0.43 ms per ten
10,000-cell reversals.

**BIF envelope**, 100,000 iterations, interpreter (`ARINSAL_JIT=0`):

| Loop | erts ns/iteration | Arinsal interpreter ns/iteration |
| --- | ---: | ---: |
| Plain tail | ~1.7 | ~36–43 |
| Local identity call | ~3.1 | ~66–69 |
| Empty `lists:reverse/2` | ~4.7 | ~315–400 |
| Increment above the local call | ~1.6 | ~250–330 |

With JIT, the local-call loop fell to ~6.8 ns and the BIF loop stayed near
430 ns. A Rust-only direct call of the same BIF body is about 1–2 ns. The
~250–330 ns increment above a local call is an envelope: extra BEAM
instructions, frame handling, and import dispatch. Resolved pure BIFs should
run before process-aware family probing in `call_import`.

**Other per-op costs** (full scenario time divided by logical ops, rounded in
the survey): persistent `Map.get` ~20–23 ns erts versus ~1,440 ns Arinsal;
`Map.put` build ~155–181 versus ~1,550–1,670; `lists:foldl` callback ~3.5–3.9
versus ~548–571; Elixir Base64 ~3 versus ~760 ns/byte; Unicode length ~29–37
versus ~3,150 ns/byte; tagged tuple update ~5–11 versus ~1,200–1,400 ns. A
small `binary:split` driver was roughly 1× erts; the survey's larger quick-suite
`:binary.split` figure is 0.36×. Base64, the tagged tuple update, `Map.get`,
and Unicode length are the four outliers, and each scales approximately
linearly. The survey reads them as execution-tier cost, not a superlinear
representation bug.

A 10,000-key persistent HAMT get is 26.6–27.2 ns in a Rust probe (Rust
`HashMap` 7.1–7.2 ns in that loop). Saving all ~20 ns would cut the ~1,440 ns
full-VM `Map.get` by at most ~1.4% if the costs transfer. An existing-key HAMT
update probe was 68–113 ns/update and allocated 8,528,112 heap words; a mutable
`HashMap` was 8.5–8.8 ns. The editable Swiss index stays the **update** plan
under the ownership proof above, after dispatch and tier coverage. A new read
index for shared maps waits.

Work order from the survey: keep the two fixes; put resolved pure BIFs ahead of
family probing; compile bit-syntax, tuple-building, and BIF-containing loops;
then sharded ETS handles without the registry mutex across operations.

## Evidence and methods

The supplied Go gates come from the task brief; `docs/perf/go-analysis.md:3-31` records a distinct Go five-run study (for example 25.4 ms for 1,000-key maps and 21.9 ms for 32-key maps). I built the three current crate examples in release mode, ran local probes under ignored `tmp/arch_data/`, and ran one full-VM `tools/bench/compare.py` probe. The host load average was 12.49, so **one-run full-VM figures are diagnostic, not stable baselines**. `sample` could not examine the process; `xctrace` could not create its Instruments cache under this sandbox. The fractions below are therefore differential timing and allocation accounting, **not sampled CPU-stack percentages**.

| Probe (measured here) | Result | Interpretation |
| --- | --- | --- |
| `target/release/examples/map_update 32 200000`, three runs | 76.7–87.9 ns/update; 7,000,068 words | Persistent flat replacement allocates **35 words/update**: header plus 32 value slots. No GC in `VecHeap`. |
| Same, 1,000 keys | 108.1–110.0 ns/update; 8,528,112 words | Persistent HAMT replacement allocates about **42.6 words/update**, leaf plus edited ancestors. |
| `tmp/arch_data/map_breakdown`, 200k iterations | 32 keys: get 37.9, hash 2.3, same-size allocation 31.0, put 105.0 ns; 1,000 keys: get 21.7, hash 2.3, allocation 40.9, put 136.9 ns | Separately timed components are not additive. Allocation alone is roughly 30% of this particular `put` timing; search, term checks, and path copying take the rest. Different code generation explains some disagreement with the example. |
| `tmp/arch_data/map_floor.rs`, 4M owned updates | open-addressed 1.28–1.31 ns; sorted-key binary search 2.89–2.93 ns at 32 keys and 6.21–6.22 ns at 1,000; standard Rust `HashMap` 6.43–6.69 ns | **Mechanism-only lower bounds**, not BEAM operations: integer keys, no tag checks, alias guards, GC, reductions, or VM dispatch. They show why an owned index has room to beat Go, and why a sorted large-map index does not. |
| `target/release/examples/binary_parse`, 200k frames | 42.7–43.8 ns/frame | Match cursor and sub-binary extraction, plus direct slice sum; excludes stream construction, BEAM execution, and `binary:bin_to_list`. |
| `tmp/arch_data/binary_floor.rs`, 128 MiB stream | build 11.3–11.7 ms; direct scan 4.7–6.9 ms; cons-like 111–113 ms | The cons-like probe writes two `u64` words per byte into a reused 1,024-cell scratch buffer and sums it. It excludes allocator/GC and is a lower bound for materializing the intermediate Erlang list. |
| `target/release/examples/micro` | 19.9 ns single-thread immediate-pair overwrite, 31.9 ns lookup | VM-free ETS floor; lookup returns a new tuple in a one-element result vector, not a BEAM cons result. |
| `tmp/arch_data/map_breakdown/src/bin/term_floor.rs` | small exact equality and term order 2.29 ns each; exact equality of two separately copied 1,000-key maps 62.21 µs; size of a 65,536-cons list 2.026 ms; deep copy of that list 2.444 ms | The map equality path materializes and sorts pair vectors. The list copy includes its sizing pass. At current generic-copy speed, 200 big-message list copies alone would be about **489 ms**, before receiver summation or scheduling. These are isolated release probes, not full-VM timings. |
| `target/release/examples/mixed 12000000 S`, 4 workers, three runs per S | 64 stripes: 444–474 ms; 256: 402–444; 2,048: 139–198 | The current 1,000-key workload benefits strongly from many stripes. Contention and cache effects require a profiler before generalizing. A previous three-run 2,048-stripe probe was 165–371 ms under the same busy host. |
| `tools/bench/compare.py --runtimes arinsal --bench map_update,map_update_small,binary_parse,ets,bigmsg --runs 1 --warmup 0 --cooldown 0` | 2,103.7, 1,764.5, 2,910.5 ms kernel; ETS and bigmsg unsupported | The full VM map path is about 4.8–5.7 times the isolated persistent crate operation after normalizing by updates. It includes interpreter/BEAM call/GC costs, but this probe cannot assign exact percentages. |

The current **architectural floor** is already above Go for maps: even an impossible zero-cost VM around the measured 77/108 ns persistent updates would take about 307/432 ms for four million updates. Full-VM time is 1.8–2.1 s. The binary materialization floor is also above Go: 131,072 frames × 1,024 bytes create **134,217,728 cons cells, 2 GiB of 16-byte cell writes**, before the list fold. The scratch 111 ms cons-like pass already exceeds Go's entire 62.4 ms. The current `binary_to_list` additionally collects host values before building cons cells (`crates/bifs/src/pure.rs:750-768`; `crates/term/src/heap.rs:480-490`). The 2026-09-25 probe reported `unsupported: BIF ets:new/2`. The 2026-09-26 survey ran ETS lookups in the VM; see the measured update. `bigmsg` reported `unsupported: self requires the calling process` on 2026-09-25 and was not rerun in that survey. Do not extrapolate the crate example into a full-VM PASS.

General term operations amplify these costs. `size_object` walks every child and allocates temporary `Vec`s for many object kinds; `copy_term` sizes and then copies the graph (`crates/term/src/ops.rs:148-229`; `copy.rs:17-105`). `exact_eq` currently calls the full ordering comparator, which builds and sorts pair vectors for maps (`ops.rs:295-451`). Keep the 64-bit term tags and iterative deep traversal, but split equality from ordering, use direct child iterators and bounded inline traversal stacks, and add a contiguous-list bulk-copy path where its pointer fixups are proved. A shared-list view is still required for the 15 ms `bigmsg` gate unless a subsequent full-VM measurement disproves the copy floor. Hash and exact comparison must retain OTP's primitive/compound semantics; an editable map index may use a different **private** hash only if canonical iteration and persisted ETF still use the OTP hash/order.

As an **envelope, not a sampled attribution**, the isolated persistent map work at 77/108 ns would account for 17–21% of the corresponding one-run full-VM times if its cost transferred unchanged; roughly 79–83% is therefore outside that isolated crate operation or due to a more expensive VM heap/GC execution of it. Within the scratch crate run, same-size allocation cost is about 30% of `put`; the independent get/hash timings show that search and path copying are also substantial. The binary cursor/slice-sum probe is only about 0.2% of the full-VM time after per-frame normalization, but it deliberately omits the dominant list construction/fold and cannot be treated as that path's CPU fraction. Without process sampling, a finer split among dispatch, GC, host allocation and list work would be fabricated. Task 0 adds the counters needed for that split.

## Runtime survey and semantic fit

Times are **measured here** unless marked [G] (supplied Go benchmark), [S] (source mechanism with no comparable local timing), or [P] (prediction). Bytes are incremental data structure traffic where stated, not whole-process RSS. `BEAM fit` means the mechanism can be adapted without changing Erlang value semantics; the adaptation may require guards or materialization.

| Runtime / mechanism | Cost and reason it is fast | BEAM fit |
| --- | --- | --- |
| Go 1.25 ordinary map: 8-slot Swiss groups, H2 control bytes, hash/probe, overwrite existing element in place (`ref/go-1.25.7/src/internal/runtime/maps/map.go:18-69,482-529`, `table.go:266-299`) | [G] 6.18 ns/update at 1,000 keys and 5.08 ns at 32 keys using the stricter brief numbers; zero allocation on an existing-key write. `runtime.mapassign_fast64` is selected for integer keys (`runtime/map_fast64_swiss.go:40-53`). | Index/probe applies to an **owned** map. Go's unrestricted mutation does not: an Erlang alias must retain its old value. Enumeration and ETF require OTP-compatible ordering. |
| OTP 29 flatmap/HAMT: sorted keys and parallel values up to 32; bitmap HAMT above 32 (`crates/maps/README.md`; OTP `erl_map.c:2190-2250,2520-2794`) | [measured] 35 or ~43 new words per existing-key update in this implementation; structural sharing keeps old versions valid. | Exact fallback and serialization behavior. The persistent update floor misses the Go gate by over an order of magnitude. |
| Koka Perceus / Lean 4 reuse analysis: last use plus uniqueness enables constructor reuse; borrowed references reduce count churn ([Perceus paper](https://doi.org/10.1145/3453483.3454032), [Lean reference](https://lean-lang.org/doc/reference/latest/Run-Time-Code/Reference-Counting/)) | [S] O(1) overwrite and 0 allocated bytes for a unique object; no comparable map ns/op is claimed by those sources. | Best proof model, but BEAM `.beam` last-use metadata alone cannot prove absence of aliases in tuples, stack slots, closures, messages, ETS, or shared HAMT descendants. Use explicit load-time dataflow plus runtime escape barriers. |
| Clojure transients: editable nodes with an owner token, frozen via `persistent!` ([documentation](https://clojure.org/reference/transients), [source](https://github.com/clojure/clojure/blob/master/src/jvm/clojure/lang/PersistentVector.java)) | [S] O(1) owner check plus O(log n) edited path; no per-update path copy after nodes become editable. | Good token design. An Erlang API cannot expose a mutable transient; the loader/runtime must insert freeze points automatically. |
| Swift COW: uniqueness test before mutation ([Apple API](https://developer.apple.com/documentation/swift/isknownuniquelyreferenced%28_%3A%29-98zpp)) | [S] O(1) refcount test; copy only when shared. Exact ns depend on retain traffic and allocator. | Safe semantics with a handle graph, but per-node RC adds bytes and retain/release traffic to the hot path and to private heaps. Prefer static proof plus a coarse owner token. |
| Rust `hashbrown`: SwissTable with quadratic probing and SIMD lookup ([project docs](https://rust-lang.github.io/hashbrown/hashbrown/)) | [S] group probe plus in-place update; scratch open addressing is 1.3 ns/update for small integers, but is simpler than hashbrown and omits VM work. | Use a compact index in editable maps, while retaining an OTP-order adapter and a canonical freeze path. |
| Go `sync.Map`: concurrent hash trie, atomic child loads, per-node locks on writes (`ref/go-1.25.7/src/internal/sync/hashtriemap.go:64-85,200-285`) | [G] 246 ms / 12M mixed operations with four workers, about 20.5 ns/aggregate op or 82 ns/worker op. Go returns an interface; it does not build `[Tuple]`. | Hash trie is plausible for read-heavy ETS, but must pay term copy-out, table rights, `safe_fixtable`, and match/iteration semantics. It is not Go's ordinary Swiss map. |
| Java `ConcurrentHashMap`, Rust `flurry` / `papaya`, `DashMap`: mostly nonblocking reads, guard/pin lifetime or sharded locks ([Java API](https://docs.oracle.com/javase/8/docs/api/java/util/concurrent/ConcurrentHashMap.html), [flurry](https://docs.rs/flurry/latest/flurry/struct.HashMap.html), [papaya](https://docs.rs/papaya/latest/papaya/), [DashMap](https://docs.rs/dashmap/latest/dashmap/struct.DashMap.html)) | [S] one hash plus atomic traversal or shard lock; no transferable ns/op because their values are borrowed references, while ETS returns copies. | Keep the simple sharded write protocol first. Test guard-based reads on **full lookup outputs**, and never carry an epoch pin across process suspension or a dirty NIF. |
| OTP refc binaries, heap binaries, sub-binaries and match contexts (`erts/emulator/beam/erl_bits.c`, `binary.c`; [Erlang binary guide](https://erlang.org/documentation/doc-9.0/doc/efficiency_guide/binaryhandling.html)) | [S] sub-binary creation is a small descriptor and no byte copy; refc bytes live off heap. Current crate cursor is 43 ns/frame with slice sum. | Retain. A retained small slice may pin a large owner; `binary:copy/1` and `binary:referenced_byte_size/1` remain observable. Materialize list values when they escape. |
| OTP list BIFs: direct cons traversal with bounded reductions and trapping (`erts/emulator/beam/erl_bif_lists.c:1108-1246`; `binary.c:202-344`) | [S] 2 words per cons; `member` checks 16 cells/reduction and reverse uses 40–60 cells/reduction in OTP 29. | Direct implementation can preserve exceptions and preemption. `lists:sum/1` is Erlang code (`lib/stdlib/src/lists.erl:570-573`), so its optimization needs a version/tracing guard rather than replacing an arbitrary function silently. |
| Arinsal general terms: tagged immediate fast path, iterative copy and comparison, temporary vectors for traversal (`crates/term/src/ops.rs:148-229,295-451`; `copy.rs:17-105`) | [measured] 2.29 ns immediate compare, 62.21 µs for separately copied 1,000-key map equality, 2.444 ms for a 65,536-cons copy. | Retain tags and OTP ordering; specialize equality and remove host allocation from common traversals. A map-index optimization is incomplete if compound-key equality still sorts whole maps. |

The external sources describe mechanisms, not verified benchmark results for this machine. The direct local probes and supplied Go times are the only numeric comparisons. A SIMD/group index is not automatically faster for complex BEAM keys: exact equality, deep hash, collisions, and atom-table behavior need the current term routines.

## Ownership and compatibility rules

1. **Map safety.** A candidate becomes editable only when a control-flow proof says every live root is consumed at the update and no alias has escaped. The owner token names the process and edit generation; construction of a tuple/list/map holding that map, closure capture, send, ETS/persistent-term insert, NIF exposure, unknown call, tracing materialization, or an aliasing argument invalidates/freeze it. The map's key index and entry array must be exclusively owned. A persistent HAMT child is copied before mutation even if its root is recent. Epoch age alone proves neither root nor path uniqueness. GC forwards owner metadata and enforces the old-to-young rule: writing an immediate value to an old object is safe; writing a young boxed value needs a remembered-set barrier or a copy. `#{K := V}` must test key presence and raise the exact `badkey`; `#{K => V}` inserts. Hash/equality, maps-as-keys, iterator order, ETF order and `erts_debug:flat_size/1` use the OTP-canonical view, possibly by freezing. The current `maps_transient` task should pass the escape/path proof gate before any performance claim.
2. **ETS copy contract.** Reference OTP reports `erts_debug:same/2` as `false` for two `ets:lookup/2` results and for source tuple versus lookup copy (one-shot probe in this review). A raw shared graph would change that result, and separate process heaps, `process_info(memory)`, GC timing and NIF environments expose further ownership edges. Keep fresh tuple and list cells on lookup; share only off-heap binary bytes that OTP already shares. A future shared-graph view must carry *logical copy identity through every extracted child*, not just the root, and account its logical memory. Existing `StoredTerm::copy`/`copy_out` (`crates/ets/src/lib.rs:441-543`) is the correct fallback. Keep atomic multi-object insert, fixation tombstones, protection and heir semantics before changing reclamation.
3. **Binary/list fusion.** The bounded byte cursor checks segment size, endian/bit alignment and match failure before advancing, as `Cursor` does (`crates/bits/src/lib.rs:673-841`). A virtual byte list is valid only while its producer is known, no alias/escape exists, and the consumer loop's version and trace state are guarded. The optimizer fuses a *general list producer with a general read-only fold*; it does not match `parse_frames` or any benchmark text. On an exception it must materialize or reconstruct the same exception class and stack context. Poll reductions in chunks so long scans preempt; deopt before hot code replacement or tracing can observe skipped calls. If proof fails, allocate the real 1,024-cell list. The existing `binary:bin_to_list/1` and `lists:sum/1` path must still pass OTP differential tests.
4. **Shared messages.** An off-heap list slab may be promoted only after it is immutable, with a per-recipient logical view. Pointer-tag checks, `hd`/`tl`, equality, ETF, GC, NIF access, `erts_debug:same`, tracing and `process_info` must treat that view as a BEAM list. A boxed shared term from ADR 0003 does **not** pass current raw primary-tag list checks (`crates/vm/src/lists.rs:16-31`), so this needs a cross-crate contract review. A specialized, guarded list traversal can keep an unboxed slab cursor and materialize when the list tail escapes. If identity cannot be preserved, bulk-copy the list and remeasure; do not quietly change the copy contract. Refc binary sends already have the right shared-byte semantics.

These guards are also hot-code and tracing guards: optimize only a known loaded module version and deopt at a safe point if its export version or trace flags change. Keep exact NIF term shapes at the ABI boundary. Reduction polls are charged by the same logical work as the fallback path; no large fused scan may monopolize a scheduler. These requirements apply to both Erlang and Elixir `.beam` without source recompilation.

## Migration plan and parallel tasks

Tasks are independent after the named contracts. Each time/RSS gate compares five quiet runs of the same benchmark and output against Go and `erl`, including wall time; a crate microbenchmark is diagnostic only.

| Order / owner | Change; keep vs replace | Acceptance gate |
| --- | --- | --- |
| 0, integration (`arinsal-vm`, loader, ETS owner) | Wire existing map, ETS, binary, list crates into the full VM, preserve all persistent/copy fallbacks and OTP differential suites. Add per-op counters for dispatch, map search/copy/heap, ETS lock/retry/copy, binary list allocation/GC; counters are disabled in release timings. | All five cases execute and return the `erl` result; establish five-run baseline. |
| 1A, map proof (`arinsal-loader`, JIT, term) | Complete `maps_transient` SSA consumption and escape analysis; define owner token, freeze barrier, GC forwarding and HAMT child ownership. Keep OTP map construction, hash/equality and serialization. | Differential alias/escape/GC/NIF/trace/hot-code corpus; no stale alias changes. Then `map_update_small` **<20.3 ms, <3.5 MiB** and wall below Go. |
| 1B, editable index (`arinsal-maps`, JIT) | Add compact fingerprint index and 32/1,000-key owned layouts; native immediate-key probe and update. Replace copying only on proven owned paths. | `map_update` **<24.7 ms, <3.6 MiB**; random and collision-heavy maps stay OTP-equivalent. |
| 1C, ETS (`arinsal-ets`, VM) | Keep current immediate-pair slots and sharded general storage. The registry and the direct-flag access check are in; the active path is `Table` under the registry mutex. Inline small-term input/output and construct `[Tuple]` in the process heap without holding that mutex across the op; tune stripe count on full-VM data. Then compare guarded epoch/papaya-style reads under exactly the same workload before replacing locks. | `ets` faster than erts ETS in time and RSS (the gate; Go's 246 ms / 10 MiB is informational, see docs/benchmarking.md), correct 12M result, all table ownership/fixation differential cases. `ets:lookup` target **≤60 ns/read/worker** for immediate pairs including tuple and cons output; write **≤90 ns/worker**. |
| 1D, binary cursor and fusion (`arinsal-bits`, JIT, bifs) | Keep off-heap owners and sub-binary descriptors. Introduce byte-aligned native cursor and virtual-list escape analysis; retain bit-accurate general path. | `binary_parse` **<62.4 ms, <132.8 MiB**; random frame lengths, partial/truncated frames, unaligned fields, exception/trace and reduction tests against `erl`. |
| 1E, list BIFs (`arinsal-bifs`, VM) | `lists:reverse` now reserves one output block (quick suite 0.149× erts; later rebuild 0.151×). Extend that block allocation to other list producers after their improper-list and trap behavior matches; keep list cell layout and `member`/`keyfind` semantics. | Differential improper-list/error/reduction tests; no regression in `binary_parse` or `bigmsg` and both below Go after integration. |
| 1F, general terms (`arinsal-term`) | Keep tagged terms, OTP hash and ordering. Separate exact equality from full ordering, iterate children without per-node host vectors, and prototype a contiguous-list bulk copy. | OTP differential equality/hash/order and deep-copy corpus; 1,000-key map equality **<10 µs**, 65,536-cons copy **<0.1 ms** as micro gates, then no regression in `bigmsg` or map/ETS full gates. |
| 2, shared large messages (`arinsal-term`, scheduler, VM) | Prototype shared list views under `tmp/` first; review ADR 0003 and term access contract with supervisor. Keep binary refcounting and copy fallback. | `bigmsg` **<15.0 ms, <10 MiB**; `erts_debug:same`, `process_info`, NIF, GC and send-back alias tests match OTP. |

1A/1C/1D/1E/1F can run in parallel once the integration baseline and ownership API are agreed; 1B depends on 1A, and task 2 depends on the shared-term contract. The current persistent HAMT and flatmap implementation, term hash/order code, refc binary machinery, cons layout, ETS fixation logic and differential fixtures remain valuable. Persistent-only map tuning ceases to be the primary performance route. The in-flight `maps_transient` work is **retained only if** it adds the stated alias/escape/path proof; an epoch-owned root overwrite without it is obsolete. A blanket “zero-copy ETS lookup” plan in `docs/plan.md`/ADR 0003 is deferred until logical-copy identity is solved. No production edits are made here.

## Reproduction and limitations

Scratch probes: `tmp/arch_data/map_floor.rs` compares owned index layouts; `tmp/arch_data/map_breakdown/` times public map operations; `tmp/arch_data/binary_floor.rs` compares direct byte scanning with cons-like writes. The Rust binary probe is intentionally a lower bound: it reuses its cell buffer, does not allocate BEAM terms, and has no reduction checks. `target/release/examples/*` are current crate examples, not new production code. Commands used: `cargo build --release -p arinsal-maps -p arinsal-bits -p arinsal-ets --examples`, `cargo build --release -p arinsal-cli`, and the full-VM command in the evidence table. The one-shot `erl -noshell -eval '...', halt().` probe returned `map_alias={1,2}`, `ets_same=false orig_same=false`, and `binary_ref=1024` for a one-byte-trimmed 1,024-byte binary.

The sandbox prevented process sampling (`sample`: “cannot examine process”) and Instruments recording (`xctrace`: permission error creating its cache). It also blocked `pgrep` and `ps` process enumeration, so the requested `pgrep -f beam.smp | wc -l` output cannot verify the absence of leaked nodes here. Every reference Erlang invocation in this review was one-shot and terminated; the first had a parse error and wrote a crash dump, which was moved under ignored `tmp/arch_data/`. No long-running `erl` node was started. Linux behavior and full scheduler/ETS integration are unmeasured.
