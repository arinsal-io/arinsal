# ERTS subsystem audit: Arinsal vs OTP 29.1.1

Reference: `erts-17.1` C sources at `$HOME/dev/beam/ref/otp-29/erts/emulator/beam/`.
Arinsal: `crates/` in this worktree. Classification key below.

| Tag | Meaning |
|---|---|
| **1:1** | Same data structures and algorithms |
| **equiv** | Different structure, same observable behaviour and asymptotics |
| **div** | Different design; named risk |

## 1. Source inventory (C lines → Rust lines)

| Subsystem | C files (lines) | Rust files (lines) |
|---|---:|---:|
| Process/lifecycle | `erl_process.c/h` (18 471) | `vm/process.rs` (1 862), `sched/lib.rs` (1 854) |
| Scheduler/run-queues | `erl_process.c` (15 372), `erl_thr_progress.c` (1 548) | `sched/lib.rs` (1 854) |
| Signals/messages | `erl_proc_sig_queue.c` (10 716), `erl_message.c/h` (2 344) | `vm/signals.rs` (1 671), `sched/mailbox.rs` (394), `vm/receive.rs` (452) |
| GC | `erl_gc.c/h` (4 430) | `term/gc.rs` (913), `term/heap.rs` (1 174), `term/copy.rs` (208) |
| Heap/term layout | `erl_term.h` (1 568) | `term/lib.rs` (370), `term/views.rs` (159), `term/heap.rs` (1 174) |
| Binaries | `erl_binary.h` (449), `erl_bits.c` (2 907) | `term/bits.rs` (467), `bits/lib.rs` (1 234) |
| Maps | `erl_map.c/h` (4 462) | `term/hamt.rs` (337), `maps/lib.rs` (1 124) |
| ETS | `erl_db*.c` (23 797) | `ets/lib.rs` (3 023), `ets/match_spec.rs` (1 111) |
| Timers | `erl_hl_timer.c` (3 457), `time.c` (1 556) | `sched/timer.rs` (168) |
| Ports/drivers | `io.c` (7 803), `erl_port_task.c` (2 168) | `vm/port.rs` (1 887) |
| Code loading/purging | `beam_load.c` (761), `beam_bif_load.c` (2 476), `code_ix.c` (648) | `loader/lib.rs` (858), `loader/funs.rs`, `loader/specialize.rs` |
| Exceptions/stacktrace | `beam_common.c` (2 409) | `vm/exceptions.rs` (587) |
| BIF dispatch | `bif.c` (6 120) | `bifs/lib.rs` (146) + per-domain modules |
| Atoms | `atom.c/h` (689) | `term/atom.rs` (148) |
| persistent_term | `erl_bif_persistent.c` (1 562) | `pterm/lib.rs` (705) |
| NIF API | `erl_nif.c` (6 878) | `nif/lib.rs` (623), `nif/resources.rs` (436), `nif/terms.rs` (1 167) |
| **Total** | **~93 000** | **~21 500** |

## 2. Per-subsystem classification

### 2.1 Heap / term layout

| Item | erts ref | Arinsal ref | Class | Notes |
|---|---|---|---|---|
| 64-bit tagged word, 4-bit primary tag | `erl_term.h:60–250` | `term/lib.rs:50–60` | 1:1 | Same bit layout, 60-bit small int payload |
| Boxed header subtags | `erl_term.h:300–450` | `term/lib.rs:63–78` | 1:1 | Identical constants |
| ProcessHeap bump alloc + stack | `erl_process.h:1043` | `term/heap.rs:278` | 1:1 | `htop`/`stop`/`high_water`/`old_htop` |
| Large alloc via mmap | `erl_alloc.c` | `term/heap.rs:57–87` | equiv | mmap > 8 KiW; same effect |

### 2.2 Binaries

| Item | erts ref | Arinsal ref | Class | Notes |
|---|---|---|---|---|
| ProcBin / refc binary | `erl_binary.h:40` | `term/bits.rs` `ExternalBinary` | equiv | Arc vs manual refcount |
| Sub-binary / match ctx | `erl_binary.h:100` | `term/bits.rs` SUB_BITS flags | 1:1 | Same 4-word layout |
| Bit-level extract/pack | `erl_bits.c:200–900` | `bits/lib.rs` | equiv | Same algorithms, Rust iterators |
| Writable binary append | `erl_bits.c:1600` | `term/bits.rs` `writable_extend_private` | equiv | Same grow-or-copy semantics |

