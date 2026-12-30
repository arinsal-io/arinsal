# Inet port protocol

`gen_tcp`, `gen_udp` and `inet` are Erlang modules. They reach the network through a port, whose driver is C code in
OTP and Rust code in Arinsal, and they talk to it by messages. A `recv` becomes a request to the port, and the data
comes back in a message with the name of the request. A process that sends 64 bytes over loopback and receives them
again spends 18,605 instructions on this in OTP 29.1.1, besides those of the operating system.

Arinsal runs the three modules as OTP ships them, so the protocol is the same, message by message. All the same, the
pair took only 9,448 instructions when the changes on this page were made. This page explains what can be saved when
the messages have to stay.

(A TCP send whose answer is known at once does not use the protocol any more. It has [its own page](inet-send.md),
which also shows the protocol step by step. Here we deal with everything else: `recv`, sends of UDP, and TCP sends whose
answer comes later or that somebody traces.)

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Way of an answer to its caller | the outer signal queue of the process, under a lock; the process moves it to its private queue | appended to the private queue at once, if the caller is the one that runs the driver |
| Name of the caller while the request runs | the encoded reference, copied into an allocated block and decoded for the answer | the three numbers of the reference, in the structure of the socket |
| Memory of a monitor of a port | general allocator | a small pool of ready blocks for each scheduler |
| Short data on its way to the driver | an allocated block | the stack of the call |
| A `recv` that waits while the socket is changed | can be lost | is answered |
| Send and receive of 64 bytes | 18,605 instructions | 9,448 instructions |
| Cost | | each short way has a test in front; the pool keeps some memory |

## The same way for two kinds of answers

The driver may answer at once or much later. When a process calls `gen_tcp:recv(Socket, 0)` and nothing has arrived
yet, the request stays in the socket, the process waits in a `receive`, and at some time another scheduler finds the
socket readable and sends the answer. For this case everything in the protocol is needed. The request needs a name,
because others may be under way. The answer needs a queue with a lock, because it comes from another thread.

Now suppose that the data has been there already. The process that calls `recv` runs the driver itself (see
[Immediate port calls](immediate-port-calls.md)), the driver reads the data, and answers. In OTP this answer takes the
same way as the late one. This is a good decision for a protocol, because one way is easier to get right than two.
But sender and receiver of the message are now the same thread, and it goes to some length to talk to itself.

Four steps have something to gain from this.

## The answer goes straight into the mailbox

A process has two queues for messages. The outer one is for others: anybody may add a signal to it, under a lock. The
private one belongs to the process, and `receive` looks for messages there. When the private queue is used up, the
process takes the lock and moves what is in the outer queue over.

If the process itself runs the driver, it can put the answer into the private queue right away. Nobody else touches
this queue, so no lock is needed, and nothing has to be moved later. But is the order still right? A message that
another process has sent before must come first. It would lie in the outer queue, and our answer would overtake it.

So before it takes the short way, the driver reads the state word of the process, which says whether a signal waits
(see [Receiving and switching on one state word](process-locks.md)). The answer goes through the outer queue, as in OTP,
when

- the process has messages or other signals that it has not fetched yet, or keeps its messages off the heap;
- the process is traced with the flag `'receive'` or has set `save_calls`, the port is traced with the flag `send`, or
  the answer could reach a limit set with `long_message_queue`;
- there is no room for the message on the heap;
- another thread runs the driver, so this is a late answer.

## A reference is three numbers

A send carries a reference, so that its answer can be recognised. The Erlang code encodes it with
`term_to_binary(Ref, [local])` and puts the bytes in front of the data. The driver does not understand them. OTP
copies them to an allocated block, keeps the block with the socket, and has it decoded when it builds the answer.

This is general: whatever the Erlang side puts there comes back. In practice it is always a reference of this
node, and its encoded form always looks the same. Arinsal checks the header, the hash and the form once, when the request
arrives, and then keeps the three numbers that make the reference. They fit into the structure of the socket. The
answer builds a new reference from them.

Anything else in this place, which only a changed `prim_inet` could send, is kept as bytes and decoded as in OTP. How
the hash in these bytes is computed is told in [The hash of a local external term](local-external-hash.md).

## Monitors from a pool

A TCP send through the protocol monitors the port and removes the monitor at its end. A monitor has two halves, one for
each side, which lie in one block of memory with a count of its owners. So each send allocates a block and frees it a
moment later.

Arinsal keeps ready blocks for this, in a *scheduler-specific pool*. This is an existing structure of OTP, which
uses it for other small blocks, such as references to messages. Each scheduler takes blocks from its own part, without a
lock. A block that is released on another scheduler goes back to the part it came from. The pool has 64 blocks with one
scheduler, and with more of them each has 16 and a share of these 64: 32 with four schedulers, 20 with sixteen. When a
part is empty, the block is allocated as in OTP.

