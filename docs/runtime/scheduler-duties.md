# Periodic duties of a scheduler

Between two processes a scheduler has more to do than to pick the next one. It looks whether a timer has expired, whether the run queues have to be balanced or a process moved, whether it should report progress to the other threads or do housekeeping for them, whether the queue has grown enough to wake another scheduler, and whether it is time to poll for I/O.

OTP 29.1.1 looks at all of this at every switch, so nothing is ever late by more than the run of one process. But processes that exchange short messages switch every few hundred nanoseconds, and nearly every look has the same answer as the one before. The duties do not depend on the number of switches: they are due after some amount of executed reductions, or when another thread asks. Arinsal therefore looks at them by the work done.

## What stays the same

The order in which processes and ports run, priorities, time slices, reductions, and all trace and profile messages. Timers have millisecond resolution, and 2,000 reductions take a few microseconds to a few tens of microseconds, so a timeout is not noticeably later.

## When a scheduler looks

A scheduler looks at its duties once per 2,000 reductions. That is half a time slice, or five of the shortest runs, since each run counts as at least 400 reductions here, as in OTP. A process that runs for longer than that is followed by a look at every switch, as in OTP.

The scheduler looks at once, whatever the count, when

- it was asleep or suspended,
- the last look left something to continue, for example more housekeeping or a run queue that still has processes to take over,
- it has started an operation that ends once all threads have made progress, such as moving the messages of a process off its heap after `process_flag(message_queue_data, off_heap)`. Until the operation has ended the scheduler looks at every switch, so its result shows as early as in OTP. Operations that only free memory do not count.

The reductions that decide when to poll for I/O are collected by each scheduler and added to the shared counter at the same moments. The test for waking another scheduler counts the switches since the last one, so it reaches its limit after the same number of switches as in OTP.

Requests that go through the run queue are seen at every switch, as in OTP: suspending a scheduler, binding it to a processor, and work queued for one scheduler. A scheduler without a process to run looks for work elsewhere and goes to sleep as in OTP.

## Measured effect

Ryzen 7 9700X (Zen 5), one scheduler, two processes that send each other a message in turn, per message: 1,799 instructions before, 1,735 after, and one atomic instruction less.

Tests: `memory_returns`, `waits_complete`, `priorities`, `fairness` and `spread` in `crates/vm/tests/process/process_hop_differential.rs` against OTP 29.1.1, and the unit tests in `crates/vm/src/erl_process/sched_duties.rs`.
