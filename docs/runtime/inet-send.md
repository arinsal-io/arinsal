# A TCP send with a synchronous answer

`gen_tcp:send(Socket, Data)` looks like a function that writes to a socket and returns the result. On OTP 29.1.1 it
is a conversation. The process asks the socket to send, then waits in a `receive` until the socket has answered with a
message. For 100 bytes this takes 11,456 instructions, not counting those of the operating system. Most of them are
not spent on the data, but on asking, on answering, and on making sure that the answer cannot be lost or mixed up with
another one.

And yet the answer is nearly always known before the process begins to wait. In Arinsal such a send returns it
directly, and takes 898 instructions.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| How the result reaches the caller | request and reply by messages, matched by a unique reference | the return value of the call (*synchronous completion*) |
| What protects the caller from a port that closes | a monitor of the port | the lock of the port, which the caller holds |
| Steps of `prim_inet:send/3` | monitor, encode the reference, command, `receive`, demonitor | one operation |
| What the caller's heap gets | reference, its encoded form, the list for the driver, the reply | nothing; a tuple of three words when the send fails |
| Copy of the protocol of OTP | | complete; it runs when the answer comes later or when somebody watches |
| `prim_inet:send/2` with 100 bytes | 11,456 instructions, 4,290 cycles | 898 instructions, 435 cycles |
| Cost | | a send that needs the protocol has first made the tests for the short way |

## Why a send is a conversation

A socket opened by `gen_tcp` is a *port*: C code of the runtime, called a driver, that Erlang processes talk to by
messages. The driver never waits for the network. It writes what the operating system accepts at once and keeps the
rest in a queue of its own. When this queue grows too long, the driver answers only after it has become shorter again.
So an answer can come much later, and other processes may use the same socket in the meantime.

`gen_tcp:send/2` promises three things all the same. The data is written or queued in order, the caller learns the
result, and it does not wait for ever if the socket closes. The Erlang code behind it, `prim_inet:send/3`, keeps the
promises like this:

```mermaid
sequenceDiagram
    participant P as Process
    participant S as Port of the socket
    P->>S: monitor
    P->>S: port_command: reference, data
    S->>S: write to the network
    S-->>P: {inet_reply, Socket, ok, Ref}
    P->>P: receive the reply with this Ref
    P->>S: demonitor
```

Each step has its reason. The monitor sends a `'DOWN'` message if the port closes before it has answered. Its
reference stands in front of the data and comes back with the answer, so that the process can tell this answer from
any other. In the end the monitor has to go, together with a `'DOWN'` message that may have arrived meanwhile. This
is the usual protocol for asking somebody who may answer late, or never, and `gen_server:call/2` works in the same way.

## When the answer is already there

Now follow a send of 100 bytes on a socket whose peer reads as fast as we write. The port has nothing else to do, so
the process does not even have to leave the port a request: it takes the lock of the port and runs the driver itself
(see [Immediate port calls](immediate-port-calls.md)). The driver hands the bytes to the operating system, which takes
them all. At this moment the result is known. But the driver can only answer by a message, so it builds one for a
process that stands right behind it, and the process then goes to its mailbox to fetch it.

Without the message, two of the three promises need no protocol at all. The answer cannot be mistaken for another
one, because it is returned to the call that asked. The port cannot close before it answers, because nobody can close
it while the caller holds its lock. The order of the data was never a matter of the messages, since the driver
decides about that.

So in Arinsal the whole conversation becomes one operation: take the lock, run the driver, return its answer. The
driver code is that of the long way. Only the last step differs, where the answer is left for the caller instead of
being put into a message.

## Deciding before the first byte

What if the driver finds out in the middle that it cannot answer yet? Then half of the send would have
happened in one way and the rest would have to happen in the other. This must not occur, so the decision is made
before the first byte is written. The question is not "was this answered at once?" but "will it be?", and the state of
the port tells:

