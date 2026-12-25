# Giving memory back in batches

Each scheduler has housekeeping to do besides running processes. A block that was allocated on scheduler A and freed on scheduler B is put on a list for A, and A returns it to its allocator. Other tasks of this kind are memory that may only be freed once all threads have made progress, and timers that another scheduler cancelled.

OTP 29.1.1 looks at this work every time a scheduler picks the next process, so memory goes back as early as possible. Where processes exchange short messages that is every few hundred nanoseconds, and nearly every time there is something small to do: one block to free, one step to ask for progress. In a TCP proxy it happened at 7 of 7 switches per transaction.

Nobody waits for this work, and it costs less when more of it is done at once. Arinsal does it once per time slice, after 4,000 reductions, and as soon as the scheduler has no process to run. Work that somebody waits for is done earlier.

## What stays the same

The order in which processes run, priorities, time slices, migration and stealing of work, reductions, and all trace and profile messages.

## What waits, and what does not

| Work | When |
|---|---|
| blocks freed by other schedulers, memory waiting for thread progress, cancelled timers, delayed wakeups of other schedulers' housekeeping | after one time slice, or as soon as the scheduler has no process to run |
| everything else: operations that wait until all schedulers have made progress, requests from other schedulers, code loading barriers, allocator information, port and signal work, system tasks | at the next look of the scheduler at its [periodic duties](scheduler-duties.md), at most 2,000 reductions later |

- If work of the second kind is there, everything is handled at that moment.
- If a pass leaves work that could continue at once, the next switch goes on with it.
- A scheduler that runs out of processes handles everything before it goes to sleep, so an idle node holds back nothing.

A busy scheduler holds the memory up to one time slice longer, which is below a millisecond.

## Waking and looking for work

Two more steps of a switch depend on what the scheduler knows already:

- A process that makes another one runnable in its own scheduler's run queue does not signal that scheduler. It is running, and looks at its queue when the process stops. Other schedulers are still woken as in OTP when the queue grows.
- A scheduler that looks for work to take over from another one keeps its own run queue locked until it has found that there is some.

## Measured effect

Ryzen 7 9700X (Zen 5), "Before" and "After" differ only in this change. The runs were interleaved, medians are given. The machine was shared with other work, so the instruction counts are more reliable than the cycles.

| TCP proxy, 4 schedulers, per transaction | Before | After |
|---|---:|---:|
| passes over the housekeeping | 7.1 | 1.2 |
| releases of the own run queue to look for work elsewhere | 3.1 | 0 |

A transaction switches processes about 7 times.

Tests: `memory_returns`, `waits_complete`, `priorities`, `fairness` and `spread` in `crates/vm/tests/process/process_hop_differential.rs` against OTP 29.1.1.
