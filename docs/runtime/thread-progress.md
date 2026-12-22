# Thread progress on demand

Some memory may only be freed when no other thread can still be reading it. The schedulers prove that with a shared counter: each one confirms the current value now and then, and one of them, the leader, moves the counter on when all have confirmed. A thread that wants to free such memory waits until the counter has advanced twice.

In OTP 29.1.1 the counter always moves. The leader checks all other schedulers at each switch of processes, and each step makes every scheduler confirm again. The cache lines of the counter and of the confirmations travel between the cores all the time, even if nobody waits for progress.

Arinsal keeps next to the counter the highest value anyone has asked for. The leader moves the counter only until it reaches that value. A thread that asks for progress raises it, and the leader sees this at its next switch.

The leader also acts when a thread wants to stop all others, and when it goes to sleep and hands the role on. Both are as in OTP.

## What stays the same

The rule when memory may be freed, the wakeup of sleeping threads, blocking of all threads, and the way leadership moves.

## Measured effect

Ryzen 7 9700X (Zen 5), "Before" and "After" differ only in this change. The runs were interleaved, medians are given. The machine was shared with other work, so the instruction counts are more reliable than the cycles.

| Workload | Schedulers | Unit | Before | After |
|---|---:|---|---:|---:|
| 64 pairs that ping each other | 1 | instructions per message | 2,220 | 2,012 |
| | 1 | cycles per message | 783 | 695 |

Tests: `waits_complete` and `memory_returns` in `crates/vm/tests/process/process_hop_differential.rs`, which keep all schedulers busy.
