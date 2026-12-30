# Signals delivered by their sender

Everything one process does to another is a signal in Erlang: a message, a monitor, a link, an exit. A signal is not
carried out by the process that sends it. It goes into a queue, and the receiver carries it out when it runs. So when
we link to a process that waits in a `receive`, and then remove the link again, the runtime queues two signals, wakes
that process, lets it add a link to its own data and take it out again, and gets an acknowledgement back. On OTP
29.1.1, `link/1` and `unlink/1` together execute 2,610 instructions this way, and the program of the receiver never
notices any of it.

In Arinsal they execute 1,316, because the sender does the work itself when it can prove that nobody would see the
difference. This page explains when that is so, and what follows from it for messages, for aliases and for the memory
of idle servers.

## What was replaced

The queue is still there, and works as in OTP. What is new is a way around it for receivers that wait.

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Who carries out a signal | always the receiver (message passing in the strict sense) | the sender, if the receiver waits and no signal is ahead; otherwise the receiver |
| Data structure | three linked queues per process: *outer* for the senders, *middle* for fetched signals, *inner* for messages that `receive` looks at | the same three; a sender may append to the inner one |
| Protection | lock of the outer queue for senders, main lock for the receiver | the sender takes the main lock of the receiver, without waiting for it |
| Work for a monitor or link | allocate a signal, queue it, wake the receiver if it sleeps, schedule it, fetch, dispatch, update the list or tree | allocate a signal, take the lock, update the list or tree |
| Unlink | two signals: the request and its acknowledgement | both halves are removed at once |
| `gen_server:call/2`, one scheduler | 4,151 cycles | 3,302 cycles, and 4,051 without this change |
| `link/1` and `unlink/1` | 503 cycles | 246 cycles, and 474 without this change |
| Cost | | reductions are counted a little lower, so time slices can end at another place |

## Why the receiver does the work

Letting every process change only its own data is a good rule. The receiver may be running at this moment on another
core, in the middle of a garbage collection or of a walk through its own links. With a queue, nobody has to know. The
sender needs the lock of the queue only for the short time in which it appends one element.

The queue also gives Erlang its *signal order*: signals from one process to another arrive in the order they
were sent. Suppose a process sends an exit signal and then asks `is_process_alive/1`. The answer must take the exit
into account, and with one queue for everything it does.

OTP uses this design with care. When a process sets a monitor, its scheduler holds the signal back for a moment. If
the next signal goes to the same receiver, as in `gen_server:call/2`, both are put into the queue together, under one
lock. A receiver that is woken for a request finds the monitor with it.

But look at what a complete call sends. With a timeout, `gen_server:call/2` consists of four signals:

| Signal | What OTP does | What has to happen |
|---|---|---|
| monitor of the server | queued together with the request | one element is added to a list of the server |
| request | fetched from the outer queue by the server | a message for the server |
| reply, sent to an alias of the client | queued as a signal; the client looks the alias up and turns the signal into a message | a message for the client |
| demonitor | queued, and wakes the server | one element is removed from the list of the server |

The last line is the expensive one. The server has answered and has gone to sleep. Now it is put into a run queue and
scheduled, fetches its queue, handles one signal and goes to sleep again, all to take one element out of a list.

## A waiting receiver has nothing to protect

The rule has two reasons, that the receiver might be using its data and that something might be ahead in the queue.
In our example neither is true. The server waits, so nobody uses its data, and its main lock, which it holds whenever
it runs, is free. Its queue is empty, so there is nothing to put in order. If it were woken for the
demonitor, this would be the first thing it does.

So the client may as well do it. It takes the main lock of the server, checks that the server waits and that no
signal is ahead, removes the monitor from the list, and releases the lock. For everybody else this looks as if the
server had been very quick. In the literature on concurrent data structures, doing a step that belongs to somebody
else is called *helping*.

```mermaid
sequenceDiagram
    participant C as Client
    participant S as Server (waits)
    C->>S: take the main lock
    C->>S: add the monitor to its list
    C->>S: append the request to its inner queue
    C->>S: release the lock and make it runnable
    Note over S: runs, finds the request at once
    S->>C: take the main lock, look the alias up
    S->>C: append the reply to its inner queue
    S->>C: release the lock and make it runnable
    Note over S: waits again
    C->>S: take the main lock
    C->>S: remove the monitor from its list
    C->>S: release the lock
    Note over S: sleeps on
```

The sender never waits for the lock. If it is taken, or if the receiver is found in any other state, the signal goes
through the queue. The two ways can be mixed freely, as long as the order is right. That is the next question.

## The order of signals

A signal may only be carried out directly if every earlier signal of the same sender has been carried out. The state
word of the receiver shows whether signals wait in the outer or in the middle queue. The sender set these bits itself
when it queued something earlier, so it cannot miss its own signals. If a signal other than a message is waiting, the
new one goes behind it into the queue.