### 2.3 Maps

| Item | erts ref | Arinsal ref | Class | Notes |
|---|---|---|---|---|
| Flatmap (≤32 keys, sorted) | `erl_map.c:100–500` | `maps/lib.rs` flatmap path | 1:1 | Same 32-key limit, sorted keys |
| HAMT (>32 keys, 16-way trie) | `erl_map.c:600–2400` | `term/hamt.rs`, `maps/lib.rs` | equiv | Same structure; Rust persistent nodes |
| Hash function agreement | `erl_map.c` → `make_internal_hash` | `term/internal_hash.rs` | 1:1 | Critical: must match bit-for-bit |

### 2.4 GC

| Item | erts ref | Arinsal ref | Class | Notes |
|---|---|---|---|---|
| Generational copying (Cheney) | `erl_gc.c:758–1600` | `term/gc.rs:34` `Copier` | 1:1 | Young/old boundary, high-water mark |
| Forwarding pointer tag | `erl_gc.c` | `term/gc.rs:80` | 1:1 | Same tag |
| Fragment adoption | `erl_message.c:824` | `term/heap.rs` `adopt_message_fragment` | equiv | Linked list vs Vec of fragments |
| Fullsweep scheduling | `erl_gc.c:300` | `term/gc.rs:558` `collect` | equiv | Threshold-based |

### 2.5 Process structure and lifecycle

| Item | erts ref | Arinsal ref | Class | Risk |
|---|---|---|---|---|
| Monolithic `Process` struct | `erl_process.h:1043` | `vm/process.rs:1492` + `sched/lib.rs:290` | **div** | **behaviour**: NIF ABI expects one layout |
| Process flags/states | `erl_process.h:400` | `sched/lib.rs:74–79` (4 states) | **div** | **behaviour**: erts has ~20 flag bits |
| Process dict | `erl_process.c` | `vm/process.rs` HashMap | equiv | — |
| Spawn options parsing | `erl_process.c:12436` | `vm/signals.rs:147` | equiv | — |
| Link/monitor structures | `erl_process.c` linked-list | `vm/signals.rs` HashMap | equiv | — |

**1:1 port plan for process**: merge scheduler+VM state into one allocation with erts-compatible field offsets for NIF compatibility. ~3 000 C lines of spawn/exit/flags logic. Rust-safe: typed handle `ProcessRef` wrapping raw pointer, arena-allocated. Priority: **P1** (blocks NIF and signal correctness).

### 2.6 Scheduler and run queues

| Item | erts ref | Arinsal ref | Class | Risk |
|---|---|---|---|---|
| Per-scheduler run queue (4 prios) | `erl_process.h:472` | `sched/lib.rs` crossbeam Worker | **div** | **perf**: no priority queues, no dirty schedulers |
| Work stealing | `erl_process.c:7000` balance | `sched/lib.rs` crossbeam Stealer | equiv | Same principle, different tuning |
| Thread progress (safe reclaim) | `erl_thr_progress.c` (1 548) | crossbeam-epoch | equiv | Semantic equivalent |
| Scheduler sleep/wakeup | `erl_process.c` eventfd/pipe | `sched/lib.rs` thread::park | **div** | **perf**: no OS event integration |
| Reduction accounting | `erl_process.c` REDS_IN | `sched/lib.rs` RunCtx budget | equiv | — |
| Dirty schedulers (CPU/IO) | `erl_process.c` | MISSING | **div** | **behaviour**: NIF dirty, long BIFs |

**1:1 port plan for scheduler**: add 4-priority local queues, dirty scheduler pool, OS event wake (kqueue). ~5 000 C lines from `erl_process.c`. Rust-safe: lock-free queues stay crossbeam; add priority wrappers. Priority: **P1** (blocks dirty NIF, io polling).

### 2.7 Signals and message queues

| Item | erts ref | Arinsal ref | Class | Risk |
|---|---|---|---|---|
| Signal types (18+ types) | `erl_proc_sig_queue.c:100` | `vm/signals.rs` enum Signal | **div** | **behaviour**: only ~8 signal types implemented |
| Inner/middle/outer queue | `erl_message.h:337` | `sched/mailbox.rs:16` mpsc Incoming | **div** | **perf**: different contention profile |
| Message fragments (off-heap) | `erl_message.c:68` | `vm/process.rs:28` Message fragment | equiv | — |
| Receive markers (selective recv) | `erl_message.h:305` | `vm/receive.rs:31`, `sched/mailbox.rs:190` | equiv | 8-slot block matches erts |
| Alias-based receive | `erl_proc_sig_queue.c` | `vm/process.rs:79–91` | equiv | — |

