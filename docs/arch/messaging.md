# Processes, messaging, and scheduling

Status: architecture recommendation, 2026-09-25; measurements revised 2026-09-26.
Scope: `pingpong`, `ring`,
`fanin`, `fanout`, `forward`, `broadcast`, `bigmsg`, `tasks_*`, and scaling with
the scheduler count. OTP 29.1.1 defines behavior; Go 1.25.7 defines the time
and RSS gates. No production implementation is claimed here.

## Decision

Use **private moving nurseries plus immutable shared regions**, with one
reference count per region, not per cons cell. A large list built in a
shareable allocation region can be sealed and sent as an area/root pair with
one ownership increment and one mailbox publication. Subsequent sends,
forwarding, and broadcasting are independent of list length. Small terms stay
in private heaps and go through inline or receiver-owned message fragments.
Keep per-process GC; each process traces its own local roots and its small set
of area handles. Reclaim zero-owner regions outside the send fast path. A
shared graph may reference only already sealed regions, so region dependencies
form a DAG. Mutable binary builders, NIF environments, and process-local
runtime objects cannot be sealed until finalized or copied.

This is a memory architecture change. A first send from an **arbitrary**
private, moving graph cannot be guaranteed O(1) without either retaining its
entire allocation region and all dependencies or having allocated it in
shareable storage already. The recommended allocator routes growing large
immutable values to shareable regions, and can freeze a closed private region
on send. Mixed graphs take a bounded, explicit copy fallback. The performance
gate must include both first send and steady-state sends; simply naming an
`Arc` does not remove the first graph walk. The existing reserved shared header
subtag is an implementation option, while interior shared cons pointers need
O(1) area ownership lookup by address range or page metadata
([ADR 0003](../adr/0003-shared-term-tag.md); the parked
`wip/s28_shared@3bc5bdf:crates/term/src/shared.rs:212-231` uses a
linear scan for non-root pointers).

The allocation policy is size based and applies to all terms. Constructors
with a known large size allocate directly into a private-to-the-builder
shareable region. For an incrementally prepended list, track the growing
spine size; when it crosses a small threshold, copy that bounded prefix once
at construction time, then put subsequent cons runs in fixed-size chunks.
Each new chunk can hold one ownership reference to the older chunk; a send
increments only the top area owner. A partially filled chunk can be sealed
at send if its references are closed. Small or short-lived lists stay in the
moving nursery. A head that points to a mutable builder or an unsealed
private graph forces closure work or the copy fallback. This allocation
policy is generic for large immutable values and must be exercised with
non-uniform lists, nested tuples, maps, binaries, and sublist sends.

