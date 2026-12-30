# Periodic duties of a scheduler

A process that receives a small message, sends an answer and waits again runs for a few hundred nanoseconds. Then
its scheduler picks the next process. But before it does so, it asks itself a list of questions. Has a timer
expired? Do the run queues have to be balanced? Is there a process to take over from another scheduler? Do the
other threads wait for a report from this one? Is there housekeeping? Has the queue become so long that another
scheduler should wake up? Is it time to look for input on the sockets?

Nearly always every answer is no, and it is the same no as a few hundred nanoseconds earlier. This page explains
when such a question is worth asking, and what happens to those who wait for a yes.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| When a scheduler looks at its duties | *polling* at every switch of processes | polling by work done: once per 2,000 reductions, the unit in which the duties are due |
| Exceptions | | at once after a sleep, when something was left over, when a thread wants all schedulers to stop, and while an operation of this scheduler waits for the others |
| Work per switch | about seven questions, among them reads of words that other schedulers write | one comparison of two numbers and one read of a word that hardly ever changes |
| Counter for the I/O poll | shared by all schedulers, an atomic addition at every switch | the same counter, one addition for each look |
| State | | four numbers per scheduler |
| Two processes that answer each other, per message | | 1,735 instructions, and 1,799 before this change |
| Cost | | beside native code that runs for milliseconds, other threads wait longer for this scheduler |

## Why OTP asks at every switch

A switch is the natural place for such questions. No process is running, no heap is in use, and the scheduler holds
its run queue anyway. To ask at every switch is also the simplest rule that is never wrong by much: whatever is due
is at most one run late, and a run ends after 4,000 reductions at the latest. For processes that use their whole
time slice, a few questions per slice cost nothing worth mentioning.

The rule becomes expensive when the runs are short. If two processes send each other a message in turn, a run uses
a handful of reductions, and the questions are asked hundreds of times during the work of one time slice. Some of
them read memory that other schedulers write, so the answer may first have to travel from another core.

## By work, not by switches

Let us look at when the duties are really due:

| Duty | Due |
|---|---|
| Read the clock and start the timers that have expired | after 4,000 reductions |
| Balance the run queues | after about 4 million reductions |
| Look for input on the sockets | after 8,000 reductions of all schedulers together |
| Wake another scheduler | when the queue has been long for a certain amount of work |
| Report progress, do housekeeping, take over processes | when another thread has asked for it |

None of these lines mentions a switch. OTP counts reductions here as well, only the comparison is made at every
switch. So we can make the comparison less often and lose little. Arinsal counts the reductions since the last look
and looks again after 2,000 of them, which is half a time slice.

A run counts as at least 400 reductions in this account, as in OTP, because a switch is work too. Our two processes
with their short runs therefore cause a look at every fifth switch. A process that uses 2,000 reductions or more in
a run is followed by a look each time, exactly as in OTP. The scheduler saves the work where it was wasted, and
nowhere else.

The time that this adds is small. 2,000 reductions take a few microseconds to a few tens of microseconds, and
timers have a resolution of a millisecond. In OTP, too, a busy scheduler reads the clock only once per 4,000
reductions, so a timeout is not noticeably later.

## Who cannot wait

Reductions measure Erlang code. Some events have nothing to do with the amount of work, so a few things make the
scheduler look at once, whatever the count.

**It was asleep or suspended.** The count says nothing about the time that has passed.

**The last look was not finished.** Housekeeping is done in portions, and processes are taken over from another
queue one by one. If something is left, the next switch goes on with it.

**A thread wants all schedulers to stop.** This is needed to [change running code](code-changes.md), to load a
module over a traced one, or for a crash dump. The thread that asks can do nothing until the last scheduler has
stopped. So it announces its wish in one global word, which every scheduler reads at every switch, and as long as
the wish stands, each switch is followed by a look. Only such a stop writes the word. All cores can therefore keep
it in their caches, and the read costs a load and a branch.

**An operation of its own waits for the others.** `process_flag(message_queue_data, off_heap)` is an example. It
moves the messages of a process off its heap, but only after every scheduler has [made
progress](thread-progress.md). As long as such an operation is open, its scheduler looks at every switch, so the
result shows as early as in OTP. Operations that only free memory do not count, since nobody waits for them.

Another group of requests was never a question of looking. Suspending a scheduler, binding it to a processor and
work that is queued for one scheduler are all announced in the run queue, which the scheduler reads at every
switch, in both runtimes. And a scheduler that has no process to run looks for work elsewhere and goes to sleep as
in OTP.

## What the longer distance changes