Messages are a special case, because a program can leave them in the queue for as long as it likes. A
monitor, a link or an exit does not wait for a `receive`: the receiver carries it out when it finds it, also when a
thousand messages are ahead. So waiting messages need not stop a sender that sets a monitor.

A message, in turn, must stay behind all earlier messages. When the outer queue holds no message, all earlier ones
are in the inner queue already, and the new one can be appended there. That is where the next `receive` looks, so
the receiver does not have to fetch anything. When there is a message in the outer queue, the new one goes behind
it.

## Replies to an alias

Since OTP 24 a reply goes to an *alias*, a reference that stops working when the client gives up. This is what
prevents a late reply from arriving after a timeout. Whether an alias is still active is known only to
its owner, so OTP sends the reply as a special signal, and the owner decides.

If the owner waits, the sender can look the alias up under the lock. An active one takes the reply as an ordinary
message, and for an inactive one the message is dropped, as in OTP. An alias may also end with the first reply
(`reply` and `reply_demonitor`). Then the sender takes it out before it appends the message. If a monitor of
the sender itself belongs to it, both halves of that monitor go with it, and the demonitor signal is not needed at
all.

## A collection that would not take place

A saved wake-up can have a consequence that is easy to overlook. While a server handles a request, terms can end up
in fragments outside its heap. When it goes to sleep in this state, a garbage collection is due, but OTP only does
it when the process is scheduled in the next time. For many servers this next time is the demonitor of the client.
The wake-up that seemed so useless cleans up the server.

If the client removed the monitor itself, the server would sleep on with its garbage. The next request would then
already be in its queue when the collection comes, count as live data, and lead to a larger heap. With 100,000 small
servers that had answered 20 calls each, one server took 13,692 bytes instead of 10,650.

A receiver with a collection due is therefore woken through the queue, as in OTP. An ordinary message needs no such
rule, since it wakes the receiver anyway. One case is left: a reply that ends the monitor of its own sender leaves no
signal that could wake the server later. The server remembers that it has sent such a reply, and when it leaves
its scheduler to wait with a collection due, it is collected right there.

## Where the queue is still used

The sender carries out a signal itself only if the receiver

- does not run, neither on a normal nor on a dirty scheduler, and is not exiting;
- has no signal other than messages waiting;
- has no parallel signal buffers, which an off-heap message queue gets when many processes send to it at once;
- is not traced, and the system profiler does not watch processes;
- has no collection due, except for an ordinary message and a monitor sent just before it.

For a busy receiver the queue is the normal way. Signals to ports and to other nodes always use the protocol of OTP,
and an exiting process always takes the queue, so that `DOWN` and `EXIT` messages arrive exactly once and with the
right reason, or with `noproc`. Each kind of signal has some conditions of its own:

| Signal | Done by the sender | Left to the queue |
|---|---|---|
| message | appended to the inner queue; the receiver is woken as usual | the receiver is suspended or has an off-heap queue, a message waits in the outer queue, several messages are sent at once, or a `long_message_queue` limit is set |
| message to an alias | as described above | an alias with the option `priority`; one that ends with the reply and belongs to a monitor of another process, a port or a remote process; a sender that is traced or has signals to handle itself, if its own monitor would end; a sequential trace token |
| monitor, demonitor | the half of the receiver is added or removed; the receiver sleeps on | |
| link | the half of the receiver is added | the sender is traced with `set_on_link` or `set_on_first_link` |
| unlink | both halves are removed together | the caller has signals to handle itself, or the link has the option `priority` |

The conditions about the sender's own signals have one reason. In OTP the end of such a monitor or link comes back
to the sender as a signal, behind everything the receiver had sent before. If something is still on the way, that
order must be kept.

## A process that asks about itself

`process_info(self(), messages)` has to see all signals that were sent before the call. OTP lets the process send
itself a *flush* signal, and handles the queue until that signal comes up. When a look at the queue shows
only messages, there is nothing to wait for, and Arinsal sends no flush signal.

There is also a fault in OTP 29.1.1 at this place, which Arinsal does not have. While a process handles its queue up
to the flush signal, it takes no new signals from outside. OTP keeps to that even after the signal was reached,
until the call that asked for it goes on. If one of the signals before it has suspended the process, the call does
not go on, and the `resume` or `exit` that could end this is never seen. The process hangs, cannot be killed, and
keeps a scheduler busy. Arinsal takes new signals again as soon as the flush signal is reached.

## What a program can notice

Results, the order of signals, exit reasons and the answers of `process_info/2` for `message_queue_len`,
`messages`, `monitors`, `monitored_by` and `links` are those of OTP. Trace events are too, with one exception
described below. The differences are in the accounting.

- **Reductions.** A receiver is not charged for work it did not do. OTP charges 4 reductions for every look at the
  queue: one look when a `receive` finds nothing and waits, and one when a message wakes the process. In Arinsal a
  look that fetches nothing is free. A receiver is also not charged for the signals its senders have carried out,
  nor for a flush signal (1 reduction) that was not needed. No single operation is charged more than in OTP.
