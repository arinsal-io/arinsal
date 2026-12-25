# Thread progress on demand

Some memory may only be freed when no other thread can still be reading it. The schedulers prove that with a shared counter: each one confirms the current value now and then, and one of them, the leader, moves the counter on when all have confirmed. A thread that wants to free such memory waits until the counter has advanced twice.

In OTP 29.1.1 the counter moves all the time, whether a thread waits for it or not. The leader checks all other schedulers at each switch of processes, and each step makes every scheduler confirm again. The cache lines of the counter and of the confirmations travel between the cores for that.

The proof is only needed when somebody asks for it. Arinsal keeps next to the counter the highest value anyone has asked for, and the leader moves the counter until it reaches that value. A thread that asks for progress raises it, and the leader sees this at its next round of [periodic duties](scheduler-duties.md). Memory is freed under the same rule as in OTP: two steps of the counter, each confirmed by all.

The leader also acts when a thread wants to stop all others, and when it goes to sleep and hands the role on. Both are as in OTP.

## Going to sleep with a request open

Threads that are not schedulers hold progress back with a count while they look at such memory. A leader that goes to sleep while the count is not zero leaves a note, and the last of these threads then wakes a scheduler. In OTP a scheduler that sees the note goes to sleep without looking for open requests, as it relies on that wakeup.

The wakeup can come too early. A scheduler is only woken once it has announced its sleep, and between two sleeps there is a moment where it has not. If the last of these threads leaves in that moment, and all other schedulers sleep, nobody serves the request until something else wakes a scheduler. In Arinsal a scheduler that sees the note looks at the count as well: if it is zero already, it looks for open requests itself before it sleeps.

## What stays the same

The rule when memory may be freed, the wakeup of sleeping threads, blocking of all threads, and the way leadership moves.

## Measured effect

Ryzen 7 9700X (Zen 5), "Before" and "After" differ only in this change. The runs were interleaved, medians are given. The machine was shared with other work, so the instruction counts are more reliable than the cycles.

| Workload | Schedulers | Unit | Before | After |
|---|---:|---|---:|---:|
| 64 pairs that ping each other | 1 | instructions per message | 2,220 | 2,012 |
| | 1 | cycles per message | 783 | 695 |

Tests: `waits_complete` and `memory_returns` in `crates/vm/tests/process/process_hop_differential.rs`, which keep all schedulers busy; `crates/thr_progress/tests/progress_model.rs`, which visits every state of a small model of the protocol and shows that each of its rules is needed.
