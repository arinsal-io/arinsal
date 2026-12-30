# Every order of a few threads

Several pages of this documentation explain how the runtime does without a lock. Such code looks harmless. A thread
leaves a mark, looks at the mark of another thread, and goes to sleep or frees memory because of what it saw. A
mistake in it shows only when two threads meet within a few nanoseconds, perhaps only on one kind of processor. A
test under load may run for hours and miss it.

One could try all the orders instead. But if two threads take ten steps each, there are 184,756 ways to interleave
them, and with three threads 5,550,996,791,340. This page describes how the tests of Arinsal go through the orders
that matter, which parts of the runtime are tested like this, and what such a test does not show. Nothing described
here is in the runtime itself.

## How such code can be tested

| Method | What it runs | What it finds | What it misses |
|---|---|---|---|
| Stress test: many threads, a long time | the real program on a real processor | mistakes that happen often enough | what needs a rare meeting, or another processor |
| Model of the protocol, all states visited | a description written by hand | a wrong rule | differences between the description and the code, weak memory |
| Litmus test, for example with `herd7` | a few instructions of each thread | what a processor or a language allows | everything around these instructions |
| *Stateless model checking*, the subject of this page | the shipped source code, with a few threads | a wrong order of steps in the code, also when a thread sees old values | what needs more threads or a longer run than the test has |

The four complement each other, and Arinsal uses all of them. A model of the kind in the second row accompanies
[thread progress](thread-progress.md), and the litmus tests are in `tools/litmus`.

## An example: a scheduler goes to sleep

A scheduler that finds nothing to do announces that it sleeps, looks once more for housekeeping, and then sleeps. A
thread that has housekeeping for it leaves the work, looks whether the scheduler sleeps, and wakes it if it does.
Each side writes first and then reads what the other has written, so one of them should always see the other:

```mermaid
sequenceDiagram
    participant S as Scheduler
    participant M as Memory
    participant T as Other thread
    S->>M: "I sleep"
    T->>M: work for the scheduler
    S->>M: is there work? sees the old value: no
    T->>M: does it sleep? sees the old value: no
    Note over S: sleeps, and nobody wakes it
```

The picture shows what happens when a barrier is missing. Both writes have been made, but each thread still reads
the old value of the other's word. Processors allow this unless there is a full barrier between the write and the
read. No order of whole steps leads to this end, so it is not enough to interleave the steps. The test also has to
show each read the old values that it could still see.

