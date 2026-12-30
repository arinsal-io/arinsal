# The scheduler that polls for I/O

Two processes on two cores send each other a small message in turn. The answer to each message is ready in less than
a microsecond, so the best a waiting scheduler can do is to wait actively, that is, to look again and again until
the answer is there. OTP does so, and usually it works well. But on a node with two schedulers one of them does not
wait like this. It goes into the kernel each time, with six system calls for each wait, to sleep for an answer that
is there before it has fallen asleep.

On OTP 29.1.1 a message and its answer take 1,328 ns in this situation, and in Arinsal 762 ns. This page explains
why one scheduler is different from the others, how it can recognise the right moment to wait actively, and what it
must not forget while it does so: the sockets.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| How ordinary schedulers wait | *spin, then block*: look for a while, then sleep | the same |
| How the scheduler that polls waits | blocks in the poll set at once | blocks at once; spins first when its last four waits were short and ended by a process |
| Length of this spin | none | at most 4 µs, and never more than `+sbwt` allows |
| Sockets in the meantime | watched by the kernel | a look at the poll set before the spin and after every 100 rounds |
| Work per wait | 6 system calls | 1 system call when the answer comes before the first yield |
| State | none | one counter per scheduler |
| Message and answer, two schedulers | 1,328 ns, 1,953 ns of CPU time | 762 ns, 1,465 ns of CPU time |
| Cost | | up to 4 µs of CPU time are wasted when the pattern ends, at most once in five waits |

## Two ways to wait

A scheduler without work has two choices. It can *spin*, which means to read a word in memory in a loop until
somebody changes it. This reacts within nanoseconds, but it uses a core all the time. Or it can *block*, which means
to ask the kernel to stop the thread until somebody wakes it. This costs nothing while the thread sleeps, but
falling asleep and waking up takes microseconds and several system calls.

If one knew how long the wait will be, the choice would be easy: spin for short waits, block for long ones. OTP
does not know, so it does what most runtimes do. It spins for a while, as set by the option `+sbwt`, and if nothing
has come until then, it blocks.

One of the waiting schedulers has a second duty, though. It watches the sockets that are read often, which OTP keeps
in a poll set of their own (`+IOs`). This is a good idea, because the scheduler that finds new input can handle it
itself, with no other thread involved. And since input should be seen without delay, this scheduler does not spin.
It blocks in the poll set at once, where the kernel wakes it as soon as a socket is readable.

Which scheduler has this duty is a matter of chance: one that begins to wait takes it when nobody else has
it, and keeps it until it is woken.

## When chance chooses the wrong one

Let us return to our two processes, and add a third scheduler that is idle. If the third one has the duty, all is
well: it sleeps in the poll set, and the other two spin between their messages. But if all idle schedulers sleep
without it, one of our two takes the duty at each of its waits.

The answer is less than a microsecond away, but the scheduler is already on its way into the kernel. Each such wait
consists of a poll, two settings of a timer, two reads, and one write to the pipe that wakes the scheduler. Few of
these waits are really a sleep, because the answer mostly arrives while the thread is still on its way. In two
seconds of such an exchange OTP made 1,221,033 polls, and the kernel switched threads only 30,578 times.

An idle scheduler rarely wakes up, so a node stays in this state for a long time, often from its start on. A node
with two schedulers that both work has no idle one, and is always in it.

## Learning from the last waits

The scheduler should spin when it takes part in such an exchange, and block when it waits for a socket. It cannot
see the future, but it can look back. Arinsal uses a simple *prediction*, like that of a processor for a branch: if
the last four blocking waits were all ended

- by a process that another thread made runnable here, and not by I/O, and
- within 4 µs, sleep and wake-up included,

then the next one will probably be the same, and the scheduler spins. As long as the answers come in time, it goes
on like this. The first time the spin ends in another way, because 4 µs have passed, or something other than a
process has come, the counter goes back to zero. Then four short waits in a row are needed again before the next
spin. So a wrong guess costs at most 4 µs, and at most once in five waits.

A scheduler that waits for messages and for sockets by turns never gets to four, and always blocks as in OTP.

## Not forgetting the sockets

There is a trap in this. In OTP every wait of this scheduler is a poll, so every wait sees the sockets. If we replace
the poll by a spin, nobody looks at them any more. Two schedulers that only exchange messages could keep a socket
waiting for a long time: every answer ends the spin before anything else is done. Without a remedy, a socket beside
such an exchange was answered after 282 µs in the median, and one in a hundred answers took 1,356 µs or more.

