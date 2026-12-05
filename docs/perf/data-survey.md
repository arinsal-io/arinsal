# Data paths and BIF calls: OTP 29.1.1 comparison

Measured 2026-09-26 on the shared M1 Pro. The reference is Erlang/OTP
29.1.1 and Elixir 1.20.4-otp-29. All full-VM Arinsal commands used
`timeout 300`; `make compare QUICK=1 SUITE=ets` and `SUITE=lists` checked every
scenario result against erts before timing. Times below are diagnostic on a
shared host, especially submicrosecond one-shot timings. Ratios from paired
quick suites and operation counts are more stable than absolute time.

## Question: why is the ETS lookup scenario about 1,700 times slower?

The VM's access check called `Table::info()` on **every** operation
([natives/ets.rs](../../crates/vm/src/natives/ets.rs),
[Table::info](../../crates/ets/src/lib.rs)). `info()` counts distinct keys by
scanning every hash bucket. The scenario makes 2,000 lookups against 2,000
rows, so an access check performs roughly four million row visits per
scenario. OTP checks stored table status/owner flags before a keyed hash
lookup ([erl_db.c:800](../../ref/otp-29/erts/emulator/beam/erl_db.c),
[erl_db_hash.c:1492](../../ref/otp-29/erts/emulator/beam/erl_db_hash.c)).
The fix reads `table.options` directly for access and other metadata-only
decisions. It does not change `ets:info/1` or the table's storage layout.

| `make compare QUICK=1 SUITE=ets` | Before | After | erts |
| --- | ---: | ---: | ---: |
| `ETS lookup`, warm ips | 7.84 | 499.94 | 13.45K before; 13.76K after |
| Scenario time from ips | 127.51 ms | 2.000 ms | 74.37 µs before; 72.67 µs after |
| Arinsal improvement | — | **63.8×** | — |
| Arinsal / erts | 0.00058× | **0.0363×** | — |

A final release rebuild after the last source edit measured 514.49 warm ips
against 14.17K on erts (`0.0363×`); all four ETS results matched.

The standalone 2,000-row [ETS probe](../../experiments/perf/pf_data/src/main.rs)
measured 33.6–34.1, 129.3–132.0, and 506.2–519.1 ms for 2,000 `info()` reads
on tables with 500, 2,000, and 8,000 rows. Direct flag reads took about
0.001 ms at every size. Quadrupling rows roughly quadrupled the scan cost;
the 2,000-row old-path time closely matches the full scenario. The compiler
may hoist the immutable direct flag load, so the direct number is not a
per-access latency estimate. After the fix, the crate's
immediate-pair lookup costs **32.0 ns** (`cargo run --release -p arinsal-ets
--example micro`), while the full VM costs about **1,000 ns** per lookup. The
remaining gap is outside the table lookup itself; import dispatch, BEAM loop
work, result construction, and the VM's global registry mutex still need
separate measurement. The VM currently stores a `Mutex<Registry>` and uses
`Table`, despite the crate also offering `ConcurrentTable`; the sharded
structure is not yet the active VM path.

## Question: why is `Enum.reverse` near zero relative speed?

`lists:reverse/2` collected the source into one host `Vec`, reversed it into
another, then requested one process heap allocation **per cons cell**. Once
the process heap filled, `FragmentingHeap::alloc` created one heap fragment per
cell ([pure.rs](../../crates/bifs/src/pure.rs),
[FragmentingHeap](../../crates/bifs/src/lib.rs)). The 10,000-element scenario
could create thousands of fragments on one call, leaving the VM to merge them
at a later GC. OTP walks cons cells and reserves a block of output cells,
with a bounded trap path ([erl_bif_lists.c:1144](../../ref/otp-29/erts/emulator/beam/erl_bif_lists.c)).
The fix validates the list, reserves `2 * length` words once, and constructs
the reversed list directly. The shared `make_list` helper also reserves one
block for its output. The [standalone old/new prototype](../../experiments/perf/pf_data/src/bin/list_reverse.rs)
measured 1.72–2.33 ms versus 0.40–0.43 ms per ten 10,000-cell reversals.
That probe excludes later VM GC and dispatch; it cannot assign their precise
shares.

