# A TCP send with a synchronous answer

`gen_tcp:send/2` promises the caller three things: the data is written or queued in order, the caller learns the result, and it does not wait for ever if the socket closes. OTP keeps this promise with a protocol of messages between the process and the port, because the port may answer later. Most TCP sends are answered at once. For these Arinsal returns the answer from the call; for all others it uses the protocol of OTP.

## The protocol of OTP

`prim_inet:send/3`, the Erlang code behind `gen_tcp:send/2`, does this for every send:

1. It monitors the port, so that it gets a `'DOWN'` message if the port closes before it answers.
2. It puts the reference of the monitor in front of the data, so that the answer can be told from the answer to another call.
3. It calls `erlang:port_command/3`. The driver writes the data.
4. It waits for `{inet_reply, Socket, Status, Ref}` or `'DOWN'`, whichever comes first.
5. It removes the monitor.

The protocol is needed when the answer comes later: earlier data still waits in the port's queue, because the peer reads slowly, or another process uses the port. In all other cases the driver has written the data and knows the result before `port_command/3` returns. The caller then waits for a message that is already in its queue.

## The synchronous answer

When the answer is known at once, it becomes the return value. The caller takes the lock of the port, the driver writes the data with the same code as in OTP, and the result of the write is the result of `prim_inet:send/3`.

The promises hold without the messages. The answer cannot be mistaken for another one, since it is returned to the call that caused it. The port cannot close before it answers, since the caller holds its lock.

The decision between the two ways is made before the first byte is written, so a send never starts in one way and ends in the other.

| The protocol of OTP runs when | Why |
|---|---|
| the driver's queue is not empty, or a `sendfile` runs | the answer comes later |
| the port is busy, locked, closing, or has queued tasks | the send has to wait for its turn |
| the caller has signals to handle | they take effect between the steps |
| options are given, or the socket is not TCP | the driver expects another request |
| the data is not valid iodata | the call fails and the port exits |
| the port was opened with `{parallelism, true}` | such a port asks for its commands to be scheduled |
| somebody observes the send | see the next section |

A partial write, a full socket buffer, a write error, `delay_send` and `{packet, N}` are answered at once in OTP too: the driver queues the rest and answers `ok`, or answers with the error. If the write fails on an active socket, the driver ends the port, and its messages and its exit signal are handled before the send returns, as after `port_command/3`.

## Observability

Tracing, profiling and debugging show the same as on OTP. The runtime knows who is watching, and as long as anybody is, every send runs through the protocol, with all its calls and messages:

| Who watches | What they see, as on OTP |
|---|---|
| a tracer of the calling process | calls, messages, garbage collections |
| call trace, `call_count`, `call_time`, `call_memory` or a meta trace on any function | `monitor/2`, `port_command/3` and the others |
| a tracer of the port, `system_profile/2` | the command, the reply, `active` and `inactive` |
| sequential trace, `save_calls` | the command and the reply; the called functions |
| `system_monitor/2` with `long_message_queue`, when the reply could reach the limit | the length of the queue |
| code coverage (`code:set_coverage_mode/1`) | the counters of `prim_inet` |

Watching can begin at any time; the next send is then visible. `inet:getstat/1` and `port_info/2` count the same bytes and packets as on OTP.

What another process can see without tracing differs in one point. During a send `process_info/2` reports `prim_inet:send/3` as the current function, not `prim_inet:send/4` or `erlang:port_command/3`, and lists no monitor of the port.

## Programs that depend on the protocol

The protocol itself is not changed, only `prim_inet:send/3` has a second way to use the driver. A program that sends with `erlang:port_command/3` and waits for `{inet_reply, Socket, Status, Ref}` itself gets this message as on OTP. A program that calls `gen_tcp:send/2` gets the same result, and an `inet_reply` message was never left for it. A `prim_inet` or `erlang` module that is replaced, for example by a mock in a test, is called.

## Which code it applies to

The synchronous answer is an instruction of the loader, `i_inet_send`, at the start of `prim_inet:send/3`, after its guards. The module file is not changed. When a module named `prim_inet` is loaded, the loader compares its `send/3` and `send/4` with the ones OTP ships, instruction by instruction, and adds the instruction only if they are equal. Line numbers and type hints of the compiler do not count.

A `prim_inet` with another send, for example with a debug print, runs as it is written. This is decided at each load, so the module can be replaced in both directions. If another `erlang` module with its own `port_command/3` is loaded, that function is called.

## What stays the same

Results and exceptions, the bytes on the wire, the order of messages and signals, the statistics of the port, the number of references taken, and the reductions. A send is charged for the steps it stands for, so a process that only sends is scheduled out as often as on OTP. Messages in the caller's queue that look like an answer of the driver stay there.

## What is different

- The current function and the monitor, as described under [Observability](#observability).
- A send makes no garbage, so the caller collects less often.
- A signal from another process that arrives during the send takes effect after it, not between its steps. The process is not scheduled out in the middle of a send.

## Measured effect

Ryzen 7 9700X (Zen 5), interleaved runs of OTP 29.1.1, Arinsal without and with this change, and a Go program where there is one. Builds without a profile unless noted.

| Workload | OTP 29.1.1 | Before | After | Go |
|---|---:|---:|---:|---:|
| `prim_inet:send/2`, 100 bytes, user instructions | 11,456 | 3,682 | 898 | |
| `prim_inet:send/2`, 100 bytes, user cycles | 4,290 | 1,460 | 435 | |
| `gen_tcp:send/2`, 100 bytes, user cycles | | 1,614 | 531 | |
| `gen_tcp:send/2` and `gen_tcp:recv/2` over loopback, user instructions | 18,699 | 6,651 | 4,089 | |
| the same, time | 4,150 ns | 3,155 ns | 2,959 ns | |
| TCP proxy, 1 scheduler, user cycles per transaction | 27,510 | 14,417 | 12,138 | 9,076 |
| TCP proxy, 1 scheduler, transactions per second | 103,379 | 141,078 | 149,388 | 161,899 |
| TCP proxy, 4 schedulers, transactions per second | 297,955 | 456,144 | 481,704 | 537,027 |
| TCP proxy, 1 scheduler, release build with a profile, user cycles per transaction | | 11,675 | 10,239 | 9,085 |
| TCP proxy, 1 scheduler, release build with a profile, transactions per second | 103,442 | 151,443 | 158,659 | 160,828 |
| TCP proxy, 4 schedulers, release build with a profile, transactions per second | 298,778 | 484,408 | 504,295 | 532,772 |
| Supavisor, 16 clients, transaction mode, release build with a profile, transactions per second | 120,197 | 165,056 | 170,722 | |
| Supavisor, 64 clients, transaction mode, the same | 128,748 | 172,388 | 178,297 | |
| Supavisor, 16 clients, session mode, the same | 178,512 | 214,549 | 226,185 | |
| Supavisor, 64 clients, session mode, the same | 191,838 | 247,171 | 257,943 | |

A transaction of the proxy has two sends. The system call itself is outside of the user cycles and has not changed.

Tests: `crates/vm/tests/inet/inet_send.rs`, against OTP 29.1.1. `an_observed_send_runs_the_steps` checks for each kind of observer that the Erlang code runs while it is there and the operation runs again when it is gone.