So each wait with a spin begins with a look at the poll set that does not block. This is one system call instead of
six. A socket that became readable while the processes ran is found there. The spin has the usual form of a spin in
OTP, with a `sched_yield` after every 100 rounds, and at each of these places the scheduler looks at the poll set
again and reads the clock.

```mermaid
sequenceDiagram
    participant A as Scheduler that polls
    participant K as Kernel
    participant B as Other scheduler
    B->>A: message, the process runs and answers
    A->>B: answer
    A->>K: any socket readable? (does not block)
    K-->>A: no
    Note over A: spins, up to 100 rounds
    B->>A: message, less than 1 µs later
    Note over A: no sleep, no wake-up
```

On macOS such a look needs care. If no socket is ready, `kevent`, the call that OTP uses, lets its caller sleep even for
a timeout of zero, which takes about 12 µs on an Apple M4. A scheduler that only computes looks at its poll set every
few thousand reductions, so it would spend much of its time there. Arinsal [asks in another
way](macos-event-queue.md), and has the answer after 0.1 µs.

A look that finds I/O is the last one of that wait. The sockets of this poll set stay ready until their ports have
read them, and OTP does not look at the set again before that either.

## Why 4 µs, and why a fixed number

The limit lies between two measured times. A thread that sleeps in `epoll_wait` returns 0.8 to 1.9 µs after the
write to its pipe (medians of nine runs of a small C program). The waits that lead to a spin include this time, so
the limit must be well above it. A wait for the answer over loopback TCP takes 5.2 µs. There a sleep is the cheaper
choice: it costs the two threads 1.0 to 1.4 µs of CPU time together, while a spin costs the whole wait. So the limit
must be below that.

One could also let the limit follow the last waits, as adaptive locks do. That does not work here, for two reasons.
On a machine with more work than cores, a spin that ends a little too early gives the core away, and the two
schedulers go to sleep where a fixed limit keeps them awake. And the length of a wait does not tell what one waits
for: a wait for loopback TCP takes 5.2 µs on x86-64, and one for the answer to a `gen_server:call/2` takes 5.0 µs on
an emulated arm64.

Where a sleep and its wake-up take longer than 4 µs, as in many virtual machines, no wait counts as short, and the
scheduler always blocks as in OTP.

## Fewer free CPUs than schedulers

A spin helps only while the other scheduler runs. When both share a CPU, or share their CPUs with other programs,
the one that waits must let the other one run. This is what the `sched_yield` after every 100 rounds is for, in OTP
and in both spins of Arinsal. Linux then runs whoever waits for this CPU. If that is a busy program of the same
control group, it keeps the CPU for its time slice, about 3 ms, and a round trip that took a microsecond takes 3 ms.

OTP has the same problem, and the new spin does not make it worse. Round trips per second between two schedulers,
medians of 10 starts for each number, each start a second long ("blocks" is Arinsal without the new spin):

| | OTP 29.1.1 | Blocks | Spins |
|---|---:|---:|---:|
| both schedulers on one CPU | 172,326 | 182,927 | 247,892 |
| one CPU, shared with one busy program | 378 | 370 | 369 |
| one CPU, shared with two | 180 | 180 | 181 |
| two CPUs, shared with one | 404 | 417 | 762 |
| two CPUs, shared with two | 336 | 334 | 334 |
| two CPUs, shared with four | 186 | 183 | 179 |
| two CPUs, shared with two of another control group | 1,102 | 1,297 | 1,946 |
| the two threads of one core | 767,673 | 917,616 | 1,718,184 |
| the same, shared with one busy program | 25,186 | 34,815 | 490,286 |
| the same, shared with two | 361 | 380 | 383 |
| container with 0.5 CPU | 189,648 | 177,475 | 324,140 |
| container with 1 CPU | 378,989 | 351,839 | 649,180 |
| container with 1.5 CPUs | 564,589 | 543,386 | 971,598 |

In a container with a CPU limit the spin helps, because a round trip needs less CPU time with it. The kernel stops
the whole container when its share of a period of 100 ms is used up. The longest pause was the same in all three:
77.0, 76.2 and 77.6 ms with half a CPU.

A node that has to share its CPUs with busy programs is better off without any spin. With `+sbwt none`, one CPU
shared with one busy program did 119,811 round trips per second in OTP, 132,699 in Arinsal without this change and
132,553 with it (5 starts). A control group of its own, which each container and each systemd service has, helps as
well, but less, as the table shows.

## What a program can notice

