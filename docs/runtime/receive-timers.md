# Timers of `receive ... after`

A `receive` with a timeout sets a timer when it has to wait. When a message arrives first, the timer is cancelled. In a `gen_server:call/2` or in `gen_tcp:send/2` this happens for each call, and the timer practically never fires.

OTP 29.1.1 allocates the timer, links it into the timer wheel, unlinks it and frees it for each such `receive`.

Arinsal leaves the timer in the wheel when the message arrives and marks it as parked. The next `receive` with a timeout of the same process uses it again:

- If the new deadline is not before the slot of the wheel the timer is in, only the deadline is written. The timer is moved to its proper slot when the old one comes up.
- Otherwise the timer is taken out of the wheel and set anew.

Processes move between schedulers, and a timer stays in the wheel of the scheduler the process ran on when it was set. It is parked and used again there, too. Only the process writes the deadline, and only while the timer is parked. When the slot comes up, the scheduler of the wheel first tags the timer, which keeps the process from parking it, and then reads the deadline. A process that wants to leave its `receive` at that moment cancels the timer as in OTP.

## The clock

To know its deadline, OTP 29.1.1 reads the clock when a `receive` begins to wait. When the timeout is not shorter than the one the timer was put into the wheel for, the deadline cannot be before its slot. Nothing needs the exact deadline then until the slot comes up, and mostly the message arrives before that.

In this case Arinsal stores the timeout and leaves the deadline open. The scheduler reads the clock once for all timers left open, at its next round of [periodic duties](scheduler-duties.md), before it goes to sleep, and when it has left 16 timers open. A timer that was parked in the meantime needs no deadline any more. When the slot of a timer with an open deadline comes up on another scheduler, that one sets the deadline from its own clock.

A deadline set this way is later than the one OTP would compute by the time to the next round, at most 2,000 reductions or the rest of the time slice of the process that runs then. It is never earlier.

With a timeout that is shorter, or longer than the timer wheel spans, the clock is read at once.

## Expiry and exit

A parked timer whose slot comes up is freed. The process is not told. When a process exits, its timer is cancelled whether it is parked or not.

## What stays the same

A timeout never fires early. It fires in the same tick of the wheel as in OTP, or in the next one when the deadline was set at a later look at the clock. `process_info/2`, suspending and resuming, hibernation and crash dumps see a parked timer as no timer.

A process that has waited with a timeout keeps the memory of one timer, 88 bytes, until the old deadline passes, the process waits again, or it exits.

## Measured effect

Ryzen 7 9700X (Zen 5), "Before" and "After" differ only in this change. The runs were interleaved, medians are given. The machine was shared with other work, so the instruction counts are more reliable than the cycles.

| Workload | Schedulers | Unit | Before | After |
|---|---:|---|---:|---:|
| TCP proxy | 4 | instructions per transaction | 53,000 | 51,700 |
| TCP proxy, timer code alone | 1 | instructions per transaction | 1,022 | 57 |

A `receive` without a timeout does not change.

Using a timer again that is in the wheel of another scheduler came later. In the TCP proxy on 4 schedulers it saves about 1,000 of 42,600 instructions per transaction: no timer is allocated, handed back to its scheduler and freed there.

Reading the clock once per round came last:

| Workload, 1 scheduler | Unit | Before | After |
|---|---|---:|---:|
| TCP proxy | clock reads per transaction | 3.5 | 1.7 |
| `gen_server:call/2` in a loop | instructions per call | 6,322 | 6,266 |
| `gen_server:call/2` in a loop | cycles per call | 1,985 | 1,915 |

Tests: `crates/vm/tests/process/receive_timer_park_differential.rs` against OTP 29.1.1.