| The protocol of OTP runs when | Because |
|---|---|
| the driver still has unsent data, or a `sendfile` is under way | the answer may come later |
| the port is busy, locked by another process, closing, or has other tasks waiting | the send has to wait for its turn |
| the port was opened with `{parallelism, true}` | such a port wants its work done by a scheduler, not by the caller |
| the caller has signals it has not handled yet, such as an exit signal | they take effect between the steps |
| options were given, or the socket is not a TCP socket | the driver expects another request |
| the data is not valid iodata | the call fails, and the port ends |
| somebody watches the send | see the next section |

These cases are fewer than one might think. If the operating system takes only a part of the data, or nothing, the
driver queues the rest and answers `ok` at once, in OTP as well. Write errors, `{delay_send, true}` and
`{packet, N}` are also answered at once. It is the *next* send that then finds a queue and takes the long way.

If a write fails on an active socket, the driver ends the port. Its messages and its exit signal are then handled
before the send returns, as OTP does it after `erlang:port_command/3`.

## Somebody is watching

A program can observe much more than the result of a send. A tracer sees every call and every message, and a debugger
that lists the called functions expects `erlang:port_command/3` among them. If the short way were taken there, tools
would show something that does not happen on OTP.

But the runtime knows who is watching, because every observer has to register. As long as there is one that could see
a difference, each send runs through the protocol, with all its calls and messages:

| Who watches | What they see, as on OTP |
|---|---|
| a tracer of the calling process | calls, messages, garbage collections |
| call trace, `call_count`, `call_time`, `call_memory` or a meta trace on any function | `monitor/2`, `port_command/3` and the others |
| a tracer of the port; `erlang:system_profile/2` with `runnable_procs` or `runnable_ports` | the command, the reply, `active` and `inactive` |
| a sequential trace; the flag `save_calls` | the command and the reply; the called functions |
| `erlang:system_monitor/2` with `long_message_queue`, when the reply could reach the limit | the length of the queue |
| code coverage (`code:set_coverage_mode/1`), if it was set when `prim_inet` was loaded | the counters of `prim_inet` |

Watching can begin at any time. The next send is then visible, and when the observer is gone the short way is taken
again.

## An unmodified module

One question is left. `prim_inet` is an Erlang module that comes with OTP, and Arinsal runs these modules as they are.
A user can even replace it, for example by a version with a debug print or by a mock in a test. How can
its `send/3` do something else than what is written in it?

The answer lies in the loader, which translates each module into machine code. When a module with this name is loaded,
the loader compares its `send/3` and `send/4` with the ones of OTP 29.1.1, instruction by instruction. If they are
equal, it puts one more instruction in front of the body of `send/3`. This instruction either does the whole send and
returns, or does nothing, and then the body runs. If they differ, the module is loaded as it is written. Line numbers
and type hints of the compiler do not count, so a `prim_inet` compiled again from the same source is recognised. This
is decided at each load, so the module can be replaced in both directions. If another `erlang` module with its own
`port_command/3` is loaded, that function is called.

## What it costs

A send that needs the protocol after all has been tested for the short way first. If only the state of the port
speaks against it, its data has even been gathered once for nothing. This happens on sockets that are always
behind, whose driver queue never becomes empty. We have not measured what it takes there.

Nothing is gained when a process sends to a UDP socket, or when options are given to `prim_inet:send/3`. A program
that calls `erlang:port_command/3` and waits for `{inet_reply, Socket, Status, Ref}` itself gets this message
as on OTP, because the protocol has not changed. What these ways save is described in
[Inet port protocol](inet-port-protocol.md).

## What a program can notice

Results, exceptions, the bytes on the wire, the order of messages and signals, the number of references taken, and
the counters of `inet:getstat/1` and `erlang:port_info/2` are those of OTP. Messages in the caller's queue that look
like an answer of the driver stay there. Without tracing, these things differ:

- A send costs one reduction less than on OTP, because the reply does not have to be fetched. Otherwise it is
  charged for the steps it stands for, so a process that only sends is scheduled out as often as before.