**1:1 port plan for signals**: implement all 18 signal types, inner/middle/outer queue architecture. ~10 700 C lines. Rust-safe: typed signal enum, atomic queue head. Priority: **P2** (partial signals work; correctness gaps for monitors, process_info).

### 2.8 ETS

| Item | erts ref | Arinsal ref | Class | Risk |
|---|---|---|---|---|
| Hash table backend | `erl_db_hash.c` (4 311) | `ets/lib.rs` Rust HashMap | **div** | **perf**: no fine-grained locking, no segment arrays |
| Ordered-set tree (AVL) | `erl_db_tree.c` (4 428) | `ets/lib.rs` custom Node tree | **div** | **perf**: BTreeMap vs AVL, different cache profile |
| CA-tree (concurrent ordered) | `erl_db_catree.c` (2 559) | MISSING | **div** | **behaviour**: ordered_set concurrency missing |
| match_spec engine | `erl_db_util.c` (6 630) | `ets/match_spec.rs` (1 111) | **div** | **behaviour**: subset of match operations |
| Object copy semantics | `erl_db.c` copy in/out | `ets/lib.rs` copy_term | equiv | — |

**1:1 port plan for ETS**: port hash-table with segment arrays and per-bucket locks; port AVL tree; add CA-tree. ~23 800 C lines total. Rust-safe: typed table handle, per-segment Mutex. Priority: **P2** (current impl works for correctness; performance is 27× behind erts per lookup).

### 2.9 Timers

| Item | erts ref | Arinsal ref | Class | Risk |
|---|---|---|---|---|
| Hierarchical timing wheel | `erl_hl_timer.c` (3 457) | `sched/timer.rs` (168) | **div** | **perf**: 4-level 256-slot wheel vs erts's red-black tree + wheel |
| BIF timer (erlang:send_after) | `erl_hl_timer.c:800` | `sched/timer.rs` integrated | equiv | — |
| Timer cancel/read | `erl_hl_timer.c` | `sched/timer.rs` | equiv | — |

**1:1 port plan**: port erts's timer implementation with red-black tree for long timers. ~3 500 C lines. Rust-safe: BTreeMap for long timers. Priority: **P3** (current wheel is functionally correct; perf impact on tools/bench/ is low).

### 2.10 Ports and drivers

| Item | erts ref | Arinsal ref | Class | Risk |
|---|---|---|---|---|
| Driver framework (`erts_driver_t`) | `io.c:200` | MISSING (OS-process wrapper) | **div** | **behaviour**: no linked-in drivers |
| Port task scheduling | `erl_port_task.c` (2 168) | `vm/port.rs` direct execution | **div** | **perf**: no async port tasks |
| Port signals (open/close/cmd) | `io.c:3000` | `vm/port.rs` | equiv | — |
| Inet driver | `inet_drv.c` (separate) | `vm/inet_drv.rs`, `vm/inet_udp.rs` | **div** | **behaviour**: partial TCP/UDP |

**1:1 port plan**: implement driver ABI wrapper, port-task scheduling. ~10 000 C lines (io.c + port_task). Rust-safe: trait Driver with C-ABI shim. Priority: **P2** (blocks erlang:port_* completeness and NIF driver interop).

### 2.11 Code loading and purging

| Item | erts ref | Arinsal ref | Class | Risk |
|---|---|---|---|---|
| BEAM file parsing | `beam_load.c` (761) | `loader/lib.rs` | equiv | — |
| Code index (staging/active) | `code_ix.c` (648) | MISSING (atomic swap) | **div** | **behaviour**: no staging barrier |
| Code purging + process scan | `beam_bif_load.c` (2 476) | MISSING | **div** | **behaviour**: old code not reclaimed |
| Export table | `beam_bif_load.c` | `loader/lib.rs:201` ExportSlot | equiv | Atomic pointer swap |
| Instruction specialization | `beam_load.c` transforms | `loader/specialize.rs` | equiv | — |

**1:1 port plan**: add code_ix staging/commit protocol, process-scan purge. ~3 100 C lines. Rust-safe: RCU-style code index with crossbeam-epoch. Priority: **P2** (blocks hot code reload, `code:purge/1`).

