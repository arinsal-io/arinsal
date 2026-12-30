# Giving memory back in batches

One process builds a message, another one on a second scheduler reads it and forgets it. The memory of the message
belongs to the allocator of the first scheduler, but it is freed on the second. So the block has to go home. The
second scheduler puts it into a queue of the first one, and the first returns it to its allocator when it finds the
time.

When is that? In a TCP proxy, a transaction makes a scheduler switch processes about seven times. OTP 29.1.1 found
such housekeeping at every one of these switches, seven of seven, and nearly always it was something tiny: one
block to free, or one step to ask for progress. Nobody was waiting for any of it.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Housekeeping that only frees memory | at every switch of processes | *batching*: once per time slice, 4,000 reductions, for all that has come together |
| A scheduler without processes to run | does all of it before it sleeps | the same |
| Housekeeping that somebody waits for | at every switch | at the next look at the [periodic duties](scheduler-duties.md), at most 2,000 reductions later; everything else is then done with it |
| Data structures | a lock-free queue of freed blocks for each allocator of a scheduler, and one word of flags that says which kinds of work there are | the same, and one number: when the next batch is due |
| Passes per transaction of a TCP proxy | | 1.2, and 7.1 before this change |
| Cost | | freed memory is held for up to one time slice longer |

## Small deliveries

Freed blocks of other schedulers are only one kind of this work. The memory of a table row or of a process that
others may still be reading can be freed when all threads have [made progress](thread-progress.md). A timer that
was cancelled on another scheduler has to be taken out of the wheel. Unused blocks of a fixed size and unused pages
have to be given back. A request for the housekeeping of another scheduler may have been put off, and has to be
sent.

OTP does nearly all of these things as early as it can; only the requests to other schedulers wait there too, for
2,000 reductions. That is a good default. Memory is reused soon, the queues stay short, and there is no rule that
could be wrong. A pass over the housekeeping has a fixed price, though. The scheduler releases its run queue,
clears the flags of the work with atomic instructions, reads the queues that other schedulers write to, and takes
its run queue again. If it finds a hundred blocks, this price is divided by a hundred. If it finds one, the price
is paid for one block.

It is the difference between carrying every letter to the post office at once and going there once a day. Network
cards do the same when packets come quickly: they do not interrupt the processor for each one, but collect a few.

## Who is waiting?

Letters may wait only when nobody needs an early answer. So the work is divided by this question:

| Work | When |
|---|---|
| blocks freed by other schedulers, memory that waits for thread progress, cancelled timers, unused blocks of a fixed size, unused pages, delayed requests to other schedulers | after one time slice, or as soon as the scheduler has no process to run |
| everything else: operations that wait until all schedulers have made progress, requests from other schedulers, code loading, allocator information, work for ports and signals, system tasks | at the next look of the scheduler at its duties |

If there is work of the second kind, a pass is made anyway. Its price is paid, so everything is done in it. If a
pass ends with work left that could go on at once, the next switch continues.

The time slice is counted in reductions, like the duties, and a run counts as at least 400 of them. Processes with
very short runs therefore cause a batch at every tenth switch.

What about a scheduler that has nothing else to do? It should not sit on memory that another one could use. So
before it goes to sleep it does everything that is there, as in OTP. An idle node holds back nothing.

## Two more steps that need not be taken

The same thought, not to do at once what will happen soon by itself, saves something at another place. When a
process makes another one runnable, it puts it into a run queue and signals the scheduler of this queue, which may
be asleep. Often it is the very scheduler on which the process is running. This one is certainly awake, and it
looks at its queue as soon as the process stops. In OTP it gets the signal all the same, which costs two atomic
instructions. Arinsal leaves it out. Other schedulers are woken as in OTP.

The other step belongs to the balancing of the run queues. The balancing can tell a scheduler to take over
processes from another queue whenever its own is shorter than one limit and the other longer than a second one. To
compare the lengths takes no lock. To move a process takes the lock of the other queue, and the scheduler has to
give up its own before that, so that two of them never wait for each other. OTP gives it up before the comparison,
and Arinsal only when there is something to take. In the TCP proxy this was 3.1 releases of the own queue per
transaction, and now it is none.

## What a program can notice

The order in which processes run, priorities, time slices, the migration and stealing of work, reductions, and all
trace and profile messages are those of OTP.

A busy scheduler holds freed memory for up to one time slice longer, which is normally well below a millisecond.
Native code that runs for a long time counts few reductions, so beside such code it can take
[longer](scheduler-duties.md#what-the-longer-distance-changes).

The TCP proxy was counted on an AMD Ryzen 7 9700X (x86-64) with four schedulers.

## Summary

- Blocks that were freed on another scheduler have to go home, and other memory has to wait for the other threads.
  Nobody waits for this work.
- A pass over the housekeeping has a fixed price. Arinsal makes one pass per time slice instead of one per switch.
- Work that somebody waits for is not put off for the batch, and takes the rest along.
- A scheduler that runs out of processes does everything before it sleeps.

## For those who change this code: the tests

`memory_returns`, `waits_complete`, `priorities`, `fairness` and `spread` in
`crates/vm/tests/process/process_hop_differential.rs` compare with OTP 29.1.1 while all schedulers are busy. A new
kind of housekeeping is handled at the next look at the duties. Only a kind that frees memory, and for which no
process waits, may be added to the batched ones.
