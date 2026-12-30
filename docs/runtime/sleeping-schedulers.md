# Schedulers that sleep beside waiting work

A node with four schedulers has more to do than four cores can manage. There are always processes waiting in a run
queue. Then all four schedulers should be busy, whatever else may go wrong. We started such a node 20 times on OTP
29.1.1 with the option `+sub true`. In 10 of the 20 starts one scheduler was used for 35 % of the time or less,
and mostly it did not run at all. It was asleep beside a full queue, and nobody woke it.

The cause is a mark that is set at one moment and trusted at another. This page explains how a scheduler can be
forgotten in this way, how one more store prevents it, and why the correction made a second rule necessary.

## What was replaced

The algorithm for sharing work is the same in both runtimes: *work stealing* by schedulers that have nothing to do,
and wake-ups by those that have too much.

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| How a busy scheduler finds a sleeping one | it looks through the run queues for one with the mark "empty" | the same |
| When a scheduler sets this mark | before it looks for something to steal | before, and again after a search without success, under the lock of its queue |
| What can go wrong | the mark is lost during the search, and the scheduler sleeps unseen | nothing: a sleeping scheduler is always marked |
| Balancing of use (`+sub true`) | moves a woken process to a scheduler that is marked as empty | the same, except when the process will run next where it is |
| Work | O(1) for the mark | O(1); in the measurements below the instructions per operation differ by one |
| Starts in which a scheduler hardly ran | 10 of 20 | 0 of 20 |
| Cost | | none was measured |

## How a sleeper is found

A scheduler whose run queue is empty first tries to help itself. It looks at the queues of the others, and when it
finds one with work it steals from it: half of the processes of the highest priority there, at least one and at most
100, or a port if there are no processes. If there is nothing to steal, it goes to sleep.

From then on somebody else has to wake it. When the queue of a busy scheduler grows, that one looks for a sleeper.
It does not want to take the lock of every run queue for this, so each queue has a mark that can be read without a
lock: "empty" or "not empty". A scheduler with an empty queue is asleep or looking for work, and to wake it is right
in both cases. A scheduler with a non-empty queue must be awake, since it has work of its own.

This is a good and cheap rule, if the mark is right. Whoever puts a process into a queue sets it to "not empty", and
the scheduler itself sets it back to "empty" when it runs out of work.

## How a mark gets lost

OTP sets the mark to "empty" at the beginning of the search. While a scheduler searches, it must release the lock of
its own queue, because it needs the locks of others. In this short time three schedulers can meet in the following
way:

```mermaid
sequenceDiagram
    participant A as Scheduler A
    participant Q as Queue of A
    participant B as Scheduler B
    participant C as Scheduler C
    A->>Q: mark as empty, release the lock
    Note over A: looks for something to steal
    B->>Q: put a process in, mark as not empty
    Note over B: A is awake, no wake-up needed
    C->>Q: steal the process
    Note over Q: no process, still marked as not empty
    A->>Q: take the lock: the queue is empty
    Note over A: goes to sleep
```

Nobody has made an obvious mistake. B was right not to wake A, because A was awake. C has taken a process, and does
not touch the mark of a queue that is not its own. A looks into its queue before it goes to sleep, and the queue is
really empty. But A now sleeps with the mark of a scheduler that has work.

From this moment every search for a sleeper passes A by. Only something that belongs to A itself wakes it, such as a
message to a process that ran there last. By default the regular balancing of the run queues also moves processes
to A sooner or later, so the fault heals. With `+sub true` it does not, because this kind of balancing only moves
processes to queues that are marked as empty.

## Setting the mark where it is needed

What the others need to know is "A sleeps", not "A has begun to search". So the mark has to be right at the moment
when A goes to sleep. Arinsal sets it a second time there: A comes back from its search, takes the lock of its queue,
finds the queue empty, and marks it as empty again.

This is only correct because of the lock. A keeps it until it has announced that it sleeps. Nobody can put a process
into the queue between the mark and the announcement. Whoever comes later sets the mark to "not empty", sees that A
sleeps, and wakes it.

Everything else is as in OTP: which queue is searched first, how much is stolen, when another scheduler is woken, and
what `+sub`, `+scl` and `+swt` do.

## Processes that take turns

There was a second effect. With the wrong mark, the balancing of `+sub true` had often been switched off by accident.
With the right mark it worked, and that made some programs slower.

