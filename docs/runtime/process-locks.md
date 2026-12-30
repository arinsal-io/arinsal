# Receiving and switching on one state word

A process that waits for a message does something that looks simple: it sees that its queue is empty, and goes to
sleep. But between the look and the sleep another process may send a message. If nobody notices, the message lies in
the queue and the process sleeps on, perhaps for ever. This is the *lost wake-up*, a classic problem of concurrent
programming, and the classic solution is a lock around both steps.

Locks are not free even when nobody else wants them. A process that receives one message, answers it and waits for
the next executes about 32 atomic instructions in OTP 29.1.1. On a current x86 core each of them takes 15 to 20
cycles, because the core first finishes all its earlier stores and starts nothing that follows. This page explains
how Arinsal does without many of them, and why no wake-up is lost.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| How a process finds out that nothing has arrived | takes the lock of its queue and looks | reads one word, the state of the process |
| How it goes to sleep without missing a signal | mutual exclusion: the lock is held from the look until the process is marked as waiting | *compare-and-swap*: the mark is set only if the word still says that no signal waits |
| A timeout that fires at the same moment | the same lock | both sides write their own mark and then read that of the other (as in Dekker's algorithm) |
| Data structures | a lock word with 5 locks as bits, and a state word with 32 bits | the same two words |
| Scheduling a process in and out | main, status and trace locks | main lock |
| Order of signals of different senders | lock of the queue | the same |
| Atomic instructions per message, 64 pairs of processes | | 12.4, and 19.3 before this change |
| Cost | | none that a program can notice; the reasoning about memory order is harder |

## Five locks and a state word

Every process has a word in which five bits are locks. The *main* lock protects the heap and the private data, and a
process holds it whenever it runs. The others are small: one for the queue where other processes put signals, one for
timers set with `erlang:send_after/3` and the like, one for the status, and one for trace messages. To take or to
release some of them costs one atomic instruction, and a second set of bits says that somebody waits for a lock. All
this is a compact and good design, and Arinsal has the same.

Next to it there is a second word, the state of the process:

```
 state word, 32 bits (only those that matter here)

 … | exiting | a message waits | active | … | running | suspended | … | another signal waits | …
               in the outer queue                                     in the outer queue
```

*Active* means that the process has something to do. A process that waits in a `receive` is not active. Whoever sends
it a signal sets one of the two "waits" bits while it still holds the lock of the queue, and if the process is not
active, it makes the process active and puts it into a run queue.

If we compare the two words, something stands out. Many steps take a lock only to ask a question. Is there a new
signal? Is the process waiting? Does it run? The answers are in the state word already.

## Why the question alone is not enough

Let us try the obvious thing: read the state word, and if no signal waits, clear *active*. This is
the lost wake-up again:

```mermaid
sequenceDiagram
    participant R as Receiver
    participant W as State word
    participant S as Sender
    R->>W: read: active, no signal
    S->>W: set "a message waits"
    S->>W: read: active, so no wake-up is needed
    R->>W: clear "active"
    Note over R: sleeps, with a message in the queue
```

OTP avoids this by holding the lock of the queue during both steps of the receiver. The sender needs the same lock,
so it comes either before the look or after the sleep.

But the bit of the sender and the bit of the receiver are in the same word, and all changes of one word happen in
one order that every core agrees on. So the receiver does not need to keep the sender out. It only has to notice
that somebody was there. A *compare-and-swap* does exactly that: "make the word equal to this, but only if it is
still equal to that". In the picture above the last step now fails, because the word has changed since the receiver
read it. The receiver reads it again, sees the bit, and goes to fetch its message.

If the receiver comes first, the sender finds a process that is not active, and wakes it. There is no third
possibility. Two atomic operations on the lock and one on the state have become one on the state.

## Timeouts are in another word

A `receive ... after` can also be ended by its timer, which may fire on another scheduler. The timer has a word
of its own in the process, so the argument with one word does not help here. OTP lets the timer take the
lock of the queue for a moment. By that it waits for a process that is just going to sleep.

Arinsal uses an older idea, which goes back to *Dekker's algorithm*. Each side first writes its own mark and then
reads the mark of the other. The timer writes "timed out" and then reads whether the process is active. The process
clears *active* and then reads whether its timer has fired. Whatever the order of the four steps is, at least one
side comes second and sees what the other has written. If it is the process, it makes itself active again. If it is
the timer, it puts the process into a run queue.

This works only if a write is really visible before the read that follows it. Processors do not promise that by
themselves, so both sides need a full barrier in between.

## All the steps

The same thought, to read the state word before taking a lock, applies to more steps than waiting:

| Step | OTP 29.1.1 | Arinsal |
|---|---|---|
| A `receive` finds no message it wants and looks for new signals | takes the queue lock and looks at the queue | reads the state word; the lock is taken only when a signal waits |
| The process starts to wait | keeps the queue lock from that look on, marks the process as waiting, releases the lock | one compare-and-swap, which fails when a signal has arrived; the process then looks again |
| The process waits in a `receive` without clauses, as in `timer:sleep/1` | the same, with the queue lock taken first | marks the process as waiting; no message can end such a wait, so the queue does not matter |
| A receive timeout fires on another thread | takes the queue lock | marks the timer and reads the state word |
| A marker for a coming reply is set (`gen_server:call/2`) | takes the queue lock | reads the state word |
| A socket operation answers its caller at once | takes the queue lock | reads the state word |
| A process is scheduled in | takes the main and the status lock, then releases the status lock | takes the main lock |
| A process is scheduled out | takes the status and the trace lock, then releases them with the main lock | releases the main lock; the status lock is taken when `erlang:system_profile/2` watches `runnable_procs`, whose messages it keeps in order |
| A process takes one of its smaller locks | tries with the guess that no lock is held, which fails because the process holds its main lock, and tries again | reads the word first |
| A sleeping or spinning scheduler is woken | tries with the guess that it sleeps, and tries again when it spins | reads the word first |

The last two rows are small but frequent. A compare-and-swap costs its 15 to 20 cycles also when it fails, while a
plain read of a word that is in the cache costs next to nothing. For the main lock of another process the guess
stays, since such a process mostly does not run and holds no lock.

## When the lock is still taken

Senders work as before. They take the lock of the queue to add a signal, because signals from different senders have
to be put in some order. (A sender can also avoid the queue altogether, see
[Signals delivered by their sender](direct-signals.md).) The receiver takes the lock when there is something to
fetch. A process that hibernates holds the lock for the whole step, as in OTP.

One kind of process always takes it: one with *parallel signal buffers*. When many processes send to one process that
keeps its messages off the heap, OTP gives this process 64 buffers, so that the senders do not all wait for one lock.
How much is found in the buffers decides when they are removed again, so the receiver has to look at them each time.

## What a program can notice

Nothing but the time. The order of signals between each pair of processes, the results and timeouts of `receive`,
exits, reductions, `process_info/2`, trace events, and the messages of `erlang:system_profile/2` and
`erlang:system_monitor/2` with their order are those of OTP.

## Measurements

AMD Ryzen 7 9700X (x86-64), one scheduler. The processor counts atomic instructions exactly, whatever else runs. The
cycles are medians of interleaved runs and include the change described in
[Periodic duties of a scheduler](scheduler-duties.md).

| Load | Per | Atomic instructions before | Now | Cycles |
|---|---|---:|---:|---:|
| 64 pairs of processes, the two of a pair answer each other | message | 19.3 | 12.4 | −21 % |
| 64 clients of one server process | message | 11.1 | 7.6 | −17 % |
| TCP proxy with a `gen_server` for each connection and a pool | transaction | 235 | 162 | −4 to −5 % |

"Before" is Arinsal without this change, not OTP.

## Summary

- A process must not go to sleep while a signal arrives. OTP ensures this with the lock of the queue.
- The bit "a signal waits" and the bit "active" are in one word. With a compare-and-swap on this word, either the
  receiver sees the signal, or the sender sees a waiting process.
- A timer has its own word. There each side writes its mark first and then reads that of the other.
- The lock of the queue is taken when there is something in the queue, and by every sender that uses it.

## For those who change this code: barriers and tests

**Buffers and the state word.** A signal in a parallel buffer has two marks: its buffer is in use, and a signal
waits. The sender sets the mark of the buffer and then looks at the state word. The receiver clears the bit in the
state word and then looks at the marks of the buffers. This is Dekker's pattern again, with a full barrier between
the two steps on both sides: either the sender finds the bit cleared and sets it, or the receiver finds the buffer
in use and sets the bit again. The litmus test is `buffered_signal` in `tools/litmus`, with
`buffered_signal-no_sender_fence` and `buffered_signal-no_receiver_fence` to show that each barrier is needed.

**Timeout.** The timer marks its word with a compare-and-swap, followed by a full barrier, and then reads the state.
The process clears *active* and reads the word of the timer, both sequentially consistent. The test is
`receive_timeout`, with `receive_timeout-no_receiver_order` and `receive_timeout-no_timeout_fence`.

**Two kinds of active.** Signals other than messages have a second bit for this, "active for system work", which a
wait does not touch. A process that clears *active* without a condition, in a `receive` without clauses, therefore
still handles an exit signal that has just arrived. The clearing is a full barrier here, too, because of the timer.

**Tests.** `crates/vm/tests/process/process_locks_differential.rs` compares with OTP 29.1.1. The unit tests
`a_wait_leaves_the_process_active_while_a_signal_is_queued` and
`no_message_is_missed_by_a_wait_and_its_sender_both` are in `crates/vm/src/erl_proc_sig_queue/mailbox.rs`. The locks
themselves are walked in [every order of a few threads](thread-orders.md).