| `make compare QUICK=1 SUITE=lists` | Before | After | erts |
| --- | ---: | ---: | ---: |
| `Enum.reverse`, warm ips | 51.25 | 2,960.42 | 19.32K before; 19.86K after |
| Scenario time from ips | 19.51 ms | 0.338 ms | 51.75 µs before; 50.35 µs after |
| Arinsal improvement | — | **57.8×** | — |
| Arinsal / erts | 0.00265× | **0.149×** | — |

A final release rebuild measured 3,055.11 warm ips against 20.20K on erts
(`0.151×`); all eleven list results matched.

The new `reverse_bulk_cons_matches_otp_29` differential test covers empty,
single, 1,024, and 10,000-element lists, improper tails, and the badarg case.
The whole lists suite also returned the same values as erts (11 jobs).

## Question: do the other four outliers have a broken complexity class?

The [small `mix run -e` driver](../../experiments/perf/pf_data/outliers.exs)
reproduced all six kernels with erts and Arinsal under timeouts. The
[size variants](../../experiments/perf/pf_data/scaling.exs) separate fixed
setup from per-element work. Medians below use the repeated warm one-shot
measurements, rounded to avoid false precision; the same driver obtained
equal return values on both runtimes.

| Operation | Input / inner count | erts | Arinsal | Relative | Evidence and diagnosis |
| --- | ---: | ---: | ---: | ---: | --- |
| `Base.encode64` | 560 input bytes | ~2 µs | ~0.43 ms | ~0.005× | Elixir's `Base.encode64/2` is BEAM code using bit matching, tuple alphabet lookup, and binary construction. The 128→8,192-byte variants took 0.11→6.8 ms on Arinsal and ~0.3→14 µs on erts: approximately linear, with a very high per-byte interpreter cost. No missing native C BIF was found. |
| Tagged record tuple update | 1,000 updates | ~11 µs initial probe; ~5–6 µs scaling probe | ~1.2–1.4 ms | ~0.005–0.01× | 100→10,000 updates took 0.14→13 ms on Arinsal: linear. The Elixir source rebuilds a four-element tuple in an `Enum.reduce` callback. There is no table scan or fallback BIF to fix in this data task. |
| `Map.get` 10k | 10,000 lookups | ~0.20–0.23 ms | ~14.4–15.5 ms | ~0.014× | The map is built once outside the timer. The VM cost is ~1,440 ns/lookup, but the same 10,000-key persistent HAMT costs 26.6–27.2 ns/lookup in a Rust-only probe; most elapsed time surrounds the map search. 100→10,000 lookups grew approximately linearly. |
| `String.length` Unicode | 2,080 UTF-8 bytes, 1,600 graphemes | ~57–77 µs | ~6.6–7.3 ms | ~0.009× | Elixir's `String.length/1` skips ASCII runs and calls `unicode_util:gc/1` for graphemes. Twenty→320 repeated phrases took ~1.5→25 ms on Arinsal, approximately linear. A 2,080-byte ASCII-only variant took ~0.32 ms on Arinsal and ~1–2 µs on erts. This is costly Unicode BEAM execution, not a superlinear string representation bug. |

The exact Elixir paths are the installed 1.20.4 sources
`lib/elixir/lib/base.ex:710-790` and `lib/elixir/lib/string.ex:2311-2344`.
The `unicode_util` implementation loaded by erts is an ordinary `stdlib`
`.beam` module (`code:which(unicode_util)`), so Arinsal runs the same Erlang
code as the reference, with a much slower execution tier. The four cases
remain unfixed. In particular, replacing `Base.encode64` or `String.length`
with a benchmark-shaped native shortcut would violate the unmodified `.beam`
contract and mask the general bit-syntax and call costs.

