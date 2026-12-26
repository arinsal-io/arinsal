# Signals delivered by their sender

Everything one process does to another is a signal in Erlang: a message, a monitor, a link, an exit. Signals between two processes arrive in the order they were sent, and they take effect between the steps of the receiver, never in the middle of one. OTP 29.1.1 ensures both with a queue: the sender puts the signal there, and the receiver fetches and handles it when it runs. That works for every receiver, whatever it is doing.

A receiver that does not run and has only messages waiting would handle a new monitor or link first of all. Nobody else uses its data at that moment, and the lock it holds while it runs is free. In this state the sender takes the lock and does the receiver's step itself, with the same result. In every other state the signal goes through the queue, as in OTP.

## Why

A `gen_server:call/2` sends a monitor, a request, a reply to an alias and often a demonitor. In OTP each of them takes the queue lock of the receiver, sets state bits, and is later moved between queues and dispatched by the receiver. A monitor alone wakes a process that has nothing else to do. Most of these receivers are idle, and then there is nothing the queue has to put in order.

## What stays the same

- **Order.** A signal is applied directly only when no signal is ahead of it, so the signals between two processes keep their order, also between messages and other signals. Messages are never ahead of a monitor, link or exit in a way a program can see: those signals do not wait for a `receive`.
- **Exits.** An exiting process always takes the queue, so `DOWN` and `EXIT` messages arrive exactly once, with the same reason, or `noproc`.
- **`process_info/2`.** `message_queue_len`, `messages`, `monitors`, `monitored_by` and `links` give the same answers.
- **Trace events.** A traced receiver uses the queue. A `receive` event is sent when the receiver takes a message from the outer queue. The runtime therefore counts the messages that a sender appended and the receiver has not looked at yet. When receive tracing starts, they go back to the outer queue and are reported as in OTP. Whatever makes OTP fetch the queue ends the count: a `receive`, a garbage collection, `process_info/2`, `is_process_alive/1`.
- **`erlang:system_monitor/2`** with `long_message_queue`: messages appended before the limit was set go back in the same way.
- **Other receivers.** Messages to a suspended process or to one with an off-heap message queue, and all signals to ports and to other nodes, are sent as in OTP.

## Observable differences

- Reductions. A receiver is not charged for a look at an empty queue, or for handling a signal it did not have to handle. OTP charges 4 reductions for every look: one when a `receive` finds nothing and waits, and one when a message wakes it. The count is lower than in OTP by 4 for each of these looks that fetches nothing, by the cost of each signal its sender applied, and by 1 for each flush signal that was not needed. No single operation is charged more than in OTP.
- Where time slices end. A process that was charged less so far has more of its slice left, so the slice ends at a later step of the program. This can also change what a garbage collection costs: both runtimes charge a collection at most the reductions left in the slice. A collection at the end of a slice that OTP cuts to 100 reductions is cut to 104 here if the process skipped one look before. The reductions between two points of a program can therefore be higher than in OTP. With the same number of reductions used before, they are equal.
- `Memory` of a process in a crash dump. OTP adds the size of a queue entry for every signal that waits to be handled. A monitor or link that was applied at once no longer waits, so the value is lower by that entry, 88 bytes each.
- A process may stay asleep where OTP wakes it for a monitor or a link. This shows only in scheduler statistics.

## When it applies

The sender tries the main lock of the receiver, without waiting for it. With the lock held, the receiver must

- not be running, on a normal or a dirty scheduler, and not be exiting;
- have no signal other than messages waiting to be handled;
- have no parallel signal buffers, which an off-heap message queue gets when many processes send to it at once;
- not be traced, and the system profiler must not watch processes;
- have no garbage collection due, except for a message, which wakes the receiver anyway.

Otherwise the signal goes through the queue. That is the common case for a busy receiver.

## What the sender does

