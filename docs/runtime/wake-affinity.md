# Waking a process next to its waker

Every process has a home scheduler. When a message wakes a process, OTP 29.1.1 puts it in the run queue of its home, whose core may still have its heap in the cache. Load balancing and work stealing change the home when the load is uneven.

The message and the process that sent it are in the cache of another core, though. Arinsal therefore chooses at each wake between two queues: that of the home, and that of the scheduler that sends the message. Everything after this choice is done as in OTP. The same holds for ports.

## Why

Two processes that talk to each other often end up on different schedulers: one of them was stolen once, and nothing brings it back. From then on every message crosses cores. The message, the process structure, the heap and the run queue lock move from cache to cache, and the target scheduler often has to be woken from sleep. In a ping between two such processes this is more than half of the CPU time.

Go puts a goroutine that becomes ready on the processor that made it ready, so such a chain gathers on one core. Always doing this has a price as well: a process that wakes many others collects all of them on its own core while the other cores run dry. The rules below keep the first effect and avoid the second.

## What stays the same

- Run queues, their order and priorities, and the locks that protect them.
- Migration, evacuation, compaction of load, stealing and the wakeup of further schedulers. They apply to the chosen queue as they apply to the home queue in OTP.
- Bound schedulers (`+sbt`), processes bound to a scheduler, schedulers taken offline, and blocked multi-scheduling.
- Wakes that do not come from a normal scheduler: poll threads, dirty schedulers, and other threads use the home queue.
- Message and signal order, reductions, time slices and trace events.

## Observable differences

A process that waits in the queue of its waker can be overtaken by processes on other schedulers, see [On an overloaded machine](#on-an-overloaded-machine).

The scheduler ids that `erlang:system_info(scheduler_id)` returns and that trace messages with the `scheduler_id` flag carry, the length of each run queue, and `scheduler_wall_time` differ from OTP, which does not specify them.

## The rules

The rules apply when a normal scheduler wakes a process whose home is another scheduler. The first line that matches decides.

| Condition | Run queue |
|---|---|
| the process is bound to a scheduler | home |
| the waker's scheduler is being suspended or taken out of use | home |
| the home scheduler has no work | home, it starts the process at once |
| the last run of the process was short, under 14 reductions | the waker's |
| the waker has more messages in its queue and keeps running | home |
| the waker's queue is shorter than the home queue | the waker's |
| otherwise | home |

A run lasts from a wake to the next wait. A run that used up a time slice, or that visited a dirty scheduler, counts as long.

The short run rule serves small servers: a process that takes a message and answers or stores it. Moving it to another core costs more than the work it does. A `gen_server:call/2` client uses more than 14 reductions between two waits, so the other rules place it.

With `+sub true` the balancing may still move the process on. It does not when the process will run next on the scheduler of its waker, see [Processes that take turns](sleeping-schedulers.md#processes-that-take-turns).

The queue length rule serves processes that hand out work. The first wake may go to the waker's queue. After that this queue is no longer the shorter one, and the rest spread as in OTP.

Ports follow the process that drives them:

- When a process calls the driver directly, as `gen_tcp:send/2` normally does, the port takes over the scheduler of that process, unless the port is queued or running. Socket input then runs, and sends its messages, where the process runs.
- When a process schedules a signal to a port, the port goes to the scheduler of the process unless the port's scheduler has no work or the process keeps running.

A choice may rest on values that are a moment old, because the length of another scheduler's queue is read without its lock. This can only pick the less good queue. The process is queued under the lock of the queue it goes to, so a wakeup cannot be lost.

There is no slot that lets a woken process run before the queue, as Go has. It was tried and brought nothing for pairs and proxies, and it made a busy server slower, because the server then handles fewer messages each time it runs.

## Measured effect

Ryzen 7 9700X (Zen 5), nodes started with `+S N` and at least N cores. "Before" and "After" differ only in this change. Runs were interleaved, medians are given, and the machine had free cores (load 5 to 12 on 16 hardware threads). Two runs of the same binary differed by up to 5 %.

| Benchmark | Schedulers | Unit | Before | After |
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

With one scheduler nothing changes. Parallel `gen_server:call/2` takes the same time as before. The choice at each wake adds 0.4 % to the instructions of one call.

## On an overloaded machine

The gain needs free cores. With about 50 runnable threads on 16 hardware threads, the benchmark that sends to 1,000 processes in turn gave no stable result: four sets of interleaved runs took 0.74, 0.95, 1.22 and 1.29 times as long as before. The time without this change also varied widely between the sets. Its cause was not examined further.

Processes can also be overtaken there. In OTP a chain of processes that wake each other waits in the queue of its home, together with the processes that are queued there. In Arinsal the chain may go on in the queue of its waker, while the operating system lets the thread of the home scheduler wait for a core. In a test of a web server on two busy cores, up to 77 freshly started processes ran only after the process they wanted to call had stopped, against up to 4 in OTP. Erlang does not define an order between different processes, and a scheduler with a core of its own takes its queue in turn as before.