### Per-operation survey

These are complete scenario times divided by logical operations, **not**
isolated primitive latencies. They include the Elixir/Erlang loop and result
work. The [driver](../../experiments/perf/pf_data/outliers.exs) supplies the
same inputs on both runtimes. Warm repeated values are rounded because the
machine is shared.

| Data path | Count / denominator | erts ns/op | Arinsal ns/op | Arinsal / erts |
| --- | ---: | ---: | ---: | ---: |
| ETS lookup after fix | 2,000 keys read | ~36 | ~1,000 | ~0.036× |
| Persistent `Map.get` | 10,000 keys read | ~20–23 | ~1,440 | ~0.014× |
| `Map.put` build | 1,000 inserted keys | ~155–181 | ~1,550–1,670 | ~0.10× |
| `lists:reverse` after fix | 10,000 cons cells | ~5 | ~34 | ~0.15× |
| `lists:foldl` callback | 10,000 cells | ~3.5–3.9 | ~548–571 | ~0.007× |
| `binary:split` in a 200-field CSV | 199 delimiters | ~60–76 | ~56–86 | roughly 1× in this small driver |
| Elixir Base64 encoding | 560 input bytes | ~3 | ~760 | ~0.004× |
| Elixir Unicode length | 2,080 UTF-8 bytes | ~29–37 | ~3,150 | ~0.01× |
| Tagged tuple update | 1,000 updates | ~5–11 | ~1,200–1,400 | ~0.005–0.01× |

The near-parity small `binary:split` probe is useful context: an operation
that does enough work inside a native BIF can amortize the VM call envelope.
It is not a general claim about binary throughput; the larger quick-suite
`:binary.split` benchmark from the baseline wave measured 0.36×.

## Question: how much does a BIF call cost?

The [call fixture](../../experiments/perf/pf_data/pf_call.erl) runs the same
integer-sum tail loop with no extra call, a local identity call, or an empty
`lists:reverse/2` call. `beam_disasm:file/1` confirms `call_ext,2` in the BIF
variant. An empty reverse returns its tail and allocates no cons cells, so
this estimates the import/call envelope. Runs used 100,000 iterations; the
Arinsal interpreter-only row sets `ARINSAL_JIT=0` to remove unequal JIT
coverage.

| Loop | erts, ns/iteration | Arinsal interpreter, ns/iteration |
| --- | ---: | ---: |
| Plain tail loop | ~1.7 | ~36–43 |
| Local identity call | ~3.1 | ~66–69 |
| Empty `lists:reverse/2` import | ~4.7 | ~315–400 |
| Increment above local call | **~1.6** | **~250–330** |

A Rust-only [direct BIF probe](../../experiments/perf/pf_data/src/bin/bif_call.rs)
called the same BIF function pointer one million times in 1.93–2.33 ms,
against 0.33–0.72 ms for a value-only loop. Thus the BIF body itself is only
about 1–2 ns in that probe. The full-VM increment includes different BEAM
instructions and frame handling as well as import dispatch, so it is an
**envelope**, not an isolated instruction-level attribution. With JIT enabled,
the local-call loop fell to ~6.8 ns while the BIF-containing loop stayed near
430 ns, showing that this call shape also blocks the current JIT tier.

The source explains a likely large component: scheduled `call_import` copies
module/function strings and arguments into a `Vec`, tries signal and every
process-aware native family, and only then takes the already resolved pure BIF
pointer ([VM call_import](../../crates/vm/src/lib.rs)). OTP's AArch64 BeamAsm
resolves the BIF pointer when emitting `call_bif_mfa` and branches into a
shared native call fragment ([instr_bif.cpp:819](../../ref/otp-29/erts/emulator/beam/jit/arm/instr_bif.cpp)).
The VM's static NIF `NativeBody` path likewise collects `p.x[..arity]` into a
fresh `Vec` before calling its function pointer
([VM NativeBody](../../crates/vm/src/lib.rs)); it was inspected but not timed
independently in this task.
Moving the pure BIF path ahead of dynamic name and family dispatch is a
general fix, but `call_import` is outside this task's owned files. A sampled
profile was attempted with `xctrace record --template 'Time Profiler'`; macOS
denied creation of Instruments' cache directory. `sample` identified a live
Arinsal PID through `lsof` but reported that it could not examine that
process; `pgrep`/`ps` are also blocked. These timings
and source paths do not support a CPU percentage for any call substep.

