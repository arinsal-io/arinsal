# Thread progress on demand

A process deletes a row from an ETS table while a process on another core is just reading it. When can the memory
of the row be used for something else? Not before the reader is done. But the reader tells nobody that it has
begun, because telling would cost more than reading. The same question comes up all over the runtime: for a process
that has exited, for the code of an old module, for a term in `persistent_term`.

The runtime answers it for all of them with one mechanism, called *thread progress*. In OTP 29.1.1 this mechanism
is a clock that never stops. It costs something at every switch of processes, also in a node where nobody has a
question. In Arinsal the clock only runs when somebody is waiting for it. For processes that send each other short
messages this saves 9 % of all instructions.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Algorithm | *quiescent-state-based reclamation* with one global counter and one confirmation per thread | the same |
| When the counter moves | always, as fast as the threads confirm | until it reaches the highest value that somebody has asked for |
| Who moves it | one of the threads, the leader | the same |
| Rule for freeing memory | the counter has gone from the last value confirmed by the thread that asks to the one after the next | the same |
| Work of the leader when nobody waits | reads the confirmations at every switch, and writes the counter when they are complete | compares two numbers and reads a word of flags |
| Work of the other threads when nobody waits | a confirmation for each step of the counter: a store and a full barrier | reads the counter and the flags, writes nothing |
| Memory | one word for the counter, one cache line per thread for its confirmation | the same, and one word for the value asked for |
| 64 pairs of processes that answer each other, one scheduler, per message | | 2,012 instructions, and 2,220 before this change |
| Cost | | the first step is made only after the leader has seen the request |

## A clock made of confirmations

We cannot know what a thread is doing at a given moment. But we know a moment at which it is certainly not in the
middle of reading a table: when its scheduler has put one process aside and has not picked the next one yet. Such a
moment is called a *quiescent state*. If every scheduler has been in one since the row was removed from the table,
then every lookup that could have found the row is over.

To find out, there is a global counter. Each scheduler has a cache line of its own, in which it confirms the next
value when it passes through a quiescent state. One of the threads is the *leader*. It reads all the confirmations,
and when everybody has confirmed the next value, it moves the counter to this value. A thread that sleeps reads
nothing, so it counts as if it had confirmed.

How far does the counter have to go before a row can be freed? One step is not enough. Let the counter stand at 11,
and let scheduler 1, which removes the row, have confirmed 11 as its last value:

```mermaid
sequenceDiagram
    participant S1 as Scheduler 1
    participant S2 as Scheduler 2
    participant C as Counter
    Note over C: 11
    S2->>C: confirms 12
    Note over S2: finds the row and reads it
    S1->>S1: removes the row, waits for 13
    S1->>C: confirms 12
    Note over C: 12, but scheduler 2 still reads
    Note over S2: ends its lookup
    S2->>C: confirms 13
    S1->>C: confirms 13
    Note over C: 13
    S1->>S1: frees the row
```

Scheduler 2 confirmed 12 *before* the row was removed, so this confirmation proves nothing about the row. It can
confirm 13 only after the counter has reached 12, and that was later. So a thread takes the last value that it has
confirmed itself, adds two, and waits until the counter is there.

The pattern is well known. Read-copy-update in the Linux kernel does the same. It has two known alternatives, and
both let the readers pay. With a *reference count* every reader writes to the object, and with *hazard pointers*
every reader publishes the address of what it reads and needs a barrier after that. Here a reader does nothing at
all.

## Why the clock runs in OTP

If the counter moves all the time, whoever needs a proof gets it as early as possible, without asking. The one who
waits only looks at the counter now and then. There is no request that could get lost, and in a node with much to
free the counter would have to move most of the time anyway.

The cost is that each step makes every scheduler confirm again. The line with the counter travels from the leader
to all the others, and each line with a confirmation travels to the leader and back. When the processes switch
every few hundred nanoseconds, this never ends. OTP's own description of the mechanism says that its cost is more
or less the same however much it is used.

