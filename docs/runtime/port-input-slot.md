# The input event of an idle port

When a packet arrives for a socket that waits, one single thing has to happen: the driver of the socket has to read it.
There is nothing to decide and nothing to put in order. Nevertheless the runtime makes a task for it, puts the task
into a queue, puts the port into another queue, and gives the memory of the task back later, when it is certain that no
other thread looks at it any more. This takes about 11 atomic instructions for each packet.

Arinsal needs 5, because it keeps the event in the port itself when the port has nothing else to do.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Representation of an input event | an allocated task in the queue of the port | one word in the port, if the port has no other work; otherwise a task as in OTP |
| Synchronisation | the lock of the port's queue, and the state of the task | *compare-and-swap* on the word |
| Cancelling an event | the task is marked as aborted | the word is taken out |
| Memory | one task per event, freed after thread progress | none |
| Atomic instructions per event | | 5, and about 11 with a task |
| Echo over loopback, `{active, true}` | 18,773 instructions per message | 11,471; 12,356 with a task |
| Cost | | one word in each port; two forms of the same event |

## Why an event is a task

A port handles its events and signals in the order in which they were scheduled. Data can arrive while three processes
have just asked the port to send something and a fourth wants to close it. OTP therefore turns everything into tasks,
and each port has a queue of them. When the poller finds a socket readable, it allocates a task, puts it at the end of
the queue, and puts the port into a run queue. The scheduler that runs the port takes the whole queue and executes
one task after the other.

An event can also be cancelled. If a process sets the socket to `{active, false}` after the poller has seen the data
and before the port has run, the data must stay in the socket. So the descriptor of the socket keeps a reference to
the task. This has a consequence for the memory: while one scheduler executes the task, another thread may
just be following this reference in order to cancel it. The task can only be freed when no thread can
still have it. OTP waits for this with [thread progress](thread-progress.md).

All this is needed for a port with several things to do. A port that serves a socket mostly has just one.

## One word instead of a queue

With a single event there is no order to keep. What remains is to say *that* there is an event, and for which
descriptor. One word in the port can do this. It is empty, or it points to the state that the runtime keeps for the
descriptor.

The word also answers the question who may handle the event. Whoever takes it out owns the event:

- The poller puts the event into the empty word with a compare-and-swap. A second compare-and-swap on the flags of
  the port says that the port has input and stands in a run queue.
- The scheduler that runs the port exchanges the word for an empty one. If it finds the event, it lets the driver
  read.
- A thread that cancels the event takes it out of the word in the same way. The scheduler then finds nothing and
  goes on.

The word can be taken only once, so an event is executed or cancelled, never both. No memory was allocated,
so none has to wait for thread progress.

## When something else comes in between

The word is used only if the port is completely idle: it is in no run queue, no scheduler executes it, it has no tasks of
any kind, it is not closing, and `erlang:system_profile/2` does not watch `runnable_ports`. In all other cases the event becomes
a task at the end of the queue, as in OTP. So everything that was there before the event is also handled before it.

But the port could get a task between the two steps of the poller. Then the second compare-and-swap fails, because the
flags have changed. The poller takes the event back out of the word and queues it as a task. If the word is already
empty, somebody else has taken the event over, and there is nothing left to do.

What comes after the event is executed after it. The scheduler clears the mark "has input" in the same step in which it
marks the port as executing. If the mark was set, the port had no task when the event came, so the event goes first.

## What it costs

A port that is kept busy by several processes takes the way of OTP most of the time. In a test with 3,000 packets to such
a port, about three quarters of the events became tasks. Output and timer events are always tasks. The gain is
therefore largest for a program in which each socket belongs to one process.

## What a program can notice

Nothing but the time. Order, reductions, `erlang:port_info/2`, the run queue lengths of `erlang:statistics/1`, and the
number of events that a scheduler takes from the poll set are those of OTP. The trace flag `running_ports` reports `in`
and `out` with the same values. No message arrives from a port after `gen_tcp:close/1` has returned. A crash dump
shows a port with such an event as having tasks.

## Measurements

AMD Ryzen 7 9700X (x86-64), interleaved runs, instructions and cycles in user mode. "Before" and "Now" differ only in
this change.

| Workload | OTP 29.1.1 | Before | Now |
|---|---:|---:|---:|
| echo over loopback, `{active, true}`, one scheduler, instructions per message | 18,773 | 12,356 | 11,471 |
| the same, cycles | 8,508 | 5,880 | 5,430 |
| TCP proxy, 4 schedulers, CPU per transaction | 13.43 µs | 10.75 µs | 10.61 µs |

## Summary

- An event is a task because a port may have several things to do in a certain order, and because an event can be
  cancelled.
- A port with nothing else to do needs no order. One word holds the event, and whoever takes it out owns it.
- As soon as there is anything else, the event is a task as in OTP.

## For those who change this code: two words, and tests

The descriptor learns where its event is before the event goes into the word, because from then on another thread may take the
event and clear this reference. Taking back a cancelled event compares the word with the descriptor's own, so it never
removes the event of another one.

The event goes into the word before the flags are changed, and a port that ends sets its "exit" flag before it
looks into the word. Both change the same flag word, so one of them sees the other: either the poller takes the event
back, or the cleanup of the port finds it and reports it as stale, as OTP does with the tasks left in its queue. A
cancelled event leaves the port in its run queue. The port then runs without work, as it does in OTP with an aborted
task.

`crates/vm/tests/inet/inet_port_exec.rs` compares with OTP 29.1.1. `port_input_keeps_order_behind_other_tasks` there is
the test with 3,000 packets; others cancel an event or close the port while one is under way, and compare the trace and
profile messages. `crates/vm/tests/ports/port_input_slot.rs` drives a small driver that cancels, selects again and
closes while events arrive, also with several poll threads, and checks that no byte is lost and that no event comes after its
cancellation.