## How other runtimes handle the same structures

These are design comparisons, not cross-language performance claims. The only
comparable local operation times are the Arinsal/Rust probes above and the
full-VM versus erts kernels. The mechanisms must preserve Erlang map
persistence, ETS copy-out, tracing, hot code, and reduction behavior.

| Runtime and cited implementation | Mechanism | Fit here |
| --- | --- | --- |
| [Go 1.25.7 ordinary maps](../../ref/go-1.25.7/src/internal/runtime/maps/map.go), [Rust hashbrown](https://github.com/rust-lang/hashbrown/blob/master/src/raw/mod.rs) | Swiss-style control bytes and grouped probes permit in-place value overwrite. | Useful for a **proved exclusively owned** editable map. A plain mutable table would break Erlang aliases and OTP map order. |
| [Go `sync.Map` hash trie](../../ref/go-1.25.7/src/internal/sync/hashtriemap.go), [Java `ConcurrentHashMap`](https://github.com/openjdk/jdk/blob/master/src/java.base/share/classes/java/util/concurrent/ConcurrentHashMap.java) | Atomic or fine-grained read paths avoid a table-wide lookup mutex; Java's structure uses bins and tree bins. | Relevant to multi-process ETS after table handles leave the VM's registry mutex. Their borrowed values cannot replace fresh ETS term copy-out. |
| [Java `HashMap`](https://github.com/openjdk/jdk/blob/master/src/java.base/share/classes/java/util/HashMap.java) | Mutable bucket array with linked/tree collision bins, not a persistent map. | Good lookup-cost reference, not an alias-safe BEAM representation. |
| [Clojure transients](https://clojure.org/reference/transients), [Scala 2.13 immutable `HashMap`](https://github.com/scala/scala/blob/2.13.x/src/library/scala/collection/immutable/HashMap.scala), [CHAMP paper](https://michael.steindorfer.name/publications/oopsla15.pdf) | Clojure uses an isolated editing phase before freezing; Scala's bitmap-indexed CHAMP shares persistent paths. | Confirms the existing persistent HAMT plus carefully guarded editable-map direction in `docs/arch/data.md`. Arinsal must prove no escaped alias before an edit. |
| [V8 hidden classes](https://v8.dev/blog/fast-properties), [V8 cons/sliced strings](https://github.com/v8/v8/blob/main/src/objects/string.h) | Shape guards speed fixed-property access; ropes/slices defer string copies. | Tagged Erlang tuples already provide positional fields. Adopt a rope-like binary only if measured append variants show avoidable copying while preserving sub-binary owner and `binary:referenced_byte_size/1` behavior. Current Base64 size variants were linear. |
| [OTP ETS](../../ref/otp-29/erts/emulator/beam/erl_db.c), [hash lookup](../../ref/otp-29/erts/emulator/beam/erl_db_hash.c) | Stored access flags, keyed bucket lookup, hashed read locks, `read_concurrency` tuning and decentralized counter option. | Direct flags are now fixed. Compare `ConcurrentTable` and registry-handle changes under multi-worker workloads before revising lock/counter policy. |

An [update prototype](../../experiments/perf/pf_data/src/bin/map_update.rs)
ran 200,000 existing-key updates over 1,000 integer keys. The persistent
Arinsal HAMT took 68–113 ns/update and allocated 8,528,112 heap words; a
mutable Rust `HashMap` took 8.5–8.8 ns/update. This supports exploring the
editable-map design, but the mutable control omits BEAM alias proofs, term
tags, GC and observable map behavior. It is a lower bound on the mechanism,
not a forecast for the full VM.

## Ranked recommendations and architecture decision

1. **Keep the two delivered fixes** (low cost, verified). Direct ETS flags and
   block cons allocation removed accidental whole-table work and fragment
   explosions. Extend block allocation to other list producers only after
   matching their improper-list and trap behavior; expected gains are large
   only where fragment creation dominates.
2. **Put resolved pure BIFs before process-aware family probing in
   `call_import`** (medium cost; execution owner). The interpreter-only
   empty-BIF fixture leaves roughly 250–330 ns per call above a local call.
   The source suggests string/argument cloning and family probing are
   removable for already resolved pure BIFs. Validate trace, exception,
   process-aware override, and NIF precedence against erts.
3. **Compile bit-syntax, tuple-building and BIF-containing loops in the
   general hot tier** (high cost; execution/JIT owners). Base64, record,
   `Map.get`, and Unicode length all scale linearly, but each pays tens to
   hundreds of times the erts per-element cost. The call fixture demonstrates
   that a loop with a BIF call remains outside the current useful JIT region.
   A 10× reduction in execution overhead would be material; it is a target,
   not an observed gain.
4. **Integrate sharded ETS table handles without holding the registry mutex
   across operations** (medium-high cost; ETS and scheduler owners). The crate
   already measures 32 ns for immediate-pair lookup, but the full VM still
   takes ~1 µs per lookup after the scan fix. Start with a generic table-handle
   path and differential table deletion/rights tests, then assess
   `read_concurrency`, fine locks and decentralized counters under workers.
5. **Retain the persistent HAMT for shared maps; defer a new read index**
   (medium cost, low current payoff). The 10,000-key HAMT gets in 26.6–27.2 ns
   versus Rust `HashMap` 7.1–7.2 ns in the same standalone loop. Saving all
   ~20 ns would reduce the current ~1,440 ns full-VM `Map.get` by at most ~1.4%
   if costs transfer unchanged. The editable Swiss index remains justified for
   **updates** under the ownership proof described in
   [data.md](../arch/data.md), once VM dispatch and tier coverage improve.

This **confirms** `docs/arch/data.md` on persistent map semantics, editable
maps for proven ownership, direct cons traversal, and ETS sharding as a
longer-term target. It **refines the work order**: eliminate accidental
metadata scans and fragmentation first, then improve common import execution
before tuning map probes. The architecture document describes ETS as not yet
wired in its older snapshot; the current VM has a wired `Registry`, but it
does not use the crate's `ConcurrentTable` for these BIFs. No changes to
`docs/arch/data.md` were made because it is outside this task's owned files.

## Validation and limits

- The two changed scenarios passed their complete quick suite equality
  checks against erts. `crates/bifs/tests/differential.rs` includes a new
  erts differential test for the long reversal; existing ETS VM differential
  tests cover lookup and access rights.
- `xctrace` could not create its cache and `ps`/`pgrep` are denied, so there
  are no sampled stack percentages. The standalone probes and linear size
  sweeps support the stated complexity conclusions; they do not apportion
  every remaining VM nanosecond.
- `tools/check.sh` passed formatting, workspace Clippy, and all test groups
  up to `arinsal-vm --test inet_full`; `scheduler_exits_after_tcp_port` then
  failed because this sandbox denies its `ps -M` subprocess. The corresponding
  focused differential tests passed. A serial workspace run that excluded
  only that test passed. This is an environmental gate failure, not a reported
  full-suite pass.
- Results are from this shared macOS host. There is no Linux validation and no
  measured four-worker ETS after the registry-handle change proposed above.
- `pgrep -f beam.smp | wc -l` printed `0` only after `pgrep` reported that
  macOS denied its process-list request. A separate `lsof` check found no
  `beam.smp` whose working directory was this worktree; two nodes belonged to
  the shared `$HOME/dev/beam` checkout and were left untouched.