## Short data stays on the stack

What the driver gets has to lie in one piece, or in a few. OTP allocates a block for the copy. In Arinsal short data
stays in a buffer on the stack of the call: up to 128 copied bytes for a TCP send, 1 KB for a send of UDP, and 64 bytes for
a control such as the request of a `recv`. If the data has to outlive the call, because the port is busy, a trace wants
to see it, or the operating system did not take all of a TCP send, it is copied to a block at that moment. This is
described in [Gathering the data once](immediate-port-calls.md#gathering-the-data-once).

## A receive that is still waiting

So far all is about speed. There is also one place where Arinsal deliberately behaves differently from OTP.

A `recv` that finds too little data leaves a request in the socket and waits. Meanwhile other processes can go on
using the socket. One of them could call `inet:setopts(Socket, [{active, once}])`. The driver of OTP 29.1.1 assumes
that this does not happen while a request waits. When the next packet arrives, it is delivered as a message, the
socket stops reading, and the timer of the request is removed. But the request is still there, and nobody will answer it.
The reader waits for ever. In other cases it is the socket that stops receiving.

Arinsal treats the request as what it is, the next one to be served:

- **To `{active, true | once | N}`.** The bytes collected so far and the data that follows are delivered as messages. The
  request stays, with its timer. If the timer fires, the reader gets `{error, timeout}`, and the socket goes on
  delivering.
- **Back to passive** (`{active, false}`, the end of `once`, or the end of `N`). The request goes on with the length it
  asked for.
- **The peer closes or resets the connection**, or a send times out with `{send_timeout_close, true}`. The request is
  answered with the error.
- **`gen_tcp:recv(Socket, Length, 0)`** that finds too little data leaves nothing behind. In OTP the length stays, and
  the next `recv` then waits for that many bytes. Here the next `recv` starts with its own length.
- **UDP.** The timer of a request ends when the request is answered, also when the answer is an error. In OTP it goes on,
  and ends the next request too early.

Programs in which one process reads and nobody else touches the mode do not notice any of this.

## What it costs

Each of the four short ways has a test in front, and the general way of OTP behind it, which runs in the cases listed
above. So a late answer costs a few tests more than before. The pool of monitors is allocated when the node starts and
is not given back.

## What a program can notice

Apart from the waiting receive, nothing but the time. The bytes that the driver accepts, the terms it returns, the order of all
messages in the mailbox, trace events of processes and ports, timeouts, and the behaviour when the port or its
owner ends during an operation are those of OTP.

## Measurements

AMD Ryzen 7 9700X (x86-64), one scheduler, 64 bytes sent and received over loopback, medians of three rotated runs of
160,000 pairs, instructions per pair less those of the empty loop. These runs were made with all four
changes, and before a TCP send returned its answer directly, so each send went through the protocol.

| Receive mode | OTP, user / kernel | Before, user / kernel | With the changes, user / kernel |
|---|---:|---:|---:|
| passive | 18,605 / 42,819 | 19,209 / 42,763 | 9,448 / 42,612 |
| `{active, once}` | 18,328 / 68,421 | 18,939 / 68,739 | 13,416 / 68,280 |
| `{active, true}` | 18,817 / 47,028 | 19,147 / 47,182 | 12,506 / 47,149 |

In another run of the passive pair the instructions fell from 20,023 to 9,369 (OTP: 18,805), and the median time from
5,484 ns to 4,488 ns. The time falls by less than the instructions, because most of it belongs to the operating system.

Measured one at a time on the passive pair, the answers in the private queue save about 5,800 instructions, the
references as numbers 2,300, the data on the stack 1,500, and the pool of monitors 200. These effects overlap.

## Summary

- The driver of a socket can answer at once or later, and the protocol has to work for both.
- When the caller runs the driver itself, it can put the answer into its own private queue, if nothing older waits.
- The reference that names a request is checked once and kept as three numbers.
- Blocks that live only for one call come from a pool or from the stack.
- A `recv` that waits while the socket is changed is answered. In OTP it can be lost.

## For those who change this code: tests

The names below are in `crates/vm/tests/inet` and compare with OTP 29.1.1:
`inet_caller_tags_traces_and_mailbox_order_match_erts`, `inet_stack_io_and_scheduled_reply_match_erts`,
`inet_delayed_replies_keep_the_caller_tag` and `inet_port_monitor_pool_survives_cross_scheduler_release` cover each
mechanism and the conditions above.

`inet_queued_recv.rs` has the waiting receive. OTP loses the request or the socket in each of these cases, so what is
expected is written down there. Only the modes without a waiting request are compared with OTP.

The state word is read while the main lock of the caller is held again. A sender that finished before this has set its
bit, so no message of it can be overtaken.