| Signal | What happens at once |
|---|---|
| message | It is appended to the message queue the receiver reads, and the receiver is woken as usual. This needs an on-heap message queue, a receiver that is not suspended, no message in the outer queue, and no `long_message_queue` limit. |
| message to an alias | An active alias takes it as an ordinary message. A message to an inactive alias is dropped, as in OTP. An alias that the message itself ends (`reply`, `reply_demonitor`) is taken out first. If it belongs to a monitor of the sender, both halves of that monitor go with it. An alias with the `priority` option, or one that belongs to a monitor of another process, a port or a remote process, is left to the receiver. So is a monitor of a sender that itself has signals to handle, because the end of the monitor is a signal behind those. |
| monitor, demonitor | The receiver's half of the monitor is added or removed. The receiver is not woken. |
| link | The receiver's half of the link is added. A sender traced with `set_on_link` uses the queue. |
| unlink | Both halves are removed together. In OTP the receiver removes its half later and acknowledges that with a signal of its own. If the caller itself has signals to handle, or the link has the `priority` option, the queue is used. |

### Collections that a wake-up starts

A process can end its turn with more words in heap fragments than its heap has free. A server that updated its state after the last check for space is in that position. OTP collects such a process when it is scheduled in the next time, and the signal that does it is often a mere demonitor: the client took the reply and drops its monitor. If the sender removed the monitor itself, the server would sleep on. The next request would then be on its queue before the collection, count as live data, and lead to larger heaps: 13,692 instead of 10,650 bytes for each of 100,000 small servers after 20 calls.

So a receiver with a collection due takes the queue, is woken and collected as in OTP. A reply that ends the monitor of its own process (`{alias, reply_demonitor}`) leaves no signal to send later. The process that replied remembers this until it leaves the scheduler, and is collected then if it goes to sleep with a collection due.

A process that has to see its own earlier signals first, for example in `process_info(self(), messages)`, sends itself a flush signal in OTP and handles its queue up to that signal. When a look at the queue finds only messages, there is nothing to wait for and no flush signal is sent.

## Suspended while it handles its own signals

While a process handles its queue up to the flush signal, it takes no new signals from outside. OTP 29.1.1 keeps to that even after the flush signal was reached, as long as the call that asked for it has not gone on. If one of the handled signals suspended the process, the `resume` or `exit` that would end the suspension is never seen: the process hangs, cannot be killed, and keeps a scheduler busy. Arinsal takes new signals again as soon as the flush signal is reached.

## Measured effect

Ryzen 7 9700X (Zen 5). "Before" and "After" differ only in this change. Runs were interleaved and medians are given.

One scheduler, per operation:

| Benchmark | Instructions before | After | OTP 29.1.1 | Cycles before | After | OTP 29.1.1 |
|---|---:|---:|---:|---:|---:|---:|
| `gen_server:call/2` | 11,105 | 9,140 | 10,919 | 4,051 | 3,302 | 4,151 |
| checkout: call with a link and an unlink by the server | 9,704 | 7,185 | 9,815 | 3,305 | 2,224 | 3,341 |
| `link/1` and `unlink/1` | 2,556 | 1,316 | 2,610 | 474 | 246 | 503 |

Four schedulers, three runs each, with other work on the machine (load 14 to 35 on 16 hardware threads). The state before was measured in two sets of runs, and both are given:

| Benchmark | Unit | Before | After | OTP 29.1.1 |
|---|---|---:|---:|---:|
| 64 pairs that ping each other | CPU per message, µs | 0.297, 0.296 | 0.269 | 0.546 |
| one small server, many clients | CPU per message, µs | 0.432, 0.436 | 0.396 | 0.607 |
| TCP proxy | CPU per transaction, µs | 17.9, 17.1 | 16.0 | 20.5 |

A later change let the sender end an alias with its reply. One scheduler, per operation:

| Benchmark | Instructions before | After | OTP 29.1.1 | Cycles before | After | OTP 29.1.1 |
|---|---:|---:|---:|---:|---:|---:|
| call with `alias([reply])` | 7,089 | 5,681 | 8,607 | 2,600 | 1,841 | 3,147 |
| call with a monitor, `{alias, reply_demonitor}` | 7,067 | 5,541 | 9,185 | 2,552 | 1,771 | 3,304 |

An operation that does not send to another process, such as a message to `self()`, costs the same as before.
