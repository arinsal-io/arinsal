# Mutexes

Sixty-four processes send requests to one small server on four schedulers. They all want to put something into the
same few run queues, and each run queue is protected by a mutex. With the mutex of the C library, a message costs
2,769 instructions in this test. With one that waits a moment before it goes to sleep, it costs 1,952. The work
under the mutex is the same in both cases. Most of the difference is what a thread does when it finds the mutex
taken.

## What was replaced

| | OTP 29.1.1 | Arinsal on Linux |
|---|---|---|
| Mutex | that of the C library (`pthread_mutex_t`) | a word with three states and a *futex* |
| Taking or releasing a free one | a function call, some checks, one atomic instruction | one atomic instruction in the code of the caller |
| Finding it held | the thread goes to sleep in the kernel | *spin, then block*: up to 100 looks, then sleep |
| Releasing it | enters the kernel only if a thread may sleep | the same |
| Condition variable | that of the C library | two counters and a futex |
| Memory | 40 bytes on x86-64, 48 on arm64 | the same size, of which 4 bytes are used |
| One small server, 64 clients, 4 schedulers, per message | | 1,952 instructions, and 2,769 before this change |
| Cost | | a thread uses its core while it spins |

On macOS, which has no futex, Arinsal uses the mutex and the condition variable of the C library, as OTP does.

## A mutex for everybody

The run queues, the port locks, the allocator instances and many tables of the runtime are protected by mutexes. A
message between two processes takes the lock of a run queue twice. A transaction of a TCP proxy takes mutexes 26
times.

Most of the time the mutex is free. Then the whole job is to change one word in memory from "free" to "held", which
is one atomic instruction. The mutex of the C library does it in the same way, but it has to serve every kind of
mutex that a program can ask for: recursive ones, ones that check for errors, ones that survive the death of their
owner. So each operation is a call that looks at the kind of the mutex, counts its users and writes down who holds
it. This is the price of a general tool. OTP takes the tool that every Unix system has, and gets a mutex that is
correct everywhere without a line of its own.

The runtime needs only the plain kind. A mutex of its own needs none of this bookkeeping, and is so small that the
compiler puts it into the code of the caller.

## When the mutex is held

The mutexes of the runtime are held for a very short time. To put a process into a queue takes some tens of
nanoseconds. A thread that finds the mutex held and goes to sleep has to enter the kernel. The holder, when it is
done, has to enter the kernel as well to wake it, and the sleeper needs about a microsecond or more until it runs
again. All this for a mutex that was free again before the first system call had begun.

So it is better to look a few more times before sleeping. A thread reads the word up to 100 times, and takes the
mutex when it becomes free. If it is still held after that, the holder is slow, perhaps because the operating
system has taken its core away, and the thread sleeps.

There is one sign that makes even the first 100 looks pointless: if others sleep already, they have looked before
without success. For this the word has three states:

```
 0   free
 1   held
 2   held, and a thread may be sleeping
```

A thread that finds 1 looks again and again. A thread that finds 2 goes to sleep at once. Before it sleeps, it
writes 2 itself. The holder writes 0 when it is done and gets the old value back in the same instruction. If that
was 1, nobody sleeps, and it does not have to call the kernel. If it was 2, it wakes one thread.

A thread that has slept cannot know whether others still do. So when it gets the mutex it writes 2 and not 1. The
worst that can follow is one wake-up too many. The other choice could leave a thread asleep for ever.

The kernel's part is the *futex*, the system call on which the mutex of the C library is built, too. "Sleep as long
as this word has the value 2" is a single operation there. If the word changes between the last look and the sleep,
the call returns at once, so no wake-up is lost.

The condition variables work in the same way. A signal is counted in one word and the waiting threads in another.
Whoever signals enters the kernel only if somebody waits.

## What a program can notice

What each mutex protects, the order in which they are taken, and the functions that native code uses
(`enif_mutex_lock`, `erl_drv_cond_wait` and the rest) are the same. A mutex takes as much memory as that of the C
library, so the sizes of processes, ports and resources do not change. Neither mutex is fair: a thread that comes
later may take it first.

A tool that watches the mutex functions of the C library does not see these mutexes. A tool that watches the
`futex` system call sees the threads that sleep.

## Measurements

AMD Ryzen 7 9700X (x86-64), medians of interleaved runs, before and after this change alone.

| Load | Schedulers | Unit | Before | After |
|---|---:|---|---:|---:|
| 64 pairs of processes that answer each other | 1 | instructions per message | 1,887 | 1,800 |
| | 1 | cycles per message | 685 | 650 |
| | 4 | cycles per message | 1,025 | 921 |
| one small server, 64 clients | 4 | instructions per message | 2,769 | 1,952 |
| TCP proxy | 1 | instructions per transaction | 45,502 | 43,961 |
| | 4 | instructions per transaction | 48,050 | 46,454 |

With one scheduler, nearly every mutex is free, and the gain is the function call. With four schedulers and one
server, the threads often meet at the same run queue, and the gain is the sleep that does not happen.

## Summary

- A free mutex needs one atomic instruction. The rest of the work in the C library is for kinds of mutexes that the
  runtime does not use.
- The runtime holds its mutexes for some tens of nanoseconds. It is cheaper to look 100 times than to sleep.
- The third state of the word tells when somebody may be asleep, so that a release calls the kernel only then.

## For those who change this code: the tests

`crates/thr_progress/tests/mutex_model.rs` visits every interleaving of a small model of the mutex and the
condition variable. No two threads are ever inside, no thread is left asleep, and each rule that the model leaves
out for a test is found missing. The tests in `crates/thr_progress/src/ethread/futex_mutex.rs` let real threads
sleep and wake each other. `crates/vm/tests/alloc/ethread_raw.rs` compares the thread library with that of OTP
29.1.1.

A mutex may be freed by its next holder as soon as the word is 0. The wake-up that follows only names the address,
and to wake threads at an address that is gone has no effect.

The readers-writer locks are not part of this. OTP has its own implementation of them, and Arinsal has the same.
