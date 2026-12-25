# Receiving and switching on one state word

Other processes may send to a process, look at it or suspend it at any time, also at the moment it begins to wait, and no signal may get lost. A process has a few small locks for this: one for its heap and private data, one for the queue where others put signals, one for its status and one for trace messages. OTP 29.1.1 takes the lock of the data that a step touches.

The locks are bits of one word, and to take or release some of them costs one atomic instruction. On a current x86 core such an instruction takes 15 to 20 cycles even when nobody else wants the lock, because the core waits for all earlier stores and starts nothing that follows. A process that receives one message, answers it and waits for the next uses about 32 of them in OTP.

Many of these steps only ask a question: is there a new signal, is the process waiting, does it run? The state word of the process holds the answer. All changes of one word happen in one order, so reading it, or changing it with a compare-and-swap, decides the question as reliably as the lock does. Arinsal asks the state word in these steps and takes the queue lock when there is something in the queue to fetch.

## What stays the same

The order of signals between each pair of processes, results and timeouts of `receive`, exits, reductions, `process_info/2`, trace events, the messages of `erlang:system_profile/2` and `erlang:system_monitor/2`, and their order.

## Why no signal is missed

The bit of a new signal and the mark of a waiting process are in the same word, and all changes of one word happen in one order. If the sender's change comes first, the compare-and-swap of the process sees the bit. If the process comes first, the sender sees a waiting process and makes it runnable.

A signal in a parallel buffer has a second mark, that its buffer is in use. The sender sets that mark and then looks at the state word. The process clears the bit in the state word and then looks at the marks of the buffers. A full barrier stands between the two steps on both sides, so either the sender finds the bit cleared and sets it, or the process finds the buffer and sets the bit again. `tools/litmus/buffered_signal.litmus` checks this for arm64, and that it fails without one of the barriers.

## The steps

| Step | OTP 29.1.1 | Arinsal |
|---|---|---|
| A `receive` finds no message it wants and looks for new signals | takes the queue lock and looks at the queue | reads the state word of the process. A sender sets a bit there before it releases the queue lock. Without the bit there is nothing to fetch, and the lock is not taken. |
| The process starts to wait | keeps the queue lock from that look on, marks the process as waiting, and releases the lock | marks the process as waiting with one compare-and-swap of the state word, which fails when the bit of a new signal is set. The process then stays runnable and looks again. |
| The process waits in a `receive` without clauses, as in `timer:sleep/1` | the same with the queue lock taken first | marks the process as waiting. No message can end such a wait, so the queue does not matter. |
| A receive timeout fires on another thread | takes the queue lock to wait for a process that is just about to wait | marks the timer and then reads the state word. The process marks itself as waiting and then reads the timer. At least one of the two sees the other. |
| A marker for a coming reply is set (`gen_server:call/2`) | takes the queue lock | reads the state word |
| A socket operation answers its caller at once | takes the queue lock | reads the state word |
| A process is scheduled in | takes the main and the status lock, then releases the status lock | takes the main lock |
| A process is scheduled out | takes the status and trace locks, then releases them with the main lock | releases the main lock. The status lock is taken when `erlang:system_profile/2` watches `runnable_procs`, whose messages it keeps in order. |
| A process takes one of its smaller locks | tries with the guess that no lock is held, which always fails since the process holds its main lock, and tries again | reads the word first |
| A sleeping or spinning scheduler is woken | tries with the guess that it sleeps, and tries again when it spins | reads the word first |

## When the lock is taken

The look at the queue takes the lock when the state word shows a signal, and always when the process has parallel signal buffers. Those exist for an off-heap message queue that many processes send to at once, and how much is found in them decides when they are removed.

Senders work as before. They take the queue lock to add a signal, so signals of different senders are put in order there.

## Measured effect

Ryzen 7 9700X (Zen 5), one scheduler. Atomic instructions are counted by the processor and do not depend on load. Cycles are medians of interleaved runs on a machine shared with other work, and include the change described in [Periodic duties of a scheduler](scheduler-duties.md).

| Load | Unit | Atomic instructions, before | after | Cycles |
|---|---|---|---|---|
| 64 pairs of processes, the two of a pair answer each other | message | 19.3 | 12.4 | −21 % |
| 64 clients of one server process | message | 11.1 | 7.6 | −17 % |
| TCP proxy with a `gen_server` per connection and a pool | transaction | 235 | 162 | about −4 to −5 % |

Tests: `crates/vm/tests/process/process_locks_differential.rs` against OTP 29.1.1, and the unit tests `a_wait_leaves_the_process_active_while_a_signal_is_queued` and `no_message_is_missed_by_a_wait_and_its_sender_both` in `crates/vm/src/erl_proc_sig_queue/mailbox.rs`.