Two of the duties need the switches that were skipped. The test for waking another scheduler adds a fixed amount
for each switch, so here it is told how many switches have passed since the last look. It reaches its limit after
the same number of them as in OTP. The reductions that decide when to look for input are collected by each
scheduler and added to the shared counter at the look. This turns one atomic instruction per switch into one per
look.

There is a price, and native code pays it. A native function or a BIF that runs for a long time counts few
reductions. A scheduler that runs such processes looks after five of their runs, where OTP looks after each. Take
one of four schedulers with a native function of 15 ms in a loop:

| What the caller on another scheduler waits for | OTP 29.1.1 | Arinsal |
|---|---:|---:|
| loading a module over a traced one, which stops all schedulers | 14.1 ms | 13.9 ms |
| switching a breakpoint on and off | 482 ms | 1,220 ms |
| loading a module | 121 ms | 286 ms |

The first row is a stop, and the global word does its work: without it the same load takes 59.3 ms. The other two
wait for progress or for housekeeping of the busy scheduler, and take more than twice as long. Only the caller
waits. Native functions are meant to return within a millisecond, and beside such code the difference is not seen.

The housekeeping that frees memory is put off even longer, up to a whole time slice. See [Giving memory back in
batches](batched-aux-work.md).

## What a program can notice

The order in which processes and ports run, priorities, time slices, reductions, and all trace and profile messages
are those of OTP.

On an AMD Ryzen 7 9700X (x86-64) with one scheduler, two processes that send each other a message in turn need
1,735 instructions per message, 1,799 before this change, and one atomic instruction less.

## Summary

- The duties of a scheduler are due after some amount of work, or when another thread asks. They do not depend on
  the number of switches.
- Arinsal looks at them once per 2,000 reductions. For long runs this is every switch, for the shortest runs every
  fifth.
- A stop of all schedulers and an operation that waits for progress are seen at every switch.
- Beside native functions that run for many milliseconds, threads that wait for this scheduler wait longer than in
  OTP.

## Bound schedulers when the processors of the node change

One of the requests that come through the run queue has a difference of its own. With `+sbt` each scheduler is
bound to one processor. The set of processors that a node may use can change while it runs, by `docker update
--cpuset-cpus`, a resized pod or `taskset`. Suppose a node with four bound schedulers runs on processors 4 to 7,
and is moved to processors 0 to 3.

The runtime does not see this by itself. It keeps the set that it read last, and reads it again when
`erlang:system_info(update_cpu_info)` is called. If the set is a different one, the schedulers are then bound to
the new processors, in OTP and here. The difference is in the time between the move and this call. Linux has
already put the threads on the new processors, and it refuses to bind or to unbind a thread with a set that
contains none of them.

OTP 29.1.1 has to unbind a scheduler when the CPU topology or the bind type is changed, and when the scheduler is
suspended. It does so by giving the thread the set that it knows, 4 to 7, which Linux now refuses. The scheduler
then keeps the number of a processor that it is not bound to, and `scheduler_bindings` shows this number. If the
topology in use does not contain it any more, the node stops, with `Logical cpu id 5 not found` or, when there is
no topology at all, with a division by zero. A thread that a bound scheduler creates in this state, for example
from a native function, keeps the binding of the scheduler.

Arinsal unbinds such a thread with a larger set: the processors that the process has at this moment together with
those it had at the last update. Linux accepts it and gives the thread those of them that the cpuset contains. So
the thread never gets a processor that `taskset` kept from the process. `scheduler_bindings` shows `unbound`, which
is the truth. OTP logs `failed to unbind` when the topology or the bind type is changed; here nothing has failed
and nothing is logged. A failed *binding* is logged in both. A scheduler that was not bound is left as it is, as in
OTP. If its binding fails in this state, it stays unbound until an update finds the set changed, or the topology or
the bind type is set again.

The stored set and the processor counts do not change by this, so the next `update_cpu_info` gives the same answer
as in OTP. It is `unchanged` when the node has got its former processors back. In OTP, Linux has restored the old
bindings by then. Arinsal binds the schedulers that it has unbound in that state again during this call, and not
before.

So call `update_cpu_info` after every change of the processors. Nothing else makes the runtime use new ones.

## For those who change this code: the tests

`memory_returns`, `waits_complete`, `priorities`, `fairness`, `spread` and `stops_soon` in
`crates/vm/tests/process/process_hop_differential.rs` compare with OTP 29.1.1. `stops_soon` lets a process sleep in
native code for 100 ms at a time, and counts how many of its runs pass before a stop is complete. The account of
the reductions has unit tests in `crates/vm/src/erl_process/sched_duties.rs`.

The changes of the processors are tested by `crates/erl_main/tests/cpu_mask/moves.rs`, with fixed and random orders
of these operations against OTP 29.1.1 in a container whose cpuset moves. When Docker is missing, only the variant
with `taskset` runs.