- **The end of time slices.** A process that was charged less has more of its slice left, so the slice ends at a
  later step of the program. This can also change what a garbage collection costs, because both runtimes charge a
  collection at most the reductions left in the slice. Where OTP cuts it to 100, Arinsal cuts it to 104 if the
  process saved one look before. Between two points of a program the count can therefore even be higher than in OTP.
  If both had used the same number before, it is the same.
- **`receive` trace events at the end of a process.** A process that ends with messages it never received reports
  only those that it had fetched from the outer queue. How many these are depends on where its last slices ended, in
  OTP as well, so the number can differ.
- **Crash dumps.** `Memory` of a process includes 88 bytes for each signal that waits. A monitor or link that was
  carried out at once does not wait.
- **Scheduler statistics.** A process sleeps on where OTP wakes it for a monitor or a link.

## Measurements

AMD Ryzen 7 9700X (x86-64), medians of interleaved runs. "With the queue" is Arinsal without this change. One
scheduler, per operation:

| Operation | Instructions: OTP | With the queue | Now | Cycles: OTP | With the queue | Now |
|---|---:|---:|---:|---:|---:|---:|
| `gen_server:call/2` | 10,919 | 11,105 | 9,140 | 4,151 | 4,051 | 3,302 |
| a call in which the server links to the client and unlinks again, as a pool does | 9,815 | 9,704 | 7,185 | 3,341 | 3,305 | 2,224 |
| `link/1` and `unlink/1` | 2,610 | 2,556 | 1,316 | 503 | 474 | 246 |

Replies that end their alias were added later and measured on their own. Here "with the queue" means that only
these replies use it:

| Operation | Instructions: OTP | With the queue | Now | Cycles: OTP | With the queue | Now |
|---|---:|---:|---:|---:|---:|---:|
| call with `alias([reply])` | 8,607 | 7,089 | 5,681 | 3,147 | 2,600 | 1,841 |
| call with a monitor, `{alias, reply_demonitor}` | 9,185 | 7,067 | 5,541 | 3,304 | 2,552 | 1,771 |

Four schedulers, three runs each, µs of CPU time. The machine had other work (load 14 to 35 on 16 hardware threads),
so the state with the queue was measured in two sets of runs, and both are given:

| Load | Per | OTP | With the queue | Now |
|---|---|---:|---:|---:|
| 64 pairs that ping each other | message | 0.546 | 0.297 and 0.296 | 0.269 |
| one small server, many clients | message | 0.607 | 0.432 and 0.436 | 0.396 |
| TCP proxy | transaction | 20.5 | 17.9 and 17.1 | 16.0 |

An operation that sends nothing to another process, such as a message to `self()`, costs the same as before.

## Summary

- A queue lets a process change only its own data. That is needed when the receiver runs or when signals wait.
- If the receiver waits and no signal is ahead, the sender can take its lock and do the same step with the same
  result. A process that sleeps then sleeps on.
- Messages go straight to the place where `receive` looks for them, and replies to an alias are ordinary messages.
- A wake-up can have a useful side effect. A process with a collection due is therefore still woken.
- What changes for a program is the accounting: fewer reductions, and time slices that end a little later.

## For those who change this code: order, trace and tests

**The barrier.** The receiver sees a message in its inner queue because it takes the main lock that the sender has
released. A receiver that is about to wait and a sender that has just appended a message meet in the state word: see
[Receiving and switching on one state word](process-locks.md). The litmus test `private_message` in `tools/litmus`
shows that a message is not missed, and with `private_message-no_unlock_release` that it would be without
the release.

**The tests before the lock.** The sender reads the state of the receiver first and tries the lock only if the state
allows it, so that the lock word of a running receiver stays in its own cache. Under the lock it reads the state
again. Signals in parallel buffers do not always show in the state word, so a receiver that has buffers takes the
queue.

**Receive events.** In OTP a `receive` trace event is sent when a message is taken from the outer queue. The runtime
therefore counts the messages at the end of the inner queue that a sender has appended and the receiver has not
looked at yet. When receive tracing starts, they go back to the outer queue and are reported as in OTP. A limit for
`long_message_queue` that `erlang:system_monitor/2` sets later does the same. Whatever makes OTP fetch the queue
ends the count: a `receive`, a garbage collection, `process_info/2`, `is_process_alive/1`. A process that is only
marked `sensitive` does not count as traced.

**Tests.** `crates/vm/tests/process/direct_signals_differential.rs` runs each kind of signal against OTP 29.1.1 with
receivers that wait, run, are suspended, are traced or exit. `sig_flush_differential.rs` and `suspend_in_flush.rs` in
the same directory cover the flush signal, and `tools/sig_fuzz` runs random
processes that send each other signals, and checks the rules of signal order on OTP and on Arinsal.
