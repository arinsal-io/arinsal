# Waking a process next to its waker

Take two processes that send each other a message in turn. Only one of them ever has something to do, so a second
core cannot make them faster. It can make them slower, though. In a test with 64 such pairs on four schedulers,
8.7 million messages per second went through when each process was woken on the scheduler where it ran last, and
18.5 million when it could be woken on the scheduler of its partner. The processes did exactly the same in
both cases. Only the place where they ran was different.

This page explains how a runtime decides where a woken process runs, why the usual answer is good for one kind of
program and bad for another, and by which rules Arinsal chooses.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Run queue of a woken process | its *home*: the scheduler where it ran last | the home or the scheduler of the waker, chosen at each wake (*wake affinity*) |
| Information used | none | length of the last run, whether the home is idle, whether the waker has more messages, length of both queues |
| Work for the choice | O(1), one read | O(1), a few reads; 0.4 % of the instructions of a `gen_server:call/2` |
| What moves processes later | migration between run queues, and work stealing | the same |
| Memory for each process | | one byte, in a gap of the process structure |
| Socket input | the port has a home of its own | the port follows the process that uses it |
| 64 pairs that ping each other, 4 schedulers | | 0.217 µs of CPU time per message, 0.430 without the choice |
| Cost | | when the machine has more runnable threads than cores, a process can be overtaken by others for longer |

## Why processes stay at home

Every scheduler of the BEAM has its own run queue. When a message wakes a process, OTP puts the process into the
queue of the scheduler on which it ran last. This is sensible: the heap of the process may still be in the cache of
that core, and the schedulers do not have to agree on anything. When the load is uneven, two mechanisms correct it.
A regular balancing computes how many processes should move from one queue to another, and a scheduler without work
steals from one that has too much.

Now look at our pair. At some moment one of the two was waiting in a queue while another scheduler was idle, and was
stolen. That was a good decision at that moment. But from then on the two live on different schedulers, and nothing
brings them back together. Neither queue is ever long, so there is nothing to balance.

Each message now crosses between two cores. The message itself, the process structure, the heap where the message is
copied to and the lock of the run queue all have to travel from one cache to the other. Often the other scheduler has
gone to sleep in the meantime and has to be woken by the operating system. All this is more than half of the CPU time
of the ping.

## Two caches

The question behind this is which cache matters more. The heap of the woken process is in the cache of its home. The
message, and everything the sender has just touched, is in the cache of the sender. For a process that computes for
a long time, the home is the better place. For one that looks at a small message, sends an answer and waits again,
the message is nearly all there is.

One could always choose the waker. Go does this: a goroutine that becomes ready goes to the processor that made it
ready, and even into a special place in front of its queue. A chain of goroutines that wake each other then gathers
on one core by itself. The weakness of the rule shows with a process that wakes many others, such as one that hands
out jobs. It collects all of them on its own core, and the other cores stand idle until they have stolen their
share.

Linux has the same problem with threads, and solves it with a compromise called *wake affinity*: the waker's core is
considered, but only if a look at the load of both sides speaks for it. Arinsal follows this idea with rules that
fit Erlang processes.

## The rules

They apply when a normal scheduler wakes a process whose home is another scheduler. The first line that matches
decides:

| Condition | Run queue |
|---|---|
| the process is bound to a scheduler | home |
| the scheduler of the waker is being suspended or taken out of use | home |
| the home scheduler has no work | home; it starts the process at once |
| the last run of the process was short, under 14 reductions | the waker's |
| the waker has more messages in its queue and keeps running | home |
| the waker's queue is shorter than the home queue | the waker's |
| otherwise | home |

An idle home comes first, because two cores are better than one when both would otherwise have to wait for something.
The rest is best seen with three kinds of programs.

**A small server.** It takes a message and answers it or stores it, which is less work than moving the message and
the process to another core and back. This is the rule of the short run. A run lasts from the wake to the next wait,
and its reductions are kept in one byte of the process. A run that used up a whole time slice or visited a dirty
scheduler counts as long, no matter how short its last part was. We cannot know how long the next run will be, but
for most processes it is like the last one.

**A client of `gen_server:call/2`.** It uses more than 14 reductions between two waits, so the length of its run does
not decide. If the server that wakes it has more requests in its queue, the server goes on running, and the client
would have to wait behind it. It goes home. If the server is about to wait, the shorter queue wins.

**A process that hands out jobs.** It wakes one worker after the other. The first one may go to its own queue. After
that this queue is no longer the shorter one, and the rest spread over their homes, as in OTP.

