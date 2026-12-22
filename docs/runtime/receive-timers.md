# Timers of `receive ... after`

A `receive` with a timeout sets a timer when it has to wait. When a message arrives first, the timer is cancelled. In a `gen_server:call/2` or in `gen_tcp:send/2` this happens for each call, and the timer practically never fires.

OTP 29.1.1 allocates the timer, links it into the timer wheel, unlinks it and frees it for each such `receive`.

Arinsal leaves the timer in the wheel when the message arrives and marks it as parked. The next `receive` with a timeout of the same process uses it again:

- If the new deadline is not before the slot of the wheel the timer is in, only the deadline is written. The timer is moved to its proper slot when the old one comes up.
- Otherwise the timer is taken out of the wheel and set anew.

Processes move between schedulers, and a timer stays in the wheel of the scheduler the process ran on when it was set. It is parked and used again there, too. Only the process writes the deadline, and only while the timer is parked. When the slot comes up, the scheduler of the wheel first tags the timer, which keeps the process from parking it, and then reads the deadline. A process that wants to leave its `receive` at that moment cancels the timer as in OTP.

A parked timer whose slot comes up is freed. The process is not told. When a process exits, its timer is cancelled whether it is parked or not.

## What stays the same

A timeout never fires early, and it fires in the same tick of the wheel as before. `process_info/2`, suspending and resuming, hibernation and crash dumps see a parked timer as no timer.

A process that has waited with a timeout keeps the memory of one timer, 80 bytes, until the old deadline passes, the process waits again, or it exits.

## Measured effect

Ryzen 7 9700X (Zen 5), "Before" and "After" differ only in this change. The runs were interleaved, medians are given. The machine was shared with other work, so the instruction counts are more reliable than the cycles.

| Workload | Schedulers | Unit | Before | After |
|---|---:|---|---:|---:|
| TCP proxy | 4 | instructions per transaction | 53,000 | 51,700 |
| TCP proxy, timer code alone | 1 | instructions per transaction | 1,022 | 57 |

A `receive` without a timeout does not change.

Using a timer again that is in the wheel of another scheduler came later. In the TCP proxy on 4 schedulers it saves about 1,000 of 42,600 instructions per transaction: no timer is allocated, handed back to its scheduler and freed there.

Tests: `crates/vm/tests/process/receive_timer_park_differential.rs` against OTP 29.1.1.
