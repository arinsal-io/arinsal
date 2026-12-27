# Schedulers that sleep beside waiting work

A scheduler without work goes to sleep. When the run queue of another scheduler grows, that one wakes a sleeper, which then takes over half of the queue. To find a sleeper it looks for a run queue that is marked as empty.

In OTP 29.1.1 a scheduler can go to sleep while its queue is still marked as non-empty. Nobody takes it for a sleeper then, and it may stay asleep for as long as the node is busy.

## How it happens

1. Scheduler A has no work. It marks its run queue as empty, releases the lock of the queue and looks for processes to steal (`try_steal_task` in `erl_process.c`).
2. Meanwhile scheduler B or a poll thread puts a process or a port into the queue of A. That marks the queue as non-empty. A is awake, so nobody wakes it.
3. Scheduler C steals the entry. The mark stays.
4. A has found nothing. It takes its lock again, sees an empty queue and goes to sleep. The queue is still marked as non-empty.

From then on the search for a sleeper passes A by. Only something that belongs to A, for example a message to a process that last ran there, wakes it again. By default the balancing of the run queues also moves processes to A sooner or later. With `+sub true` it does not, because it only moves processes to queues that are marked as empty.

## What Arinsal does

In step 4 the scheduler marks its queue as empty again before it goes to sleep, under the lock of the queue (`end_try_steal_task` in `erl_process/run_queue_ops.rs`). It keeps this lock until it has announced that it sleeps. Whoever puts work into the queue later sees that and wakes it.

Everything else is as in OTP: which queue is searched first, how much is stolen, when another scheduler is woken, and what `+sub`, `+scl` and `+swt` do.

## Measured effect

A node with `+S 4:4 +sub true` answers requests of 1 ms on 6 loopback connections, so there are always processes waiting. The use of the least used scheduler within one second, 20 starts of each runtime on a machine with other work:

| Runtime | Starts with 35 % or less | Other starts |
|---|---:|---|
| OTP 29.1.1 | 10 | 62 to 93 % |
| Arinsal before | 10 | 73 to 91 % |
| Arinsal after | 0 | 77 to 94 % |

In most of the starts in the first column, the scheduler did not run at all.

The change is on the way to sleep only. User instructions per operation, with `+sub true`:

| Operation | OTP 29.1.1 | Before | After |
|---|---:|---:|---:|
| `gen_server:call/2` | 10,778 | 6,273 | 6,274 |
| message to a process and back | 5,421 | 3,400 | 3,401 |
| spawn a process that exits | 5,915 | 5,069 | 5,070 |
| `gen_tcp` send and receive | 18,886 | 4,031 | 4,030 |

## Processes that take turns

`+sub true` balances the use of the schedulers: a process that becomes runnable on a busy scheduler is queued on one whose queue is marked as empty, and that scheduler is woken (`erts_check_emigration_need`). The mark that stayed by mistake also switched these moves off. With the mark right they take place, and for two processes that take turns they are a loss when one of them is bound with `spawn_opt(..., [{scheduler, N}])`.

The bound process wakes its partner, and the partner is moved to an idle scheduler. Then the bound process waits, its scheduler has no work and steals the partner back, mostly before the other scheduler is up. That one finds nothing and goes to sleep again. This took place in up to a fifth of the round trips.

Arinsal therefore does not move a process for the balance of use when it will run next on the scheduler that wakes it (`takes_turns_with_waker`): nothing else is queued there, the process that wakes it has no more messages, and its own last run was short, under 14 reductions as in [Waking a process next to its waker](wake-affinity.md). The rule is asked before the use of the two schedulers is read, and only where the balance of use decides: a queue that goes out of use is evacuated as in OTP. All other moves are as in OTP.

One ping between two processes, one of them bound to scheduler 1, `+S 8 +sub true` on 4 hardware threads, medians of 5 starts (3 in the second column):

| | OTP 29.1.1 | Before the mark was right | With the right mark | And the rule for turns |
|---|---:|---:|---:|---:|
| round trips per second | 2,291,373 | 3,980,823 | 2,345,505 | 3,974,355 |
| CPU ns per round trip | 436 | 251 | 711 | 251 |
| round trips of the unbound process on scheduler 1 | 100 % | 99 % | 90 % | 100 % |

Work that one process hands to 8, 64 or 1,000 others, by spawning them or by a message, with runs of 5 and of 20,000 reductions, takes the same time and CPU with and without the rule.

OTP pays nothing here because its balancing is off, not because it balances at a lower price.

Tests: `sched_asleep` and `sched_mark_stress` in `crates/vm/tests/process`.
