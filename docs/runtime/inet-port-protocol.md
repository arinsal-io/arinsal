# Inet port protocol

`gen_tcp`, `gen_udp` and `inet` are Erlang modules that talk to the socket driver of the runtime through a port. The driver may answer at once or much later, so a request names its caller, and the answer is a message with that name: `{inet_reply, Port, Result, Ref}` for a send, `{inet_async, Port, Ref, Result}` for a `recv`. Arinsal runs these modules as OTP ships them and keeps this protocol.

In OTP 29.1.1 these messages and references take the same way as all others, whether the answer comes at once or later. The reference is encoded, copied and decoded again, the answer passes the signal queue, and most steps allocate a block that is freed a moment later. But most answers come at once, while the caller is still inside the call that asked. Then the caller is known to run, and its own data is at hand. Arinsal uses this for four of these steps, which then need no queue and no allocation.

A TCP send whose answer is known at once returns it directly, see [A TCP send with a synchronous answer](inet-send.md). This page is about the other requests: `recv`, sends of UDP, and TCP sends whose answer comes later or that somebody traces.

## What stays the same

The bytes that the driver accepts and the terms it returns, the order of all messages in the mailbox, trace events of processes and ports, timeouts, and the behaviour when the port or its owner ends during an operation. One case is handled differently, a `recv` that waits while [the socket is changed](#a-receive-that-is-still-waiting).

## The answer goes straight into the mailbox

A driver describes its message as a list of small instructions. OTP checks the list, builds the term, puts the message into the outer signal queue of the receiver under its lock, and the receiver moves it into its private queue when it looks for messages.

The receiver of an answer is nearly always the process that is executing the port call. It is known to run, and its private queue belongs to it. Arinsal builds the term on its heap and appends the message to the private queue directly. This keeps the order as long as nothing older is waiting. The message goes through the signal queue when

- the process has signals that it has not handled, or keeps its messages off its heap,
- the process or the port is traced, or long message queues are monitored,
- there is no room on the heap,
- another thread executes the port.

## The reference stays three numbers

The reference of a send is encoded with `term_to_binary(Ref, [local])`. OTP stores the encoded bytes with the socket and decodes them for the answer. Their form is always the same, so Arinsal checks the header, the hash and the form once and keeps only the three numbers of the reference. The answer builds a reference from them. Anything else in this place, which only a changed `prim_inet` could send, is kept as bytes and decoded as in OTP.

## Monitors of a port come from a pool

A TCP send through the protocol monitors the port and removes the monitor at the end. Both halves of a monitor lie in one block with a count of its owners. Arinsal takes the block from a pool of 64 per scheduler. A block that is released on another scheduler goes back to the pool it came from. When the pool is empty, the block is allocated as in OTP.

## Short data stays on the stack

Data that has to be copied, up to 128 bytes for a command and 64 for a control, is gathered in a buffer on the stack of the call. The driver has used it when the call returns. If the data must outlive the call, because the port is busy, a trace wants to see it, or the kernel did not take all of it, it is copied into a binary at that moment.

## A receive that is still waiting

A `recv` that finds too little data leaves a request in the socket. Other processes can go on using the socket: they can change its mode, send on it, or see the peer close it. In OTP 29.1.1 the driver assumes that none of this happens while a request waits, and the reader can then wait for ever, or the socket stops receiving. Arinsal treats the request as what it is, the next one to be served:

- **To `{active, true | once | N}`.** The bytes collected so far and the data that follows are delivered as messages. The request stays, with its timer. If the timer fires, the reader gets `{error, timeout}` and the socket goes on delivering.
- **Back to passive** (`{active, false}`, the end of `once`, or the end of `N`). The request goes on with the length it asked for.
- **The peer closes or resets the connection**, or a send times out with `{send_timeout_close, true}`. The request is answered with the error.
- **`recv(Socket, Length, 0)`** that finds too little data leaves nothing behind. The next `recv` starts with its own length.
- **UDP.** The timer of a request ends when the request is answered, also when the answer is an error.

This is a deliberate difference from OTP. Programs in which one process reads and nothing else touches the mode do not notice it.

## Measured effect

A loopback `gen_tcp:send/2` + `gen_tcp:recv/2` pair of 64 bytes costs 9,369 user instructions, down from 20,023 before these changes and 18,805 on OTP 29.1.1. Its median time dropped from 5,484 ns to 4,488 ns.

Three rotated runs of 160,000 loopback pairs used 64-byte payloads and one normal scheduler. Each cell gives median user and kernel instructions per pair after subtracting the empty loop.

| Receive mode | OTP 29.1.1 user / kernel | Before user / kernel | Arinsal with these changes user / kernel |
|---|---:|---:|---:|
| Passive | 18,605.30 / 42,819.40 | 19,208.60 / 42,763.46 | 9,447.69 / 42,611.87 |
| Active once | 18,327.93 / 68,420.56 | 18,938.91 / 68,739.07 | 13,415.58 / 68,279.87 |
| Active true | 18,817.36 / 47,027.63 | 19,147.06 / 47,182.24 | 12,506.15 / 47,148.85 |

Measured one at a time on the passive pair, the mechanisms save about 5,800 user instructions (private queue
delivery), 2,300 (inline caller references), 1,500 (call buffers) and 200 (pooled monitors). Their effects overlap.

On Supavisor (PostgreSQL pooler, 64 clients, transaction mode) total instructions per transaction fell from
249.7k to 241.0k (OTP 29.1.1: 248.3k).

Tests: `inet_caller_tags_traces_and_mailbox_order_match_erts`, `inet_stack_io_and_scheduled_reply_match_erts`, `inet_delayed_replies_keep_the_caller_tag` and `inet_port_monitor_pool_survives_cross_scheduler_release` in `crates/vm/tests/inet` compare each mechanism and the conditions above with OTP 29.1.1.