The choice only says where the process starts. After that everything is as in OTP: the balancing, the evacuation of
schedulers that go out of use, work stealing, and the wake-up of further schedulers apply to the chosen queue as they
would to the home queue. With the option `+sub true`, which spreads the load over all schedulers, one more rule is
needed to keep the balancing from separating a pair again. It is described under
[Processes that take turns](sleeping-schedulers.md#processes-that-take-turns).

Go's place in front of the queue is not part of this. For pairs and proxies it has no advantage over the end of a
short queue. A busy server gets slower with it, because the server is run again after every single
request and handles fewer messages each time.

## Sockets follow their process

A port, for example a TCP socket, also has a home scheduler, where its input is handled. If that is another scheduler
than that of the process that reads from the socket, every packet makes the same journey as our ping. So ports
follow the process that drives them:

- When a process calls the driver directly, as `gen_tcp:send/2` normally does (see
  [Immediate port calls](immediate-port-calls.md)), the port takes over the scheduler of that process, unless
  the port is waiting in a queue or running. The input of the socket then runs, and sends its messages, where the
  process runs.
- When a process schedules a signal to a port, the port goes to the scheduler of the process, unless the port's
  scheduler has no work or the process keeps running.

## On an overloaded machine

The gain depends on free cores, and there is a price when they are missing. In OTP a chain of processes that wake
each other waits in the queue of its home, together with all others that are queued there. In Arinsal the chain may
go on in the queue of its waker. Normally this does not matter, since the home scheduler works through its own queue
in the meantime. But if the operating system lets the thread of the home scheduler wait for a core, the processes
there wait too, and the chain passes them by.

In a test of a web server on two busy cores, up to 77 freshly started processes ran only after the process they
wanted to call had stopped, against up to 4 in OTP. Erlang does not define an order between different processes, so
a program must be prepared for both. A scheduler that has a core of its own takes its queue in turn as before.

The time can also vary more. With about 50 runnable threads on 16 hardware threads, a process that sends to 1,000
others in turn gave no stable result: four sets of interleaved runs took 0.74, 0.95, 1.22 and 1.29 times as long as
without the rules. The time without them varied widely between the sets as well, and we do not know the cause.

## What a program can notice

The order of messages and signals, reductions, time slices and trace events are those of OTP. Bound schedulers
(`+sbt`), processes bound to a scheduler, schedulers taken offline and blocked multi-scheduling keep their meaning.
Wakes that do not come from a normal scheduler, but from a poll thread, a dirty scheduler or another thread, use
the home queue.

What differs are things that OTP does not specify: the numbers that `erlang:system_info(scheduler_id)` returns and
that trace messages with the flag `scheduler_id` carry, the length of each run queue, and `scheduler_wall_time`.

## Measurements

AMD Ryzen 7 9700X (x86-64), nodes started with `+S N` and at least N cores, medians of interleaved runs. "Home" is
Arinsal without this change. The machine had free cores (load 5 to 12 on 16 hardware threads), and two runs of the
same binary differed by up to 5 %.

| Load | Schedulers | Unit | Home | Now |
|---|---:|---|---:|---:|
| 64 pairs that ping each other | 4 | CPU per message, µs | 0.430 | 0.217 |
| | 4 | messages per second | 8.7 M | 18.5 M |
| | 8 | CPU per message, µs | 0.485 | 0.265 |
| one small server, many clients | 4 | CPU per message, µs | 0.538 | 0.300 |
| | 4 | messages per second | 5.6 M | 9.0 M |
| | 8 | CPU per message, µs | 0.725 | 0.347 |
| TCP proxy | 4 | CPU per transaction, µs | 12.8 | 12.0 |
| | 4 | transactions per second | 302 k | 332 k |
| one process sends to 1,000 others in turn | 4 | total, ms | 323 | 184 |
| jobs handed to a pool of workers | 4 | total, ms | 211 | 208 |
| bursts of short-lived work | 4 | total, ms | 113 | 115 |

The last two rows are as important as the first ones. They show loads that gain nothing from staying together, and
they do not lose either. With one scheduler there is nothing to choose, and nothing changes. Parallel
`gen_server:call/2` takes the same time as before.

## Summary

- A woken process can run where its heap is in the cache, or where its message is. For short runs the message matters
  more.
- OTP always chooses the first, Go always the second. The first separates processes that talk to each other, the
  second crowds processes that should spread.
- Arinsal chooses at each wake, by the length of the last run and the state of the two queues.
- Ports follow the process that uses them, so that socket input arrives where it is needed.
- When cores are missing, processes at home can be overtaken by a chain that stays with its waker.

## For those who change this code: hints and tests

The state and the length of another scheduler's queue, and the length of the last run, are read without a lock. The
values may be a moment old, which can only lead to the less good queue. The process is then queued under the lock of
the queue it goes to, exactly as in OTP, so a wake-up cannot be lost. Whether the home is idle is asked in two steps:
first a counter of empty queues, which rarely changes while all schedulers have work, and only then the flags of the
home queue. So the common case does not touch the cache line of another scheduler's queue.

The length of a run is written before the process gives up its running state, because after that another scheduler
may wake it.

The tests are in `crates/vm/tests/process/wake_affinity.rs`, one for each rule: a short run follows the waker, a
long one joins the shorter queue, a run of several slices is long, an idle home and a binding win, a waker with more
messages does not attract, socket input runs where its process runs, a burst spreads over the schedulers, and chains
go on while schedulers are taken offline and online.