Which scheduler polls, what it watches, how it is woken, the order of messages, signals and I/O events, timers,
reductions, and the meaning of `+sbwt` and `+IOs` are those of OTP. With `+sbwt none` there is no spin.
`erlang:statistics(microstate_accounting)` shows less `sleep` and more `other` for such a scheduler;
`scheduler_wall_time` counts both as waiting.

## Measurements

AMD Ryzen 7 9700X (x86-64), Linux 7.0, `+S 2:2 +sbt db`, two processes bound to schedulers 1 and 2 on two cores of
their own. Nanoseconds per round trip, medians of 8 starts. A second set of 8 starts gave the same within 4 % (time)
and 12 % (CPU time).

| | OTP 29.1.1 | Blocks | Spins |
|---|---:|---:|---:|
| message and back: time | 1,328 | 1,451 | 762 |
| the same: CPU time | 1,953 | 1,893 | 1,465 |
| `gen_server:call/2`: time | 2,571 | 2,571 | 942 |
| the same: CPU time | 3,573 | 3,058 | 1,810 |
| 4 bytes over loopback TCP and back: time | 11,190 | 9,097 | 8,909 |
| the same: CPU time | 9,250 | 8,083 | 7,375 |

The spin saves CPU time as well as time, since a short spin is cheaper than six system calls.

How often does the scheduler still go into the kernel? In two seconds of the exchange, Arinsal without the spin made
994,244 blocking polls, and the kernel switched threads 271,425 times. With the spin 2,429 blocking waits remained;
the other 3,163,390 polls were looks that do not block. We also counted runs of 100 successive round trips in which
every wait ended within 4 µs and the kernel left both threads on their cores. In 79 to 99 of 100 such runs neither
scheduler slept in the kernel (16 starts), and without the spin in 0 to 17 of 100.

A socket in active mode, which a client outside the node writes to once a millisecond, beside a steady exchange of
messages between the two schedulers. Microseconds until the answer, medians of 6 starts of 600 requests, with the
range of the starts in brackets:

| | OTP 29.1.1 | Blocks | Spins |
|---|---:|---:|---:|
| median | 21.9 [16–27] | 20.0 [13–25] | 15.0 [12–24] |
| 99 of 100 within | 31.8 [27–37] | 29.4 [20–35] | 27.9 [27–39] |

The starts differ more from each other than the three runtimes do, so this shows only that the socket does not wait
longer.

- **An idle node** with two schedulers uses at most 10 ms of CPU time in 3 s, as before and as OTP, and its threads
  are switched 5 to 10 times.
- **Slow answers.** When each answer takes 100 µs of work, the waiting scheduler sleeps 98 % of the time. Without
  the change it is 83 to 98 %, and in OTP 3 to 4 %, whose scheduler spins there.
- **Four schedulers.** Here the state depends on the start. A `gen_server:call/2` took 1,191 to 2,609 ns in OTP and
  799 to 2,759 ns in Arinsal without the change, and takes 769 to 961 ns now (8 starts each). Loopback TCP is
  unchanged: 8,902 ns before and 8,885 ns after.
- **One scheduler.** `gen_server:call/2` and `gen_tcp` execute the same number of instructions as before.

## Summary

- Spinning is right for short waits, blocking for long ones. OTP spins first and blocks then, except in the scheduler
  that polls for I/O.
- When this scheduler takes part in an exchange of messages, each of its waits costs six system calls for nothing.
- Four short waits in a row that were ended by a process predict a fifth. Then the scheduler spins for at most 4 µs.
- A look at the poll set before the spin and at every yield keeps the sockets from being forgotten.

## For those who change this code: how a wait ends, and tests

A wait with a spin ends in one of four ways: a process came, something else came (a port, auxiliary work, thread
progress), a look found I/O, or the time was up. Only the first keeps the counter. Being woken for a port counts as
I/O, because it is input that a poll thread has seen. A time slice that a yield gave to another thread ends the spin
as well, since the clock is read after each yield, unless the answer has come in the meantime.

The other threads do not wait for a spinning scheduler to make [thread progress](thread-progress.md), but they do
wait while it looks at the poll set. So the scheduler announces the beginning and the end of each part of the spin.

Tests: `exchange_sleep.rs` and `exchange_beside.rs` in `crates/vm/tests/process` (schedulers that exchange messages
stay awake, sleep when the exchange slows down, sleep when they wait for I/O, and I/O is answered beside an
exchange), and the unit tests in `crates/vm/src/erl_process/poll_spin/tests.rs`. The sleep and wake-up of a
scheduler, with this spin, is walked in [every order of a few threads](thread-orders.md).