The package `crates/orders` does both. It is built on [loom](https://github.com/tokio-rs/loom), a library for tests
that runs a small program again and again, each time in another order and with other old values. It does not run
two orders that differ only in steps that have nothing to do with each other, which is called *partial-order
reduction* and makes the large numbers above small enough. When an order fails, the test prints its list of steps.

## What is walked

| Part | Threads | What has to hold |
|---|---|---|
| Thread progress | a leader, one or two threads that are not managed; a leader and a managed thread that wakes up | an object is not released while a thread that delays progress uses it, also when the leader changes the counter of delays meanwhile; a thread that wakes up takes part again, so that progress does not stand still |
| Owner of a NIF resource type | a scheduler that loads a new version of the library, a callback on another thread or scheduler | the callback finds the old or the new owner whole, and its library stays open until it returned |
| Locks of a process | two or three threads that want the same or overlapping locks | one holder at a time, who sees what the last one wrote; nobody sleeps on; no wait flag is left |
| Sleep of a scheduler | a scheduler and a thread with a process, one or two pieces of auxiliary work, or the end of a delay for it; two schedulers with a delayed wakeup or a stop of all schedulers | whatever comes, the scheduler gets up: from its thread event, from the pollset, from the spin before the pollset |

A *managed* thread is one that takes part in thread progress, such as a scheduler.

## The shipped code, not a copy

The usual way to use such a library is to write the algorithm once more with the atomics of the library. Then the
test proves something about the second version, and nobody notices when the first one changes. So the build script
of the package reads the source files of the runtime, and replaces only the names of what a thread can observe or
wait on: atomics, thread-local variables, futex calls and yields. The files themselves know nothing of it. Where a
file is too much of the runtime to be walked as a whole, single functions are taken from it by name.

What these functions call in the rest of the runtime is replaced by small stand-ins, and a few of those repeat the
order of steps of shipped code. The package lists each of them together with the shipped text, and the tests do not
compile when that text changes. Nor do they when a file begins to use an atomic, a spin or a system call by a name
that is not replaced. The error names the file and the text. Only the tests of this package fail then; `cargo
build` goes on.

## Is a test that finds nothing any good?

A walk that finds no mistake may have been looking in the wrong place. So the package has a list of mistakes that
some tests plant into the text of the shipped code: a barrier is left out, a release comes too early, a flag is
cleared too late. Each has to be found. When the place of one changes, the tests do not compile, so none of them
can silently become harmless.

A test without a planted mistake fails when it walked fewer than a hundred orders, because then its threads no
longer meet.

## What is not walked

- **Other sizes.** Two or three threads do one thing each. A mistake that needs a fourth thread, or a second round,
  is not found.
- **Some orders.** Where every order would take too long, a limit is set to the number of times that a thread is
  stopped although it could go on (*preemption bounding*). The tests whose names begin with `finds_` show that the
  limit is high enough for the planted mistakes. The tests name their limits, and the numbers of orders are
  printed.
- **Races on plain memory in general.** Two uses of plain memory at the same time are reported for the objects that
  a test marks: a process in a run queue, what a lock guards, the owner of a resource type. The cells inside the
  shipped structures are not marked.
- **The release of queue elements.** The queue of miscellaneous auxiliary work is the shipped one, but the elements
  that wait there for thread progress stay to the end of an order.
- **What a kernel promises less.** A thread that is woken from a futex sees all that its waker did before. Linux
  does not promise that, and the walk would not show code that needs it.
- **Time.** No timeout expires, no timer is set and no signal interrupts a sleep. A thread that spins is taken to
  let others run.
- **Weak memory in full.** A thread may see old values, but a store never comes before an earlier load of the same
  thread. An atomic shows one of its last seven values. A `compare_exchange_weak` never fails by itself.
- **x86-64 and macOS by themselves.** The walk takes the barriers of the arm64 build and the futexes of Linux on
  every host. On x86-64 a full barrier stands wherever they have one, or a locked instruction does its work. The
  pipes and `kqueue` that macOS sleeps on are not walked.
- **The compiler.** What is walked is the source, not the instructions.

## Summary

- Mistakes in code without locks depend on rare meetings of threads, so a test under load finds them by luck.
- `crates/orders` runs the shipped code of four such parts in the orders that two or three threads can take, with
  the old values that weak memory may show.
- Planted mistakes show that a walk would find something, and the build fails when the shipped text moves away from
  what the tests know.
- Larger numbers of threads, longer runs and the compiler are out of its reach.

## For those who change this code: running it

```
cargo nextest run -p arinsal_orders
```

A test fails with the number of the order and its steps: thread, source line, atomic, operation and value. By hand:

| Variable | Effect |
|---|---|
| `ORDERS_PREEMPTIONS=6` | another limit for every walk |
| `ORDERS_PREEMPTIONS=all` | no limit; some walks then take hours |
| `ORDERS_STEPS=1` | the steps of the planted mistakes, too |
| `ORDERS_LANGUAGE=1` | only what the language guarantees, see below |

`build.rs` replaces the names, `copies.rs` lists the stand-ins that repeat shipped code, `faults.rs` the planted
mistakes, and `src/model.rs` has what stands in for the atomics.

### Where the processors promise more than the language

Two places of the runtime are right on every supported processor, but not by the rules of Rust and C++ alone:

- A thread that waits for a process lock resets its event and looks once more whether it has the lock. When the
  reset wipes out a wakeup, the look has to find the lock handed over.
- A scheduler announces its sleep and then looks for auxiliary work. Whoever leaves such work looks for the
  announcement after it. This is the example above.

The first needs that a store which follows a releasing one in the same place is ordered after it; the second, that
a sequentially consistent read-modify-write is ordered before a load that follows. arm64 and x86-64 guarantee both,
the language neither. The tests in `tools/litmus` named `event_reset` and `scheduler_poke` show it for each kind of
instruction that the compiler may choose, and those that begin with `c11_` show what the language allows.

The walks therefore give both guarantees, and no more than the weakest processor does:

- The compiler makes a call of a small function for each read-modify-write on arm64 Linux, which uses the atomic
  instructions of ARMv8.1 where the processor has them. Without them a sequentially consistent or acquire-release
  read-modify-write comes before a later acquire load, but a relaxed load may overtake it (`scheduler_poke_llsc`,
  `scheduler_poke_llsc-relaxed_load`). A walk shows that: a planted mistake makes the look for auxiliary work a
  relaxed load.
- A store counts as ordered after the one it replaces from the store on, and not only from the next full barrier. A
  barrier for loads in place of that full barrier would look right, but is not (`event_reset-load_fence_only`). A
  walk that comes to such a barrier ends with an error.

`ORDERS_LANGUAGE=1` takes the guarantees away. The tests of the two places then fail, and those of thread progress
and resource types still pass.

### Two gaps in loom that are closed here

loom does not try each order blindly: it looks at each write for the last load before it, and walks the other order
of the two as well.

- When a thread loads an atomic and then changes it by `compare_exchange`, the last load is its own, and the loads
  of other threads before that are forgotten. An order in which the scheduler is woken in the middle of a spin was
  therefore never walked. `src/model.rs` tells loom of those loads by a second atomic for each thread, whose stores
  order nothing.
- Of two full barriers in two threads, loom lets the later one see all that was done before the earlier one, and
  does not look for the other order of the two. A load that lacks its acquire can then look right. Each test
  without a planted mistake is therefore walked a second time, with a store to one common atomic in front of each
  full barrier. This makes many more orders, so the second walk allows a thread to be stopped only twice.

For each of the two a test in `model.rs` fails when the addition is taken out.