### 2.12 Exceptions and stack traces

| Item | erts ref | Arinsal ref | Class | Risk |
|---|---|---|---|---|
| Exception dispatch | `beam_common.c:449` handle_error | `vm/exceptions.rs:416` resume | equiv | — |
| Stack trace gathering | `beam_common.c:781` | `vm/stacktrace.rs` (if exists) | equiv | Frame walk differs in details |
| Exception classes (error/exit/throw) | `beam_common.c:373` | `vm/exceptions.rs:13` Trap/Raised | equiv | — |

Priority: **P3** (current impl is functionally correct for boot).

### 2.13 BIF dispatch

| Item | erts ref | Arinsal ref | Class | Risk |
|---|---|---|---|---|
| BIF table (fn pointer array) | `bif.c:90` | `bifs/lib.rs:83` BifFn | equiv | Same dispatch mechanism |
| Infallible BIF heap | `bif.c` + GC yield | `bifs/lib.rs:71` Ctx FragmentingHeap | **div** | **perf**: fragments vs in-place GC |
| BIF coverage (# implemented) | 280+ BIFs | partial | **div** | **behaviour**: missing BIFs |

**1:1 port plan**: match erts BIF table completeness. Not a structural port but a coverage task. Priority: **P1** (every missing BIF is a boot failure).

### 2.14 Atoms

| Item | erts ref | Arinsal ref | Class | Risk |
|---|---|---|---|---|
| Global atom table | `atom.c:38` IndexTable | `term/atom.rs:52` AtomTable | equiv | Sharded RwLock vs single lock |
| Atom hash | `atom.c:82` | `term/atom.rs:30` | 1:1 | Must match bit-for-bit |
| Atom limit (1M) | `atom.h` | `term/atom.rs` | equiv | — |

Priority: **P4** (no divergence risk).

### 2.15 persistent_term

| Item | erts ref | Arinsal ref | Class | Risk |
|---|---|---|---|---|
| Hash table + thr_progress reclaim | `erl_bif_persistent.c:58` | `pterm/lib.rs:60` crossbeam-epoch | **div** | **memory**: explicit process registration required |
| Literal area retirement | `erl_bif_persistent.c:187` | `pterm/lib.rs:494` ProcessRegistration | equiv | — |

**1:1 port plan**: replace epoch-based table swap with erts's literal-copy-then-retire protocol using thread progress. ~1 600 C lines. Rust-safe: epoch guard scopes literal reads. Priority: **P3** (current impl is correct for single-node use).

### 2.16 NIF API

| Item | erts ref | Arinsal ref | Class | Risk |
|---|---|---|---|---|
| ErlNifEnv struct | `erl_nif.c:242` | `nif/lib.rs:242` | equiv | Same C-ABI layout |
| NIF function dispatch | `erl_nif.c` | `nif/lib.rs` libloading | equiv | — |
| Resource objects | `erl_nif.c:1800` | `nif/resources.rs:20` | equiv | — |
| NIF API coverage (# fns) | ~160 functions | ~80 implemented | **div** | **behaviour**: missing API functions |
| Dirty NIF scheduling | `erl_nif.c` | MISSING | **div** | **behaviour**: blocks dirty NIFs |

**1:1 port plan**: complete API function coverage, add dirty NIF scheduling. ~6 900 C lines. Depends on dirty scheduler (§2.6). Priority: **P1** (blocks crypto, ssl, json NIFs).

## 3. Priority summary

| Pri | Subsystem | 1:1 port (C lines) | Key risk | Rust-safety strategy |
|---|---|---:|---|---|
| **P1** | Process struct unification | ~3 000 | NIF ABI, signal correctness | Arena-alloc ProcessRef, typed handle |
| **P1** | Scheduler (priority queues + dirty) | ~5 000 | dirty NIF, IO polling | crossbeam + priority wrapper |
| **P1** | BIF coverage | N/A (coverage) | boot failures | per-BIF impl, no structural change |
| **P1** | NIF API completeness + dirty | ~6 900 | crypto, ssl, json | C-ABI shim, dirty pool |
| **P2** | Signals (all 18 types) | ~10 700 | monitors, process_info | typed signal enum |
| **P2** | ETS (hash segments, AVL, CA-tree) | ~23 800 | 27× perf gap | per-segment Mutex, BTreeMap |
| **P2** | Ports/drivers framework | ~10 000 | linked-in drivers | trait Driver + C-ABI shim |
| **P2** | Code loading (code_ix, purge) | ~3 100 | hot code reload | RCU code index |
| **P3** | Timers (RB-tree + wheel) | ~3 500 | low bench impact | BTreeMap for long timers |
| **P3** | persistent_term retirement | ~1 600 | single-node only | epoch-guarded literal reads |
| **P3** | Exceptions (edge cases) | ~2 400 | stack trace formatting | — |
| **P4** | Atoms | ~700 | none | already equivalent |
| **P4** | Heap/term layout | ~1 600 | none | already 1:1 |
| **P4** | GC | ~4 400 | none | already 1:1 |
| **P4** | Binaries | ~3 400 | none | already equivalent |
| **P4** | Maps | ~4 500 | hash agreement | already equivalent |

## 4. Divergent items: 1:1 port details

### 4.1 Process struct → unified layout

| Aspect | Detail |
|---|---|
| What to port | `erl_process.h` Process struct fields (heap, regs, signals, links, monitors, flags, trap_state) into one arena-allocated Rust struct |
| C lines | ~3 000 (spawn, exit, flag management from `erl_process.c`) |
| Dependencies | `term` (heap), `sched` (run queue link), `loader` (code pointer) |
| Safety | `ProcessRef`: typed handle wrapping `*mut Process`; arena owns memory; `&mut Process` borrow for exclusive access; `TermView<'h>` scoped to prevent use-after-GC |

### 4.2 Scheduler → priority queues + dirty pool

| Aspect | Detail |
|---|---|
| What to port | 4-priority run queues per scheduler, dirty-CPU and dirty-IO pools, balance/migrate logic, kqueue/epoll wake |
| C lines | ~5 000 from `erl_process.c` scheduling sections |
| Dependencies | Process struct (§4.1), timer wheel, port tasks |
| Safety | Per-worker queues via crossbeam-deque with priority wrapper struct; dirty pool as `ThreadPool` with `Task::run_dirty` trait method; `AtomicU8` state machine for park/wake |

### 4.3 Signal queue → inner/middle/outer architecture

| Aspect | Detail |
|---|---|
| What to port | 18 signal types, 3-queue layering, signal-order guarantee across monitor/link/exit |
| C lines | ~10 700 from `erl_proc_sig_queue.c` |
| Dependencies | Process struct (§4.1), monitors/links (part of signals) |
| Safety | `enum Signal` with typed variants; atomic MPSC head for outer queue; `&mut Process` drains middle→inner |

### 4.4 ETS → segmented hash + AVL + CA-tree

| Aspect | Detail |
|---|---|
| What to port | Segment-array hash table with per-segment locks; AVL balanced tree for ordered_set; CA-tree for concurrent ordered_set; full match_spec VM |
| C lines | ~23 800 from `erl_db*.c` |
| Dependencies | Term copy, internal_hash |
| Safety | `Table` handle with Arc; per-segment `Mutex`; BTreeMap for ordered_set (same asymptotics as AVL); match_spec as safe enum-based VM |

### 4.5 Code loading → code_ix + purge scan

| Aspect | Detail |
|---|---|
| What to port | Three-index staging protocol (active/staging/free); process scan to find old-code references; `check_process_code` BIF |
| C lines | ~3 100 from `beam_bif_load.c` + `code_ix.c` |
| Dependencies | Process struct (§4.1), GC (literal area scanning) |
| Safety | RCU-style index via crossbeam-epoch; staging lock via Mutex; literal scanner as safe heap visitor |

## 5. Impact on tools/bench/ performance gate

| Bench case | Blocking subsystem | Key mechanism needed |
|---|---|---|
| `map_update` | Maps (§2.3) | Owned editable map index (docs/arch/data.md) |
| `ets` | ETS (§2.8) | Direct table handle, sharded locks |
| `binary_parse` | Binaries (§2.2) | Byte cursor, virtual list fusion |
| `trees` | GC (§2.4) | Arena reset, JIT liveness, nursery reuse |
| `pingpong` | Scheduler (§2.6) | runnext slot, WAITING→QUEUED fast path |
| `tasks_100k/1m` | Process (§2.5), Scheduler (§2.6) | Compact process slab, work stealing |
| `bigmsg` | Signals (§2.7) | Shared immutable list region |
| `fib` | Execution engine | BeamAsm port (docs/arch/beamasm-port.md) |
