# Mutexes

The run queues, the port locks, the allocator instances and many tables of the runtime are protected by mutexes. A message between two processes takes the lock of a run queue twice, a transaction of a TCP proxy takes mutexes 26 times. Most of the time the mutex is free.

OTP 29.1.1 uses the mutex of the C library on Linux and macOS. It serves every kind of mutex a program can ask for, so each operation is a call that checks the kind, counts the users and records the owner. When the mutex is held, the thread goes to sleep in the kernel at once, although the holder is usually done after some tens of nanoseconds.

The runtime needs only the plain kind. Arinsal on Linux has a mutex for it on one futex word:

- Taking or releasing a free mutex is one locked instruction in the code of the caller.
- A thread that finds the mutex held looks at it up to 100 times before it sleeps. It does not do this if others sleep already.
- A release enters the kernel only if a thread may sleep.

Condition variables use a futex word as well, and signal without entering the kernel when nobody waits. On macOS, which has no futex, both are those of the C library.

## What stays the same

What each mutex protects, the order in which they are taken, and the functions that native code uses (`enif_mutex_lock`, `erl_drv_cond_wait`, and the rest). A mutex takes as much memory as that of the C library, so the sizes of processes, ports and resources do not change.

Neither mutex is fair: a thread that comes later may take it first.

A tool that watches the mutex functions of the C library does not see these mutexes. A tool that watches the `futex` system call sees the threads that sleep.

## Measured effect

Ryzen 7 9700X (Zen 5), "Before" and "After" differ only in this change. The runs were interleaved, medians are given. The machine was shared with other work, so the instruction counts are more reliable than the cycles.

| Workload | Schedulers | Unit | Before | After |
|---|---:|---|---:|---:|
| 64 pairs that ping each other | 1 | instructions per message | 1,887 | 1,800 |
| | 1 | cycles per message | 685 | 650 |
| | 4 | cycles per message | 1,025 | 921 |
| one small server, 64 clients | 4 | instructions per message | 2,769 | 1,952 |
| TCP proxy | 1 | instructions per transaction | 45,502 | 43,961 |
| | 4 | instructions per transaction | 48,050 | 46,454 |

Tests: `crates/thr_progress/src/ethread/futex_mutex.rs` for sleeping and waking, `crates/vm/tests/alloc/ethread_raw.rs` against the thread library of OTP 29.1.1.