- A successful send makes no garbage, so the caller collects less often.
- `process_info/2` from another process usually finds no monitor of the port in a process that sends all the time.
  The current function is then mostly the one that calls the send, and not `erlang:bif_handle_signals_return/2`, in
  which the caller handles its signals after the command.
- A signal from another process that arrives during the send takes effect after it, not between its steps, and the
  process is not scheduled out in the middle of a send.

## Measurements

AMD Ryzen 7 9700X (x86-64), interleaved runs of OTP 29.1.1, Arinsal without and with this change, and a Go program where
there is one. A transaction of the proxy has two sends. Instructions and cycles are those in user mode; the
system call itself is outside of them and has not changed.

| Workload | OTP 29.1.1 | Before | Now | Go |
|---|---:|---:|---:|---:|
| `prim_inet:send/2`, 100 bytes, instructions | 11,456 | 3,682 | 898 | |
| `prim_inet:send/2`, 100 bytes, cycles | 4,290 | 1,460 | 435 | |
| `gen_tcp:send/2`, 100 bytes, cycles | | 1,614 | 531 | |
| `gen_tcp:send/2` and `gen_tcp:recv/2` over loopback, instructions | 18,699 | 6,651 | 4,089 | |
| the same, time | 4,150 ns | 3,155 ns | 2,959 ns | |
| TCP proxy, 1 scheduler, cycles per transaction | 27,510 | 14,417 | 12,138 | 9,076 |
| TCP proxy, 1 scheduler, transactions per second | 103,379 | 141,078 | 149,388 | 161,899 |
| TCP proxy, 4 schedulers, transactions per second | 297,955 | 456,144 | 481,704 | 537,027 |

These are builds without a recorded profile. The packaged build uses one, and gives for the same proxy:

| Workload, packaged build | OTP 29.1.1 | Before | Now | Go |
|---|---:|---:|---:|---:|
| 1 scheduler, cycles per transaction | | 11,675 | 10,239 | 9,085 |
| 1 scheduler, transactions per second | 103,442 | 151,443 | 158,659 | 160,828 |
| 4 schedulers, transactions per second | 298,778 | 484,408 | 504,295 | 532,772 |

The first rows and the last ones differ for a simple reason. The send alone became four times cheaper in instructions,
but a proxy also receives, schedules and waits for the operating system, and there nothing has changed.

## Summary

- A send is a request and a reply by messages, because the driver of a socket may answer late or not at all.
- Most sends are answered while the caller still holds the lock of the port. Then a return value does all that the
  monitor, the reference and the message are for.
- Whether this holds is decided before the first byte is written, from the state of the port.
- While somebody watches, every send runs through the protocol of OTP and looks as it does there.
- The module `prim_inet` is not changed. The loader recognises its `send/3` and puts one instruction in front.

## For those who change this code: conditions and tests

**The test and the lock.** Whether the driver's queue is empty and no `sendfile` runs is read under the lock of the
port. Every writer of the queue holds this lock, so the answer stays true until the send is over. The tests for
observers come before the lock. A tracer that another process sets after them is as if it had come after the send,
because setting it needs the main lock of the caller, which the caller holds until the port is marked as executing.

**The order of signals.** The port sends its messages and exit signals under its lock before it leaves the answer. The
caller reads its state word after the call, and if a signal has come, it handles the signals before it returns.

**Counters.** The bytes that the port counts include the header with the reference that is not sent to the driver any
more, and one reference is taken and thrown away. Both keep numbers a program can see equal to OTP.

**A new release of OTP.** The two functions of the release are kept as a listing, `crates/beamops/src/inet_send.txt`.
The test `listing_is_the_release_s` fails when they change. Then the new code has to be read, and the operation or the
listing changed.

**Tests.** `crates/vm/tests/inet/inet_send.rs` compares with OTP 29.1.1. `an_observed_send_runs_the_steps` checks for
the observers one by one that the Erlang code runs while they are there and the operation runs again when they are
gone.
