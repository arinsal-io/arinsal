# Memory, process, message, and exception costs (2026-09-26)

## Question and method

What part of Arinsal's allocation and process gap is the word allocator, GC,
process construction, mailbox, or higher BEAM work? The same OTP 29.1.1
[`micro.erl`](../../experiments/perf/pf_mem/micro.erl) runs on this worktree's
release `arinsal` and reference `erl` back to back. The
[`runner`](../../experiments/perf/pf_mem/run.py) alternates order and reports
the median of three paired runs. Timing begins inside the BEAM function and
excludes VM boot; process start/exit tests still include scheduler work. The
[Rust prototypes](../../experiments/perf/pf_mem/src/main.rs) time actual
`ProcessHeap`, `Process`, `TermBuilder`, and `Incoming` paths beside isolated
alternatives. Machine: M1 Pro, Rust 1.98.1, Go 1.25.7, ERTS 17.1. Every
Arinsal call has `timeout 300`. All results below passed the same return-value
check in both BEAM engines. These are subsystem diagnostics, not five-run Go
gate results.

The table is one representative paired block. The host was shared: a later
block at load average 12.74 measured 219/24 ns for Arinsal/ERTS cons and
3,719/58 ns for direct throw, versus 196/17 and 3,414/54 in the quieter
block. Spawn/link/exit varied by about 10–20% at 10k cycles. Large gaps and
the monitor growth pattern reproduced; absolute values
must be rerun on a quiet host before acting as project gates.

| Kernel, operations | Arinsal | ERTS | Go-equivalent anchor | Prototype/component |
|---|---:|---:|---:|---:|
| Cons, 100k | **196 ns/cons** | 17 ns | 17.6 ns/tree node† | checked bump + writes 3.5 ns; local cursor 2.8 ns |
| Nested two-tuple, 100k | **215 ns/tuple** | 29 ns | 17.6 ns/tree node† | builder + writes 4.2 ns; local cursor 3.8 ns |
| `spawn_link`, trap normal exit, 10k | **2,923 ns/process** | 2,826 ns | 990 ns/task† | actual spawned-process constructor ~115–130 ns with counters‡ |
| Spawn, monitor, receive `DOWN`, 1k | **4,166 ns/cycle** | 2,541 ns | — | marker-map model at 10k: 19,897 ns retained / 41 ns cleaned‡ |
| Same monitor cycle, 10k | **9,847 ns/cycle** | 2,452 ns | — | active monitors and mailbox both empty at end |
| Same monitor cycle, 30k | **31,439 ns/cycle** | 2,427 ns | — | reserved markers retained across cycles |
| Atom ping-pong, one worker, 10k | **1,182 ns/round trip** | 1,656 ns | — | mailbox push + detach + pop 23 ns/message |
| Atom ping-pong, four workers, 10k | **1,225 ns/round trip** | 485 ns | 306 ns/channel round trip† | same 23 ns mailbox component |
| `gen_server:call`, four workers, 1k | **11,309 ns/call** | 1,100 ns | 306 ns/channel round trip† | — |
| Same `gen_server:call`, 10k | **17,701 ns/call** | 1,002 ns | — | — |
| Direct `try throw catch`, 10k | **3,394 ns/throw** | 55 ns | — | — |
| Conditional throw through `maybe_throw`, 10k | **1,442 ns/throw** | 28 ns | — | same path without throw: 559 ns (ERTS 12 ns) |
| `make_ref`, 10k | **414 ns/ref** | 10 ns | — | relaxed atomic + three-word term: 4.2 ns |
| Timer start/cancel, 1k | **1,081 ns/pair** | 192 ns | — | — |
| Minor GC, 1 MiB of live cons | **1.50–1.63 ms/MiB** | — | — | same collector without sizing pass: 0.77–0.79 ms/MiB |
| Minor GC, 1 MiB of dead cons | **0.006 ms/MiB** | — | — | zero words copied |