For scheduling, keep VM-owned worker threads, priority-aware local queues,
work stealing, and a **bounded local `runnext` slot**. Deliver a message to a
waiting process by publishing its envelope, changing `WAITING` to `QUEUED`
once, and placing it in the sender worker's `runnext`. When the sender blocks
or yields at a reduction safe point, run the receiver on that worker with the
remaining budget. This is a process switch inside the worker, not an OS thread
handoff or an immediate call into the receiver during `send`. The limit and
reduction accounting must force an ordinary queue turn, including for a
ping-pong pair. Work stealing remains necessary for `fanin`, `fanout`, and
`tasks_*`; timers and `kqueue`/`epoll` readiness should enter those same
queues. Go explicitly rejects direct goroutine handoff for locality and thread
thrashing reasons ([`proc.go:44-75`](../../ref/go-1.25.7/src/runtime/proc.go#L44),
[`runqput:7053-7085`](../../ref/go-1.25.7/src/runtime/proc.go#L7053)).

The runner-up is the parked **copy-on-first-send shared graph** design from
`wip/s28_shared@3bc5bdf`: it can validate lifetime and GC integration sooner,
and repeated sends are cheap. Its `size_object` plus `copy_term` first
promotion costs more than the whole Go `broadcast` kernel in the scratch probe
below, so it is a compatibility bridge rather than the final performance
architecture. A global concurrent GC would make pointer send cheap but would
add a global tracing and write-barrier domain to every process, weaken
per-process pause isolation, and make the compact `tasks_*` memory target much
harder. Pony's immutable-sharing capability model motivates the design; area-level
reference counting supplies lifetime without a global heap.

## Evidence and measurement limits

Numbers labeled **gate** come from the five-run Go analysis in
[`docs/perf/go-analysis.md`](../perf/go-analysis.md); kernel and wall medians
there come from separate runs. Numbers labeled **supplied** are the task
brief's integrated Arinsal snapshot from another checkout. Numbers labeled
**measured here** are the 2026-09-25 probes: this worktree's release scheduler
example or the scratch programs under `tmp/messaging/` on the M1 Pro. The
statement that this VM did not depend on `arinsal-sched` is superseded: the
2026-09-26 survey ran ping-pong and `gen_server:call` on a VM that uses
`arinsal-sched` (see measured update below). A prebuilt
`s2_proc2/target/release/arinsal` binary from 17:37 on 2026-09-25 did run the
same compiled `bench.erl`, so the integrated table is a **single-run historical
probe** of that binary, not a reproducible build of this checkout. `sample` could not examine the child
process, and `xctrace` could not create its Instruments cache in this sandbox.
The fractions below are a **cost reconstruction**, not sampled CPU
percentages; obtaining a merged-VM profile is an acceptance task.

| Operation | Measured here | What the number includes |
| --- | ---: | --- |
| Scheduler dummy `pingpong` | 174.5–176.2 ns/round trip | 2 process dispatches and empty envelopes; no BEAM instructions |
| Scheduler dummy `ring`, 1,000 tasks | 80.3 ns/hop with 8 workers; 95.9 ns/hop with 4 workers | Empty envelope and scheduler only; 4-worker scratch run used 20M hops |
| Scheduler dummy `fanin` | 334.9 ns/message, 8 workers | 1,000 producers, 2M empty messages, one sink |
| Scheduler dummy `fanout` | 75.7 ns/message, 8 workers | 1M empty messages to 1,000 sinks |
| 2026-09-25 mailbox push + detach + pop | 30.4 ns/message | One thread, `Incoming<u64>`; allocation and `SeqCst` CAS included |
| `Arc` clone of 512 KiB vector | 10.1 ns/clone | One-thread uncontended ownership increment, not send/wake |
| Default 1,048,576-slot scheduler table with one idle task | +12,992,512 bytes peak RSS | `getrusage` before/after `Scheduler::new`; four workers |
| Copy a flat 512 KiB vector | 9.0 µs/copy | Allocation plus contiguous copy |
| `size_object` / `copy_term` on 65,536 cons | 2.01 / 2.44 ms | 131,072 words (1 MiB of cells); copy uses a fresh `ProcessHeap` |
| Sum 65,536 linked cells × 1,500 / flat words × 1,500 | 349.5 / 9.6 ms | Scratch Rust loop, contiguous cons and flat vector; not VM or Go code |

The scratch commands were `cargo run --release --manifest-path
tmp/messaging/Cargo.toml --bin cost`, `--bin term_cost`, and
`--bin pid_table`, and `cargo run --release -p arinsal-sched --example bench -- all`. The longer
4-worker ring probe used `tmp/messaging/src/main.rs`. Concurrent timing runs
were discarded after they interfered with one another; these numbers are
single probes, not confidence intervals. The checked-in scheduler example
uses `()` as the message
([`examples/bench.rs`](../../crates/sched/examples/bench.rs)), so its
80–96 ns/hop is a lower-bound-style component measurement, not an achieved
BEAM `ring` result.

The integrated probe used `erlc -o tmp/messaging tools/bench/kernels/bench.erl` and
`python3 tmp/messaging/probe.py <case> <args>`. The script runs the in-flight
binary and polls Darwin `proc_pidinfo(PROC_PIDTASKINFO)` approximately every
millisecond; sampled peak RSS can miss shorter spikes. These are **not** the
five-run acceptance medians.

| In-flight `s2_proc2` binary, measured here | Kernel from VM | Sampled peak RSS | Go gate kernel / RSS |
| --- | ---: | ---: | ---: |
| `pingpong` 1M | 525.5 ms | 16.6 MiB | 305.7 ms / 3.6 MiB |
| `ring` 1,000 × 2M | 1,494.8 ms | 23.7 MiB | 382.8 ms / 6.5 MiB |
| `fanin` 2M | 658.6 ms | 244.5 MiB | 962.2 ms / 6.6 MiB |
| `fanout` 1M | 342.8 ms | 21.5 MiB | 158.3 ms / 6.6 MiB |
| `bigmsg` 200 pairs | 1,017.9 ms | 27.1 MiB | 15.0 ms / 10.0 MiB |
| `tasks_100k` | 255.5 ms | 85.5 MiB | 99.0 ms / 259.3 MiB |
| `forward` 20 passes, quick diagnostic | 834.4 ms | 27.8 MiB | Full gate uses 1,500 passes |
| `broadcast` 2 rounds, quick diagnostic | 8,218.9 ms | 565.8 MiB | Full gate uses 12 rounds |

`fanin` has already cleared its Go **time** gate in this one in-flight run,
but uses about 37× Go's RSS. The quick `broadcast` run exceeds the full Go
RSS gate after only two rounds. An unbounded mailbox is required by the
language, yet peak occupancy can be controlled by receiver throughput and
scheduler fairness; this is a first-order architecture problem, not merely
an allocator tweak.

The supplied `forward` takes 103,415 ms and `broadcast` 83,984 ms, versus Go
gates of 47.6 and 3.9 ms: about 2,173× and 21,534×. Each list has 65,536
cons, so 15,000 forward sends and 12,000 broadcast sends copy about 15.0 and
12.0 GiB of cells in the naive scheme. On the in-flight `s2_proc2` copy path,
each send calls `size_object` and then `copy_term` (its
`crates/vm/src/process.rs:19-35`). Applying the measured 4.45 ms
per-message primitive to those send counts reconstructs **66.8 s / 53.4 s**,
or roughly **65% / 64%** of the supplied times. This percentage is conditional
on the scratch cost transferring to the in-flight VM; the remaining 35–36%
contains allocation, scheduler, receive, and list computation. It is not a
profile of the supplied binary. Even an ideal mailbox leaves a large copy
floor: `broadcast`'s reconstructed copy work alone is 13,700× its Go gate.

| Supplied integrated case vs isolated component | Reconstructed share of supplied time | Component cost at measured rate |
| --- | ---: | --- |
| In-flight `pingpong` 525.5 ms vs 176 ns/RT dummy scheduler | ~33% scheduler primitive, ~67% VM/envelope/other | Time can pass Go only if the latter drops below 130 ns/RT; fixed PID table still fails RSS |
| In-flight `ring` 1,494.8 ms vs 96 ns/hop dummy scheduler | ~13% scheduler primitive, ~87% VM/envelope/other | Time can pass Go only if the latter drops below 95 ns/hop; current PID table fails RSS |
| `forward` 103.4 s with the `s2_proc2` deep-copy primitive | ~65% size-and-copy reconstruction | ~66.8 s from copies alone, far above 47.6 ms Go |
| `broadcast` 84.0 s with the `s2_proc2` deep-copy primitive | ~64% size-and-copy reconstruction | ~53.4 s from copies alone, far above 3.9 ms Go |
| In-flight `bigmsg` 1.02 s, 200 list sends | ~87% size-and-copy reconstruction | ~0.89 s from list copies alone at scratch cost, far above 15.0 ms Go |

The first two rows divide measurements from **different implementations**:
the dummy scheduler omits BEAM work, while the integrated figures come from
the prebuilt in-flight binary. These shares are
budget indicators, not profiler attribution. They show why scheduler and VM
integration needs measurement before making a speed claim. The copy floors
apply specifically to a `size_object` plus `copy_term` design; a specialized
single-pass copier could reduce the constant but remains O(list length) on
every send.
Even replacing graph traversal with an impossibly clean memcpy-like path
cannot rescue repeated copying here: extrapolating the measured 9.0 µs per
512 KiB flat copy to the list's 1 MiB cells gives an optimistic 18 µs/send,
or **270 ms forward** and **216 ms broadcast** before scheduling, acknowledgement,
or list traversal. Those are still 5.7× and 55× the Go kernel gates. This is
the best-case time scale of the current copy-on-every-send architecture under
the measured contiguous-copy rate, not a rigorous hardware lower bound.

After eliminating send copies, `forward` has another floor: its last process
runs `lists:sum/1` over the list 1,500 times
([`bench.erl:162-187`](../../tools/bench/kernels/bench.erl#L162)). The 349.5 ms linked-sum
probe already exceeds Go's 47.6 ms whole kernel. Therefore the region design
also needs a **generic dense-list scan**: sealed contiguous cons runs carry
range/stride metadata, and a guarded interpreter or JIT loop loads several
small-integer heads without following each `tail` pointer. It falls back at
an improper tail, a non-integer head, or a region boundary. This helps any
numeric traversal over a dense list, rather than recognizing `bench.erl`.
The acceptance gate must measure the combined send and consumer path. The
9.6 ms flat scan is evidence of headroom, not a prediction for VM code.

## Measured update (2026-09-26)

Source: [memory and process survey](../perf/memory-processes-survey.md).
Medians of three paired runs on a shared host. OTP on this machine defaults
to 10 schedulers ([runtime defaults](../perf/runtime-defaults.md)); the 1/2/4/8
worker sweep later in this page is unchanged.

| Kernel | Arinsal | ERTS |
| --- | ---: | ---: |
| Atom ping-pong, 1 worker, 10k | 1,182 ns/round trip | 1,656 ns |
| Atom ping-pong, 4 workers, 10k | 1,225 ns/round trip | 485 ns |
| `spawn_link`, trap exit, 10k | 2,923 ns | 2,826 ns |
| Spawn, monitor, `DOWN`, 1k | 4,166 ns/cycle | 2,541 ns |
| Same, 10k | 9,847 ns/cycle | 2,452 ns |
| Same, 30k | 31,439 ns/cycle | 2,427 ns |
| `gen_server:call`, 4 workers, 1k | 11,309 ns/call | 1,100 ns |
| Same, 10k | 17,701 ns/call | 1,002 ns |

The Go ping-pong gate cited by that survey is 306 ns/round trip. The one-thread
mailbox push + detach + pop is ~23–26 ns/message. Two such operations are
~46–52 ns, about 4% of the four-worker round trip, so this primitive does not
explain 1,225 ns. The 2026-09-25 scratch figure of 30.4 ns is an earlier
one-thread probe of the same shape.

Monitor/`DOWN` growth is a retained receive-marker key: `Reserve` and `Bind`
insert two keys, and `Clear` removes only the bound reference. Counters showed
`markers=1025` after 1,024 `DOWN` deliveries and `markers=9217` after 9,216,
with an empty mailbox and zero active monitors. A Rust marker model at 10k
cycles took 19,897 ns/op while retaining the reserved key and 41 ns/op when
that key was removed on bind. `gen_server:call` kept 1,002 markers after 1,000
calls and 10,002 after 10,000, with zero active monitors. Recorded GC on the
10k monitor run was below 0.5% of 98.67 ms, and on 1,000 `gen_server:call`s
under 0.5% of 10.57 ms.

First follow-up: release the reserved marker when it is bound, then retest
selective receive against OTP 29.1.1. Mailbox batching stays for multi-producer
bursts. The earlier 0.01× spawn and 0.11× ping-pong notes describe other
programs or revisions; this minimal kernel does not reproduce them. Linked
spawn/exit (2,923 ns versus 2,826 ns) is comparable within shared-host noise.
Timer start/cancel was 1,081 ns/pair versus erts 192 ns; the survey did not
split the timer-map lock from the scheduler wheel lock.

## Runtime survey

Costs in this table are either measured in the repo benchmark, measured above,
or stated as bytes/atomics and asymptotic work from source. A published
scheduler speedup is not a transferable ns/op measurement.

| Runtime | Mechanism and operation cost | BEAM fit |
| --- | --- | --- |
| Go 1.25.7 | `hchan` lock, wait queues, direct copy to a waiting goroutine's stack, or typed copy into a buffer; a `[]uint64` send copies a 24-byte slice header and shares the backing array ([`chan.go:34-59,222-249,318-350,392-411`](../../ref/go-1.25.7/src/runtime/chan.go#L34)). **Gate measurements:** 305.7 ns/ping-pong round trip, 191 ns/ring hop, 481 ns/fanin message, 158 ns/fanout message; 3.17 µs/forward hop including final scan and ack. `P` queues, `runnext`, stealing and netpoll are in [`proc.go`](../../ref/go-1.25.7/src/runtime/proc.go#L7053). | Scheduler policy transfers. Arbitrary Go pointer sharing relies on one global heap/GC and does not provide private BEAM heap accounting. Go channels do not implement selective receive or the BEAM signal stream. |
| Rust/Tokio | Owned values or `Arc` move through channels; an `Arc` clone measured here at 10.1 ns before queueing. The repo's Tokio benchmark measured 212.5 ms/ring (106 ns/hop), 7,705.5 ms/ping-pong (7.71 µs/RT), 1,076.8 ms/fanin (538 ns/message), and 517.1 ms/tasks_1m (0.52 µs/task), from [`tools/bench/baseline/arm64-otp29.1.1.json`](../../tools/bench/baseline/arm64-otp29.1.1.json). Tokio uses local queues, a next-task slot, bounded stealing and a reactor ([scheduler design](https://tokio.rs/blog/2019-10-scheduler), [cooperative budget](https://tokio.rs/blog/2020-04-preemption)). | Useful queue and wake design, but `.await`-only cooperation cannot preempt arbitrary BEAM bytecode or NIFs, and Tokio channels do not preserve OTP selective receive and signal behavior. The poor measured ping-pong is a warning against adopting Tokio as the VM scheduler wholesale. |
| Seastar | One reactor per core, local state, explicit `submit_to` cross-core messages; local operations avoid shared locks, remote operations pay a queue publication and future completion. Its docs provide no comparable ns/op for these benchmarks ([tutorial](https://docs.seastar.io/master/tutorial.html), [`submit_to`](https://docs.seastar.io/master/classseastar_1_1smp.html)). | Sharded I/O ownership is useful. Strict thread-per-core process ownership would make migration and a single hot `fanin` receiver difficult; BEAM processes must migrate safely. |
| Pony / ORCA | `iso` transfers uniqueness and `val` shares immutable objects; payload bytes copied at send can be zero ([capabilities](https://tutorial.ponylang.io/reference-capabilities/passing-and-sharing.html)). ORCA uses actor-local collection with ownership/reference counts and causal control messages ([ORCA paper](https://www.ponylang.io/media/papers/orca_gc_and_type_system_co-design_for_actor_languages.pdf)). No credible same-machine ns/op exists here. A graph walk or bookkeeping may still be required to establish cross-actor ownership. | Region-level immutable sharing is the best semantic analogue. Erlang bytecode has no `iso` type proof, so Arinsal must prove closure dynamically or allocate shareable regions by construction. |
| Koka / Perceus | Compiler inserts precise reference counts and reuses uniquely owned functional values in place; pointer reuse can eliminate allocation, while a shared ownership change is O(1) per counted object. No comparable send ns/op is cited by the [paper](https://www.microsoft.com/en-us/research/publication/perceus-garbage-free-reference-counting-with-reuse-2/). | Useful for JIT uniqueness of transient list/map builders. Per-cell RC on a 65,536-cons message is O(n) and conflicts with the send target; count regions instead. |
| ERTS 17.1 | Copies ordinary message data, but shares refc binaries and literals ([OTP efficiency guide](../../ref/otp-29/system/doc/efficiency_guide/eff_guide_processes.md#L115)). Its signal queue and receive markers are behavior references, not the desired speed architecture. | Preserve its externally visible ordering, priority messages, marker semantics, and exceptions. Do not inherit large-list copying or run-queue policy. |

The Tokio and Go numbers are whole benchmark kernels, not isolated channel
operations. The Tokio baseline predates the separate five-run Go analysis and
was obtained under its own load; the relative figures are directional. The
Pony, Seastar, and Perceus rows report algorithmic cost where no comparable
hardware measurement exists.

## Mailbox, signals, and direct scheduling

Keep **one ordered ingress stream per recipient** for both messages and
control signals. The language promises ordering only for multiple signals
from the same sending entity to the same destination; different senders may
interleave arbitrarily ([OTP signal delivery](../../ref/otp-29/system/doc/reference_manual/ref_man_processes.md#L495)). At receive, process control signals in ingress order and put ordinary messages in a receiver-owned sequence. OTP 29 priority messages can reorder the *message queue* while preserving signal arrival order, so a priority alias needs a separate insertion position in the private queue, not a second unordered ingress channel ([OTP priority message rules](../../ref/otp-29/system/doc/reference_manual/ref_man_processes.md#L350)). Trace and distribution paths must use the same logical ordering boundary. Flush a sender's pending message block before its later control signal, process exit, or another operation whose reply ordering depends on delivery.

For the common sparse mailbox, use an inline immediate envelope and an MPSC
publication with one sleeping-to-runnable CAS. For bursts to one recipient,
allocate fixed-size nodes or blocks from worker-local slabs and publish a
whole ordered block; the receiver detaches a batch and scans it without a
per-message `Box` allocation. Flush at a bounded reduction safe point so a
long producer cannot indefinitely delay delivery. A block must not reserve a
global queue position and then stall behind a preempted producer. Per-sender
queues would reduce cache-line contention but add one lane per active sender,
merge work for selective receive, and costly `process_info(messages)` walks;
use them only if a measured MPSC contention wall remains after batching.
To address the in-flight `fanin` memory spike, track ingress bytes and
message count per recipient. When a hot receiver has a large backlog, shorten
producer reduction slices and favor that receiver's next runnable turn, with
a bounded priority donation so unrelated processes remain fair. Do not make
`send` itself wait for space: Erlang mailboxes are unbounded and send is not a
Go-style bounded-channel operation. The target is a low peak occupancy while
the consumer keeps pace, verified on non-benchmark burst workloads too.
The Treiber-style head performs a `SeqCst` CAS per message, then
reverses nodes into a `VecDeque`
([`mailbox.rs:7-83`](../../crates/sched/src/mailbox.rs#L7)). The 2026-09-25
one-thread probe was 30.4 ns; the 2026-09-26 survey measured ~23–26 ns. Either
figure is small beside `ring`. The allocation and hot head still matter for
`fanin`.

Selective receive needs a stable save position in the **private message
sequence**, with `recv_marker_reserve`, `bind`, `use`, and `clear` tied to the
compiler-generated reference, including markers spanning a detached ingress
batch ([`genop.tab:630-645`](../../spec/otp-29.1.1/genop.tab#L630),
[`msg_instrs.tab:24-41`](../../ref/otp-29/erts/emulator/beam/emu/msg_instrs.tab#L24)).
Ordinary selective receive remains O(number of inspected messages); the
compiler's reference optimization starts after the mark
([OTP efficiency guide](../../ref/otp-29/system/doc/efficiency_guide/eff_guide_processes.md#L128)). An optional hash index may accelerate exact-reference matches later, but cannot change first-match order and must be invalidated on removal, priority insertion, or alias changes. The current scheduler's `Private::save` is a numeric cursor, and the in-flight `s2_proc2` VM receive code uses a `VecDeque` cursor; neither implements OTP's marker instructions yet.

Scheduling must reserve fast `runnext` for a newly runnable receiver of
eligible priority and carry the *remaining* reductions. The current
`arinsal-sched` already has this shape
([`lib.rs:398-424,509-550,868-980`](../../crates/sched/src/lib.rs#L398)),
but external enqueues go through a global injector and walk a sleeper mutex
([`lib.rs:387-396`](../../crates/sched/src/lib.rs#L387)); local
enqueues should notify at most one sleeping worker when extra parallel work
exists. Keep one runnable copy per process through an atomic state machine.
`poll_timers` and per-worker `mio` readiness should feed the same local queue;
do not wake all workers for one socket. Dirty NIFs stay outside the normal
worker pool. Preempt at BEAM reduction safe points, including long-running
native helpers via explicit budgets, and preserve hot-code generation pins
across suspension.

The fixed-size PID table is also a memory wall: `Config::default()` asks for
1,048,576 slots, and `ProcessTable::new` allocates every atomic slot and
generation immediately ([`lib.rs:168-188,274-296`](../../crates/sched/src/lib.rs#L168)).
The scratch `pid_table` probe measured **12,992,512 bytes** more peak RSS
after constructing a four-worker scheduler with one task. Replace the flat
array with lazily allocated fixed-size pages while preserving generation tags
and epoch-safe lookup (ADR 0010). Without this, even a perfect ping-pong
kernel cannot pass Go's 3.6 MiB RSS gate. The idle stealing path also builds
and sorts a `Vec` of victims ([`lib.rs:998-1020`](../../crates/sched/src/lib.rs#L998));
use a fixed, allocation-free neighbour/random order.

### Parallel scaling expectations

`pingpong`, `ring`, `forward`, and `bigmsg` have one active token or one
sender/receiver pair, so more workers should not improve throughput; their
4-worker time should stay near the 1-worker time, and adding workers must not
cause recurring migration or idle spinning. `fanin` has parallel producers
and one receiver, so it can improve until the receiver and ingress cache line
saturate; block publication should move that limit outward. `fanout` has one
producer and many receivers, while `broadcast` also funnels acks to one
collector; their maximum speedup is bounded by those serial stages.
`tasks_*` is the true scheduler/allocator scaling test: process creation,
release and teardown should distribute across workers and preserve the
roughly 1.9 KiB/task RSS target. Expect no universal linear scaling claim:
the acceptance sweep records throughput, CPU, wake counts, migrations,
allocation bytes and RSS at 1, 2, 4 and 8 workers, then compares against Go
at each worker count. Per-worker queues should add O(workers) memory; each
large shared graph adds O(1) storage plus one small ownership record per
process that references it, rather than O(recipients × graph size).

## Cost model and gates

Predictions below are **targets**, not measured results. `ns/op` includes
the benchmark's relevant work divided by its count; it is not the isolated
send instruction latency. The Go values are kernel ms / peak RSS MiB from
[`go-analysis.md`](../perf/go-analysis.md). Passing also requires lower
five-run **wall** median, exact output, and lower RSS on the same host.

| Benchmark | Go gate | Arinsal predicted target | Main condition |
| --- | ---: | ---: | --- |
| `pingpong` 1M RT | 305.7 ms / 3.6 MiB (306 ns/RT) | **250 ms / 3.2 MiB (250 ns/RT)** | Local next dispatch; ≤75 ns/RT VM overhead beyond 175 ns dummy path |
| `ring` 2M hops | 382.8 ms / 6.5 MiB (191 ns/hop) | **300 ms / 5.2 MiB (150 ns/hop)** | ≤54–70 ns/hop above 4–8-worker dummy scheduler; inline tuple envelope |
| `fanin` 2M messages | 962.2 ms / 6.6 MiB (481 ns/msg) | **750 ms / 5.5 MiB (375 ns/msg)** | Batched MPSC and one wake per sleep transition |
| `fanout` 1M messages | 158.3 ms / 6.6 MiB (158 ns/msg) | **130 ms / 5.0 MiB (130 ns/msg)** | Inline atoms, cached safe PID lookup, worker-local enqueue |
| `forward` 1,500 passes / 15k hops | 47.6 ms / 4.3 MiB (3.17 µs/hop) | **40 ms / 4.0 MiB (2.67 µs/hop)** | Region already sealed or freeze <0.1 ms; dense-list sum ≤20 ms; 15k sends+acks and VM ≤20 ms |
| `broadcast` 12k deliveries | 3.9 ms / 7.1 MiB (325 ns/send+ack) | **3.4 ms / 6.5 MiB (283 ns/send+ack)** | First region publication <0.1 ms; 1,000 compact processes; batched wake/acks |
| `bigmsg` 200 pairs | 15.0 ms / 10.0 MiB (75 µs/pair) | **13 ms / 7.5 MiB (65 µs/pair)** | Refc binary, sealed list, dense scan of 13.1M heads, virtual GC accounting |
| `tasks_100k` | 99.0 ms / 259 MiB (0.99 µs/task) | **80 ms / 200 MiB (0.8 µs/task)** | Slab process allocation, lazy cold fields, batch wake |
| `tasks_1m` | 1,205.6 ms / 2,567 MiB (1.21 µs/task) | **950 ms / 1,900 MiB (0.95 µs/task)** | ≤1.9 KiB/task RSS and no global creation lock |

`forward` and `broadcast` depend on a first-send path much faster than the
measured 4.45 ms graph size-plus-copy. The small wall and RSS gates also
depend on the CLI startup improvements identified in `go-analysis.md`. If
region closure or dense traversal cannot meet these conditions, these two
predictions fail; scheduler tuning cannot compensate. The `tasks_*` Go code
releases waiters by closing one channel, while Erlang sends one atom to each
process ([`bench.go:71-80`](../../tools/bench/vs-go/bench.go#L71),
[`bench.erl:39-42`](../../tools/bench/kernels/bench.erl#L39)); the gates compare complete
programs rather than identical primitive operations.

## Migration, parallel work, and acceptance

1. **Integrate the VM processes and measure them.** Finish `s2_proc2`'s
   removal of the global `Mutex<Vm>`, preserve the process/scheduler split,
   and resolve its current merge conflicts before timing. Replace per-send
   `Message::copy_from` and per-run register-array swaps/copies in
   `process.rs:75-130,223-271` with stable per-process register storage and
   envelope preparation. Replace the eagerly sized PID table with lazy pages.
   Gate: unmodified `pingpong` <305.7 ms kernel,
   <306.4 ms wall, <3.6 MiB RSS, and `ring` <382.8 ms kernel,
   <323.7 ms wall, <6.5 MiB RSS. Record per-phase VM counters so a future
   review has real CPU fractions.
2. **Build the shared-region term path in parallel with scheduler work.**
   Retain `s28_shared@3bc5bdf`'s immutable-area lifetime tests and GC root
   concepts, but replace first-send `size_object` plus `copy_term`, root-only
   cache, linear `shared_owner` scan, and per-delivery full virtual-word scan
   with allocation-time region metadata, constant-time interior ownership,
   and incremental virtual accounting. Keep the small-fragment path. Gate:
   first and repeated send of a 65,536-cons list, including wrapper tuple,
   <0.1 ms when region-eligible; `broadcast` <3.9 ms kernel, <8.2 ms wall,
   <7.1 MiB RSS and `bigmsg` <15.0 ms kernel, <18.1 ms wall, <10.0 MiB RSS.
   The parked `s28_shared` implementation should not merge unchanged as the
   final performance path.
3. **Improve mailbox and worker locality in parallel with region work.**
   Keep the unified signal contract (ADR 0009), process generation tags
   (ADR 0010), bounded `runnext`, and deterministic simulator. Replace the
   `Box`-per-message reverse-to-`VecDeque` ingress with worker-local slabs and
   optional ordered block publication; replace broadcast wakeups and global
   injector use for local work. Gate: `fanin` <962.2 ms kernel, <984.9 ms
   wall, <6.6 MiB; `fanout` <158.3 ms kernel, <154.1 ms wall, <6.6 MiB.
   Record queue high-water messages/bytes and receiver-vs-producer CPU; the
   `fanin` gate specifically requires reducing the measured 244.5 MiB spike
   without changing non-blocking send semantics. Sweep 1, 2, 4, 8 workers
   and require no lost wakeups or same-sender signal-order failures under
   contention.
4. **Add generic dense-list traversal and compact process allocation in
   parallel.** The list track is required for `forward` <47.6 ms kernel,
   <50.4 ms wall, <4.3 MiB. The process track is required for both `tasks_*`
   gates in the table. Preserve old code generation pins, reductions and
   priority scheduling. Neither track may special-case benchmark modules,
   functions, constant values, or shapes unique to these scripts.
5. **Close behavior and scaling gates before declaring success.** Run
   differential OTP tests for message copying, signal ordering, priority
   aliases, selective receive markers, timeouts, tracing, `process_info`,
   `garbage_collect`, NIF term access, distributed encoding, and hot code
   purge. Check five-run kernel, wall and RSS medians for every benchmark at
   `+S 4:4` / `GOMAXPROCS=4`. Sweep 1, 2, 4, 8 workers for `fanin`,
   `fanout`, `broadcast`, and `tasks_*`: throughput should scale until the
   program's actual single receiver or acknowledgement collector dominates;
   no global mutex should serialize unrelated recipients. Use the Go gate at
   each matching worker count rather than claiming a 4-worker win suffices.

The process-memory ADR 0006 needs an amendment for shared regions, while
keeping a compact private stack/nursery. ADR 0009's logical unified stream
remains valid, though the exact queue representation is replaceable. Existing
`s2_proc2` process isolation, signals, and receive work are prerequisites;
its deep-copy message path and repeated register copies become obsolete.
`s28_shared`'s area ownership/GC tests remain useful, while its first-copy
promotion and linear area lookup become obsolete for the Go gates.

## Semantic contracts and risks

- **Isolation:** every published graph is immutable. Region sealing has a
  release fence; readers acquire through the mailbox. Native writable binary
  owners stay private. New mutable descendants cannot be installed in a sealed
  graph. A failed closure proof takes the copy fallback.
- **Lifetime and GC:** mailbox envelopes hold a region owner before a receiver
  can see the root; process GC moves only private words and updates/relinquishes
  its area handles. Off-heap binaries, fun/code references, NIF resources,
  literals, and interior subterms remain pinned until the last owner is gone.
  Large final release is deferred and budgeted to avoid a sender-side pause.
- **Accounting:** `process_info(memory)`, `total_heap_size`, message queue
  data, `erlang:memory`, and GC triggering are observable. Charge a virtual
  retained-word share to each process, including pending envelopes, and test
  it against OTP 29.1.1. Exact physical RSS cannot equal a copied-heap VM
  while sharing; document any accepted introspection difference explicitly.
  A one-shot OTP probe here sent `{data, lists:duplicate(65536,7)}` to a
  waiting process and returned `[{message_queue_len,1},{memory,1051312},
  {total_heap_size,131308}]`, confirming the size is visible before receive.
- **Preemption and exceptions:** no process runs inside another process's
  heap during `send`; receiver execution begins at a scheduler safe point.
  Copy/freeze failure must raise the matching BEAM exception without leaving
  a partially published message. A blocked or killed process releases region
  handles after signals and resource cleanup in OTP order. Hot code references
  in shared funs retain the relevant old module version until safe purge.
- **Signals and receive:** same-sender signal order survives batched publication;
  priority affects message insertion only. Markers cannot be approximated by
  blindly resetting a numeric cursor. A sleeper wake is paired with the
  ingress publication in one state protocol; adversarial lost-wakeup tests
  must cover send/wait/timer/exit races.

The principal unresolved performance risk is first-send region closure and
dense-list scanning with real BEAM instructions. The principal correctness
risk is retaining and accounting shared interior roots across minor/full GC,
NIF access, and code purge. Both have explicit acceptance gates above.