The option `+sub true` spreads the load evenly over all schedulers. A process that is woken on a busy scheduler goes
to one whose queue is marked as empty, and that scheduler is woken. Now let two processes send each other a message
in turn, one of them bound to scheduler 1 with `spawn_opt(..., [{scheduler, 1}])`. The bound process wakes its
partner, and the partner is moved to an idle scheduler. Then the bound process waits. Its scheduler has no work any
more, looks for something to steal, and steals the partner back, mostly before the other scheduler is up. That one
finds nothing and goes to sleep again. Up to a fifth of the round trips went this way.

The balancing sees a busy scheduler, but its work is just about to end. So Arinsal does not move a process for the
balance of use if it will run next on the scheduler that wakes it. That is the case when

- nothing else waits in the queue there,
- the process that wakes it has no more messages, so it will soon wait itself, and
- the last run of the woken process was short, under 14 reductions, as in
  [Waking a process next to its waker](wake-affinity.md).

The rule only applies where the balance of use decides. A queue that goes out of use is evacuated as in OTP, and all
other moves are as in OTP too. Work that one process hands to 8, 64 or 1,000 others, by spawning them or by a
message, with runs of 5 and of 20,000 reductions, takes the same time and CPU time with and without the rule.

## What a program can notice

A node uses its cores more evenly. Which scheduler runs a process was never specified, and the meaning of all
options is the same.

## Measurements

A node with `+S 4:4 +sub true` answers requests of 1 ms of work on 6 loopback connections, so there are always
processes waiting. The table shows how much the least used scheduler was used within one second, for 20 starts of
each runtime. The machine had other work at the same time.

| Runtime | Starts with 35 % or less | Other starts |
|---|---:|---|
| OTP 29.1.1 | 10 | 62 to 93 % |
| Arinsal, mark set once | 10 | 73 to 91 % |
| Arinsal, mark set again | 0 | 77 to 94 % |

In most of the starts in the first column that scheduler did not run at all.

The change is only on the way to sleep. User instructions per operation, with `+sub true`:

| Operation | OTP 29.1.1 | Mark set once | Mark set again |
|---|---:|---:|---:|
| `gen_server:call/2` | 10,778 | 6,273 | 6,274 |
| message to a process and back | 5,421 | 3,400 | 3,401 |
| spawn a process that exits | 5,915 | 5,069 | 5,070 |
| `gen_tcp` send and receive | 18,886 | 4,031 | 4,030 |

A ping between two processes, one of them bound to scheduler 1, `+S 8 +sub true` on 4 hardware threads, medians of 5
starts (3 in the second column):

| | OTP 29.1.1 | Mark set once | Mark set again | And the rule for turns |
|---|---:|---:|---:|---:|
| round trips per second | 2,291,373 | 3,980,823 | 2,345,505 | 3,974,355 |
| CPU time per round trip, ns | 436 | 251 | 711 | 251 |
| round trips with the unbound process on scheduler 1 | 100 % | 99 % | 90 % | 100 % |

OTP shows no loss here either, but only because its balancing is switched off by the lost mark, not because it
balances at a lower price.

## Summary

- Busy schedulers find sleeping ones by a mark on their run queue. If the mark is wrong, a scheduler can sleep for as
  long as the node is busy.
- The mark gets lost when a process is put into the queue and stolen again while the owner is searching elsewhere.
- Setting the mark again under the lock, just before the sleep, closes the gap.
- With a right mark the balancing of `+sub true` really works, and then it must not separate two processes that
  take turns.

## For those who change this code: the lock and the tests

The mark is set at the end of the search in `erl_process/run_queue_ops.rs` (`end_try_steal_task`), the counterpart
of the last lines of `try_steal_task` in `erl_process.c`. The lock of the queue is held from there until the
scheduler has published that it sleeps (`scheduler_wait`). A change that releases it in between brings the fault
back.

The rule for turns is `takes_turns_with_waker`. It is asked before the use of the two schedulers is read, and after
the moves that must take place: evacuation, and queues that are inactive.

Tests in `crates/vm/tests/process`: `no_scheduler_sleeps_beside_waiting_processes` and
`processes_that_take_turns_stay_on_one_scheduler` in `sched_asleep.rs`, and
`work_queued_beside_a_scheduler_that_goes_to_sleep_runs` in `sched_mark_stress.rs`.