† Go anchors are from the five-run [Go analysis](go-analysis.md#trees) and
exercise different source programs. Its tree node includes allocation, check,
and GC; `tasks_100k` includes blocking and release; a channel has no BEAM
monitor or selective receive. They establish scale, not direct speedup ratios.
‡ The constructor counter includes a clock read and measured 10,001
`with_registers` calls during 10k spawn/link/exit cycles. `Process::new` is the
public 1,024-register constructor, whereas spawned children use `with_registers`
with a lazy heap and argument-sized registers; its 466–485 ns cannot be
assigned to the spawn cycle. The compact record omits dynamic register
extension and several VM duties;
the marker-map model copies the reserve/bind/clear and full-value-scan shape,
but does not run BEAM. These are limits on the *local mechanism*, not integrated
process results. One versus four workers
does not force the two peers onto different schedulers, so the four-worker row
is a multi-worker opportunity, not a verified cross-scheduler measurement.

### Where the measured time goes

**Allocation and GC.** [`ProcessHeap::alloc`](../../crates/term/src/heap.rs#L462)
already checks capacity and advances a word cursor. The isolated checked
two-word write takes 3.1–3.7 ns (about 1.6–1.9 ns per word); the local cursor
saves only 0.6–0.9 ns. The three-word tuple is 4.2–5.2 ns through
`TermBuilder`, or roughly 1.4–1.7 ns/word. BEAM list and tuple instructions
already use the VM's own [`cursor_alloc`](../../crates/vm/src/lib.rs#L47), so
the local-cursor alternative is close to their current allocation mechanism.
Thus the allocator alone cannot
explain 196–215 ns per BEAM object. `ARINSAL_STATS=1` on a 100k cons run
reported `GC=9 GC_NS=4166916` during 20.27 ms inside the kernel, about
**20.6%**. The tuple run reported `GC=10 GC_NS=5543956` during 21.54 ms,
about **25.7%**. The non-GC remainder includes instructions, JIT root work,
loop calls, term construction, and scheduling; no sampled percentage among
those parts was obtainable. A 20-million-cons run took 7.45 s with 1.08 s
recorded GC (14.5%), confirming that an allocator-only change has a small
ceiling.

The direct live-heap collector probe allocates exactly 131,072 words of cons
cells and roots the entire list. With `min_heap_size=64`, the sparse/growth
branch in [`collect`](../../crates/term/src/gc.rs#L518) calls
`reachable_words` before copying. Setting the policy minimum to the already
allocated 131,072 words avoids that sizing pass for this probe, while both
variants still copy 131,072 words. The paired drop from ~1.55 to ~0.78
ms/MiB is direct evidence that the graph sizing pass is expensive in this
case. A later busy-host run measured 2.24 versus 1.03 ms/MiB, preserving the
roughly twofold ratio while shifting both absolute times. It does **not**
prove that increasing the minimum heap is a safe RSS
policy. With no roots, collection takes ~0.006–0.012 ms/MiB of input, so live
graph work dominates the direct collector cost.

**Process and messaging.** The public [`Process::new`](../../crates/vm/src/lib.rs#L401)
is a 352-byte Rust value here, plus boxed 1,024-entry X and FR arrays (8 KiB
each), a 64-word initial heap with an 8,192-word policy minimum, a
persistent-term registration box, and an
`Arc` code reference set. Its isolated create/drop costs 466–485 ns. Spawned
children instead use `with_registers(args.len(), 0)`, whose heap starts with
zero allocated words and a 64-word minimum for later growth. The feature
counter recorded 10,001 constructions totaling 1.15–1.29 ms for 10k linked
spawn/exit cycles, or ~115–130 ns each including a clock read. This is about
4% of the ~2.9 µs cycle. An isolated
zero-word `ProcessHeap` costs 5.9 ns to create/drop versus 33.6 ns for an
eager 64-word block. Spawn therefore already has the lazy-heap property; the
28 ns difference is a policy comparison, not a pending spawn saving. The
brief's 0.01× Elixir `spawn/DOWN` result does not
reproduce in this minimal BEAM kernel: linked spawn/exit is comparable within
shared-host noise. Monitor/`DOWN` is 1.6× slower at 1k but **13× slower at
30k**, a size dependent problem rather than a fixed process-allocation cost.

The cause of the monitor growth is a retained receive-marker key. The OTP
compiler emits `recv_marker_reserve`, `bind`, `use`, and `clear` around this
`spawn_monitor` receive. In the VM, [`Reserve` and `Bind`](../../crates/vm/src/lib.rs#L3358)
insert *two* keys into `ProcessCold.receive_markers`; `Clear` removes only the
bound reference key. Each [`remove_message`](../../crates/vm/src/receive.rs#L39)
then scans every remaining marker to adjust positions. Feature-gated counters
reported `markers=1025` after 1,024 `DOWN` deliveries and `markers=9217`
after 9,216, even though `process_info` reported zero queued messages and
zero active monitors. The exit-reason deque also grew to 9,216 entries; its
source caps it at 16,384. Exit-reason lookup scans were **zero** in the same
counter run, ruling out that earlier suspected explanation for this kernel.
The Rust marker model takes
19,897 ns/op at 10k cycles when it retains the reserved key, versus 41 ns/op
when that key is removed on bind. The integrated correction still requires
OTP differential testing, especially marker reuse and selective receive.
`ARINSAL_STATS=1` on 10k cycles reported `GC=1600 GC_NS=441641` during a
98.67 ms timed region, so recorded GC was below 0.5% of that run.

[`Incoming::push`](../../crates/sched/src/mailbox.rs#L38) uses a reusable
`Box<Node>` holding a `Vec<T>`, a `SeqCst` head CAS, and a receiver reversal
into `VecDeque`. The isolated one-thread push/detach/pop is ~23–26 ns/message.
Two such operations are ~46–52 ns, about 4% of the four-worker bare ping-pong
round trip, with the caveat that concurrent publication and wakeups cost
more. The integrated path also looks up the recipient, copies the envelope,
publishes an inflight state, and wakes or queues the receiver
([VM send](../../crates/vm/src/process.rs#L987),
[scheduler deliver](../../crates/sched/src/lib.rs#L478)). The four-worker
`gen_server:call` is ~9.2× the bare atom ping-pong: OTP's
[`gen:call`](../../ref/otp-29/lib/stdlib/src/gen.erl#L233) adds a monitor,
tagged request/reply, `DOWN` handling, and demonitor to each call. Its
`ARINSAL_STATS` output was `GC=93 GC_NS=51369` for 1,000 calls; recorded GC
is under 0.5% of the 10.57 ms timed region. The exact split across VM BIFs,
message copies, maps, locks, and scheduling remains unmeasured. The cost rises
from ~11.2 µs/call at 1k to ~17.7 µs/call at 10k while ERTS remains near
1 µs. The feature counter confirmed **1,002 retained markers after 1,000
calls** and **10,002 after 10,000 calls**, with zero active monitors. Thus the
same leak contributes to the size dependent `gen_server:call` cost.

**Exceptions, references, timers.** A direct caught throw costs ~3.4 µs.
To separate handler entry from throwing, a second pair runs the same
`try maybe_throw(N) catch ...` BEAM code with a process-dictionary flag:
the nonthrowing branch costs ~559 ns, and the throwing branch ~1,442 ns.
The [compiled BEAM](../../experiments/perf/pf_mem/micro.erl#L62) retains
`try`, `try_end`, and `try_case` around the call; a simpler `try N` control
was eliminated by the Erlang compiler and discarded. The ~883 ns matched
delta includes throw dispatch and any trace construction. The nonthrowing
branch itself is ~48× ERTS, so exception handling must also receive native
execution coverage, not just faster trace construction. Arinsal already uses an
immediate [handler tag](../../crates/vm/src/stacktrace.rs#L20), so replacing
catch setup with a marker would repeat its current design. The likely
expensive path is [`resume`](../../crates/vm/src/exceptions.rs#L389): it
builds a symbolic stacktrace before searching for a handler.
[`stacktrace::build`](../../crates/vm/src/stacktrace.rs#L96) allocates a
`Vec` of frames and materializes tuples, location lists, and strings. The
measured ~883 ns conditional throw-versus-nonthrow delta bounds this path plus
exception dispatch; it is **not** a profiler attribution solely to stacktrace
work. The direct `throw/1` path is slower and needs a separate profile.

`make_ref` performs a relaxed counter increment and constructs a three-word
term ([source](../../crates/vm/src/signals.rs#L958)). The direct identical
atomic-plus-term kernel costs 4.2 ns, versus 414 ns through BEAM, which
implicates VM/BIF execution rather than the atomic or word allocator. A timer
start/cancel pair costs 1.08 µs; the current path additionally takes a runtime
timer-map lock and the scheduler wheel lock, with hash entries and lazily
allocated buckets ([VM](../../crates/vm/src/signals.rs#L1250),
[wheel](../../crates/sched/src/timer.rs#L1)). Their separate ns shares were
not measurable here.

`xctrace list templates` failed while creating its Instruments cache
(`NSCocoaErrorDomain Code=513`), and `sample` could not enumerate processes
(`sysctl: Operation not permitted`). Consequently there are no trustworthy CPU sample percentages for
locks, atomics, `Box`/`Vec`, hash maps, copying, syscalls, or wakeups. The
component timings and source paths above are evidence for local bounds and
mechanisms, not a substitute for a symbolized integrated profile.

## How other runtimes solve the same questions

| Runtime | Source-backed mechanism | Transfer to Arinsal |
|---|---|---|
| Go 1.25.7 | Per-P [`mcache`](https://github.com/golang/go/blob/go1.25.7/src/runtime/mcache.go#L14) obtains size-class slots from [`mspan`/`mallocgc`](https://github.com/golang/go/blob/go1.25.7/src/runtime/malloc.go); compiler [escape analysis](https://github.com/golang/go/blob/go1.25.7/src/cmd/compile/internal/escape/escape.go#L16) keeps nonescaping values off the heap. [`newproc1`](https://github.com/golang/go/blob/go1.25.7/src/runtime/proc.go#L5176) reuses or creates a G with a 2 KiB starting stack that [grows](https://github.com/golang/go/blob/go1.25.7/src/runtime/stack.go#L68); the P/M/G scheduler has local queues and bounded [`runnext`](https://github.com/golang/go/blob/go1.25.7/src/runtime/proc.go#L7055). [`chan.go`](https://github.com/golang/go/blob/go1.25.7/src/runtime/chan.go#L176) copies directly to waiting receivers or into a ring, and the [GC pacer](https://github.com/golang/go/blob/go1.25.7/src/runtime/mgcpacer.go#L371) controls concurrent marking/assists. | Per-worker caches, batched native allocations, compact sleeping processes, and local next-process scheduling. Go's shared global pointer heap does not preserve BEAM process-local ownership by itself. |
| HotSpot / Loom | [TLAB](https://github.com/openjdk/jdk/blob/master/src/hotspot/share/gc/shared/threadLocalAllocBuffer.inline.hpp) is a thread-local top/end allocation path; [G1 young collection](https://github.com/openjdk/jdk/blob/master/src/hotspot/share/gc/g1/g1YoungCollector.cpp) evacuates live objects. [JEP 444](https://openjdk.org/jeps/444) mounts virtual threads on carrier threads and stores suspended continuation state on the heap. | Batch heap checks in native code and pay process stack/continuation storage on demand. JVM object/barrier and thread semantics are different. |
| V8 Orinoco | The [parallel scavenger design](https://v8.dev/blog/orinoco-parallel-scavenger) combines tracing, copying, and pointer updates and balances work across helpers; short-lived objects are cheap because dead objects are not traversed. | Avoid an extra live-graph sizing traversal before the required copy; keep local GC pauses rather than importing a global collector. |
| OCaml 5 | Each domain has a [private minor heap](https://ocaml.org/manual/5.3/parallelism.html); [allocation decrements a pointer and checks a limit](https://ocaml.org/docs/garbage-collector#understanding-allocation). | Worker-local nursery supply and a compiled pointer cursor. |
| GHC | The RTS manages per-capability [nursery blocks](https://github.com/ghc/ghc/blob/master/rts/sm/Storage.c) and [runtime thread records](https://github.com/ghc/ghc/blob/master/rts/Threads.c); [nursery sizing options](https://ghc.gitlab.haskell.org/ghc/doc/users_guide/runtime_control.html) make chunk size an explicit throughput/memory choice. | Reusable chunks and cheap cold process records, while retaining BEAM isolation and reductions. |
| Pony | Actors own heaps ([runtime](https://github.com/ponylang/ponyc/blob/main/src/libponyrt/actor/actor.c)); [ORCA](https://www.ponylang.io/media/papers/orca_gc_and_type_system_co-design_for_actor_languages.pdf) tracks cross-actor ownership; the [message queue](https://github.com/ponylang/ponyc/blob/main/src/libponyrt/actor/messageq.c) publishes through an atomic head. | Immutable-region publication is useful, but Erlang bytecode has no Pony capability proof; ownership must be established dynamically or during allocation. |
| ERTS 17.1 | [`alloc_process`](https://github.com/erlang/otp/blob/OTP-29.1.1/erts/emulator/beam/erl_process.c#L12180) allocates the process record and installs a PID; [`erl_message.c`](https://github.com/erlang/otp/blob/OTP-29.1.1/erts/emulator/beam/erl_message.c#L698) sizes and copies local messages into a receiver heap or fragment; [`erl_gc.c`](https://github.com/erlang/otp/blob/OTP-29.1.1/erts/emulator/beam/erl_gc.c#L1398) performs local minor collection; [`erl_alloc.c`](https://github.com/erlang/otp/blob/OTP-29.1.1/erts/emulator/beam/erl_alloc.c) configures allocator carriers. | Preserve observable process, signal, GC-control and exception semantics; use its measured OTP 29.1.1 behavior as the differential reference. |

These sources describe mechanisms. No cross-runtime ns/op is inferred from a
source file; only the paired kernels and previously measured Go anchors supply
numbers.

## Ranked recommendations and architecture check

1. **Release the reserved receive marker when it is bound.** The unbounded
   map plus full-value scan is measured at 4.2, 9.8, and 31.4 µs per
   monitor/`DOWN` cycle for 1k, 10k, and 30k cycles. Expected opportunity is
   most of the size dependent growth (~6 µs at 10k, ~27 µs at 30k), with
   no promised improvement to the fixed cost. Cost: low code size, medium
   semantic risk; test the reserve/bind/use/clear sequence, failed matches,
   timeouts, nested receives, and OTP 29.1.1 behavior. This is the first
   follow-up for [messaging.md](../arch/messaging.md).
2. **Defer symbolic stacktrace materialization for handled throws.** Expected
   opportunity: 0.3–0.9 µs/throw as a hypothesis from the matched conditional
   delta, with a 3.4 µs direct-throw total cost; actual savings need a
   prototype preserving `catch` stacktrace visibility, `raise/2`, tracing,
   and nested handlers. Cost: high correctness work, moderate implementation.
   The existing immediate handler marker should stay.
3. **Compile complete allocation loops and reduce JIT root traffic.** A local
   cursor saves less than 1 ns from a ~196 ns cons. Roughly 155 ns/cons is in
   other non-GC work on this kernel, but its precise split is unknown. Cost:
   high (native loop coverage, root maps, deoptimization). This strengthens
   [execution.md](../arch/execution.md) and memory M3, rather than recommending
   another per-word allocator.
4. **Eliminate the redundant live-graph sizing pass where capacity is already
   sufficient.** The controlled minor-GC variant saves ~0.7–0.8 ms per MiB
   of live cons. `trees` previously spent only 20–26% of its time in GC, so
   even halving that component predicts roughly 10–13% overall time saving
   on those runs, before interactions. Cost: medium-high; a safe sizing rule
   must bound RSS and honor `+h`, `fullsweep_after`, and max-heap controls.
   This supports [memory.md](../arch/memory.md) M2 with a measured mechanism.
5. **Trace and streamline the remaining monitor/reference/message sequence in
   `gen_server:call`.** First remove marker growth. At 1k calls, the 11.3 µs
   call versus 1.2 µs bare ping-pong leaves
   about 10 µs per call in extra protocol/VM work; do not assign it to a
   particular lock without a profile. First target a 2–5 µs reduction and
   retest both single and multiple workers. Cost: medium-high, especially
   aliases, `DOWN` ordering, and demonitor semantics. A four-slot monitor
   cache removes ~50 ns from one map operation, not the whole 10 µs.
6. **Keep spawned process resources lazy; defer further compaction.** Spawn
   already starts with a zero-word heap and only argument-sized registers.
   The measured constructor takes ~115–130 ns including clock read, roughly
   4% of the linked spawn/exit cycle. The public constructor's ~0.47 µs
   cannot be used as its cost. Even eliminating the measured constructor has
   a small speed ceiling; a compact record's RSS effect remains unmeasured. Cost: high
   integration and compatibility testing. The 4.3 ns compact-record prototype
   is an incomplete model, not an expected speedup.
7. **Specialize reference and timer BIF paths only after an integrated
   profile.** Direct atomic-plus-term creation is 4.2 ns versus 414 ns through
   BEAM; timer start/cancel is 1.08 µs. Potential gain is hundreds of ns per
   operation, with uncertain attribution. Cost: medium. Keep the timer wheel's
   ordering and async option semantics.
8. **Keep mailbox batching for contention, not as the first ping-pong fix.**
   A 23–26 ns one-thread primitive cannot explain a 1.23 µs round trip. Its
   `Vec` and node layout may matter for multi-producer bursts, which this
   survey did not measure. Cost: medium-high due sender ordering and selective
   receive. This refines [messaging.md](../arch/messaging.md): measure the
   integrated wake and monitor paths before replacing the queue again.

[Memory architecture](../arch/memory.md) is confirmed on private heaps,
lazy storage, precise roots, and removal of the GC sizing pass. Its stated
**672-byte** process header is stale in this checkout: `size_of::<Process>()`
is **352 bytes**, excluding owned allocations and the scheduler record.
[Messaging architecture](../arch/messaging.md) is confirmed on local
scheduling and large immutable sharing as future designs, but its statement
that this VM does not depend on `arinsal-sched` is stale here. The current
VM uses the scheduler and can run the ping-pong and `gen_server:call` probes.
The previous 0.01× spawn and 0.11× ping-pong observations describe different
programs or revisions; they are not reproduced by the minimal kernels here.

## Remaining measurements

A symbolized integrated profile is required to apportion locks, atomics,
allocations, copying, syscalls, and wakeups. The macOS profiler services were
unavailable in this sandbox. Four workers did not certify cross-scheduler
placement. The direct GC experiment covers one minor collection and 1 MiB
of cons, not a major/full sweep or a survival curve. Process memory/RSS and
`trees` gate results need quiet five-run measurements after any integration.
The prototypes do not change VM behavior and do not claim OTP equivalence.
