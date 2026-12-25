# The input event of an idle port

A port handles its events and signals in the order they were scheduled, and an event can be cancelled until it is handled. OTP 29.1.1 makes each event a port task for this. When the poller finds a socket readable, it allocates the task, links it from the descriptor's select state, puts it in the port's task queue, and puts the port in a run queue. The scheduler that runs the port moves the queue to a private list, executes the task, and gives its memory back after a thread progress period, because another thread may still be trying to cancel it.

A port that serves a socket usually has nothing else to do at that moment, and then there is nothing to put in order. Arinsal keeps the event in the port itself: one word that names the descriptor's select state. It can be cancelled in the same way, and no memory has to be allocated or given back.

## What stays the same

- **Order.** An event is kept in the port only when no task is ahead of it, and everything scheduled later is executed later.
- **Trace events.** `running_ports` reports `in` and `out` with the same values. With `runnable_ports` profiled, the ordinary path sends its messages.
- **Reductions**, `port_info/2`, `statistics/1` run queue lengths, and the limit on the number of events a scheduler takes from the poll set.
- **Close and cancel.** No message arrives from a port after `gen_tcp:close/1` returned, and data of a cancelled event stays in the socket.

A crash dump shows a port with such an event as having tasks.

## When it applies

The word is used when the port is not in a run queue, not executing, not exiting, has no tasks of any kind, and `erlang:system_profile/2` does not watch `runnable_ports`. In every other case the event becomes an allocated task at the end of the port's queue, as in OTP. A port that is busy with commands from several processes takes that path most of the time.

## How it works

- The poller stores the event with a compare-and-swap, then marks the port as having input and as being in the run queue with a second one. If the port got other work in between, the event is taken back and queued as a task.
- The scheduler that executes the port clears the mark in the same step in which it marks the port as executing, and takes the event out of the word. The input comes before tasks that were queued after it.
- `driver_select/4` cancels an event by taking the word. Whoever takes the word owns the event, so it is executed or cancelled, never both. The scheduler finds an empty word and goes on.
- A port that closes with an event in the word reports it as stale, as OTP does with the tasks left in its queue.

Output and timer events are always ordinary tasks.

## Measured effect

Ryzen 7 9700X (Zen 5), interleaved runs. "Before" and "After" differ only in this change. An event needs 5 locked instructions instead of about 11.

| Workload | OTP 29.1.1 | Before | After |
|---|---:|---:|---:|
| echo over loopback, `{active, true}`, one scheduler, instructions per message | 18,773 | 12,356 | 11,471 |
| the same, user cycles | 8,508 | 5,880 | 5,430 |
| TCP proxy, 4 schedulers, CPU per transaction | 13.43 µs | 10.75 µs | 10.61 µs |

Tests: `crates/vm/tests/inet/inet_port_exec.rs` against OTP 29.1.1. `port_input_keeps_order_behind_other_tasks` sends 3,000 packets to a port that other processes keep busy, where about three quarters of the events are queued as tasks and the rest stay in the port. Others cancel an event or close the port while one is under way, and compare the trace and profile messages. `crates/vm/tests/ports/port_input_slot.rs` drives a small driver that cancels, reselects and closes while events arrive, and checks that no byte is lost and no event comes after its cancellation.