## Asking for the time

Arinsal keeps a second word next to the counter: the highest value that anybody has asked for. A thread that wants
to free something calculates its value as before, and raises this word to it if it is lower. The leader compares
the two numbers. As long as the counter is behind, it does what it does in OTP. When the counter has arrived, it
stops.

If the counter stands still, the other schedulers have nothing to confirm. They read the counter, find the value
that they have confirmed already, and since nobody writes to the line, it stays in every cache.

If we go back to the picture, only its beginning is different. Scheduler 1 removes the row, writes "13", and goes
on. The leader sees it when it looks at its [periodic duties](scheduler-duties.md) the next time, and moves the
counter to 12 and to 13 as the confirmations come in. Many rows removed at about the same time need the same value,
so they share the two steps.

The rule for freeing is untouched. The demand only decides when the counter moves, never what its value means. A
mistake in the demand could make memory come back too late, but never too early.

The leader also acts when a thread wants to stop all others, and when it goes to sleep and hands its role on. Both
are as in OTP.

## A request that nobody serves

A clock that never stops has no lost requests, but one that waits for them does. When all threads go to sleep while
a request is open, nobody moves the counter. So a scheduler that is about to be the last one awake looks for open
requests first, and stays awake for them. OTP has this rule too, since its counter also stands still when everybody
sleeps.

There is one case in which OTP leaves this look out. Dirty schedulers and the threads of drivers are not among
those who confirm, because they may be in native code for a long time. When such a thread has to look at shared
memory, it holds the progress back with a count, and lowers the count when it is done. If a leader goes to sleep
while this count is not zero, it leaves a note, and the last of these threads wakes a scheduler. A scheduler that
sees the note relies on that wake-up and goes to sleep without looking.

But the wake-up can come too early. A scheduler is only woken when it has announced its sleep, and between two
sleeps there is a moment in which it has not. If the last of these threads leaves in exactly this moment, and all
other schedulers sleep, nobody serves the request until something else wakes a scheduler. In Arinsal a scheduler
that sees the note looks at the count as well. If it is zero already, it looks for open requests itself.

## What a program can notice

Nothing but the time. The rule when memory may be freed, the wake-up of threads that wait for progress, the stop of
all threads, and the way the role of the leader moves are those of OTP. Memory is freed a little later on a busy
node, since the leader has to see the request first. An operation whose end a program can see, such as
`process_flag(message_queue_data, off_heap)`, does not wait for this: its scheduler looks [at every
switch](scheduler-duties.md#who-cannot-wait) until it is done.

## Measurements

AMD Ryzen 7 9700X (x86-64), one scheduler, 64 pairs of processes that send each other a message in turn. Medians of
interleaved runs, before and after this change alone.

| Per message | Before | After |
|---|---:|---:|
| instructions | 2,220 | 2,012 |
| cycles | 783 | 695 |

## Summary

- Memory that other threads may be reading is freed when each of them has been between two processes since then.
- A global counter shows this. It moves on when every thread has confirmed the next value, and two confirmed steps
  are needed, because the first confirmation may be older than the question.
- In OTP the counter always moves. In Arinsal it moves until it has reached the highest value that was asked for.
- A node that has nothing to free does not pay for the proof.

## For those who change this code: the tests

`crates/thr_progress/tests/progress_model.rs` visits every state of a small model of the protocol: two threads that
confirm, one that holds progress back, and an object that is removed and freed. It also takes out one rule at a
time and shows that each of them is needed, among them the second look at the count. The model has no weak memory;
the orders that arm64 allows are the subject of `unmanaged_delay`, `unmanaged_continue`, `block_wait` and
`retire_and_free` in `tools/litmus`, and the shipped code is walked in [every order of a few
threads](thread-orders.md). `waits_complete` and `memory_returns` in
`crates/vm/tests/process/process_hop_differential.rs` compare with OTP 29.1.1 while all schedulers are busy.
