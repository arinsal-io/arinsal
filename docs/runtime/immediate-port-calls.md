# Immediate port calls

A port handles one thing at a time, and what a process asks of it happens in the order the process asked. When the port is free, OTP 29.1.1 lets a process that sends to it, controls it, or monitors it do the work itself. OTP calls this an immediate driver call: the process takes the port's lock without waiting, marks the port as executing, gives up its own main lock, runs the driver's callback, and undoes these steps in reverse. If the port is busy, the operation is queued.

Arinsal chooses between the two in the same way. What differs is the work around the callback.

## What stays the same

Order of port signals and replies, busy ports and suspended callers, `badarg` and the other errors, trace and profile messages, reductions, error handling of partial and failed sends, and the choice between an immediate and a queued operation.

## What is different

On Linux the runtime makes the system call of a send itself. A tool that watches or replaces `writev` of the C library, for example with `LD_PRELOAD`, does not see it. Tools that watch system calls do: data in one piece shows as `sendto`, data in several pieces as `writev`.

## The mark of a running call

OTP sets and clears a bit in the port's atomic flag word, with a locked instruction for each. Only the holder of the port's lock ever changes this bit. Arinsal keeps it in a byte of its own, written with a plain store under that lock. Everything that reads the flags together (the test for a free port, the crash dump, the profiler) reads both.

When `runnable_ports` is profiled the byte is written under the lock that orders the profile messages, so that `active` and `inactive` come out as in OTP.

## Signals that only change the port's lists

`monitor(port, P)`, `demonitor/1,2` and `link/1` on a free port only add an entry to a list of the port or remove one. The lock of the port protects these lists, and no driver code runs. So the caller takes the port's lock, changes the list and gives the lock back. It keeps its main lock, and is charged the same reductions as in OTP.

The full sequence of an immediate call runs when somebody watches it or the port has more to do:

- the port is traced, or the caller is traced with `running`;
- `runnable_ports` or `runnable_procs` is profiled;
- the port has queued tasks, is executing, or is closing.

Commands, controls, `unlink/1`, exits and `port_info` always use the full sequence.

## Sending

The data of `gen_tcp:send/2` becomes a vector of pieces for the system call. OTP walks the data twice: once to check it and to count the pieces and the bytes that have to be copied, and once to fill the vector. Bytes of lists and of small binaries are copied into a binary that is allocated for the call.

A TCP command with at most 15 pieces and at most 128 copied bytes is built in one walk. Its copied bytes stay in a buffer of the caller, because the driver has written them when the call returns. If the kernel does not take everything, or the port is busy or traced, the bytes move to a binary as in OTP. For data that is longer or is not valid the two walks of OTP run, and they decide about errors.

The system call itself differs in three ways:

- Data in one piece is sent with `send(2)`. It has the same result as `writev(2)` with one entry, and the kernel has no vector to copy and no file layer to go through, about 280 cycles. Data in several pieces uses `writev(2)`.
- The call is made in place. The C library's `writev` is a cancellation point for POSIX threads and goes through several nested functions, and the runtime never cancels a thread. (On macOS the C library is used.)
- The functions between the BIF and the driver are inlined into each other. After a system call the processor has forgotten the return addresses it predicted, so every function above the call costs a mispredicted return, about 65 cycles on Zen 5.

When the answer of a TCP send is known at once, `prim_inet:send/3` returns it directly, see [A TCP send with a synchronous answer](inet-send.md).

## Received data

A driver describes a message to a process as a list of instructions, for example "this atom, this port, this binary, a tuple of three". OTP reads the list twice, once to check it and to compute the size, and once to build the term.

Two messages make up nearly all the traffic of a TCP socket: `{tcp, Socket, Data}` for an active socket and the result of `gen_tcp:recv/2`. When the socket delivers whole binaries, they are built directly: the size is known from the length of the data. A socket in `list` mode or with a `{header, N}` option uses the instructions, as do errors, HTTP packets and every other message.

## Controls

`port_control/3` carries `inet:setopts/2`, `inet:getopts/2`, `inet:getstat/1`, `gen_tcp:recv/2` and
most other operations of a socket. OTP 29.1.1 flattens an iolist into a block of 8 KB that
it allocates for the call, and hands the reply back through memory.

Arinsal keeps the path in one function. The address and size of the data and of the reply stay in
registers. An iolist of up to 64 bytes is flattened into a buffer of the caller, a larger one into a
block as in OTP, and the reply list is built directly on the heap of the process. Data that must
outlive the call, because the port is busy, is moved into the queued signal by a separate function.

## Measured effect

Ryzen 7 9700X (Zen 5), interleaved runs, one scheduler unless noted. "Before" and "After" differ only in the change named.

| Change | Workload | OTP 29.1.1 | Before | After |
|---|---|---:|---:|---:|
| mark and lists | `monitor/2` and `demonitor/1` on a port, user cycles | 488 | 495 | 346 |
| mark | `inet:setopts/2`, user cycles | 751 | 746 | 726 |
| controls | `port_control/3` with a list, user cycles | 352 | 246 | 231 |
| controls | `inet:setopts/2` with `{active, once}`, user cycles | 408 | 304 | 280 |
| inlined calls | `monitor/2` and `demonitor/1` on a port, user cycles | 522 | 334 | 278 |
| sending | request and reply over loopback, `{active, true}`, user cycles | 8,508 | 5,437 | 5,099 |
| sending | TCP proxy, 4 schedulers, CPU per transaction | 13.43 µs | 10.43 µs | 10.28 µs |
| lists under the port's lock alone | `monitor/2` and `demonitor/1` on a port, user instructions | 1,522 | 1,122 | 887 |
| one walk, `send(2)` | `gen_tcp:send/2` and `gen_tcp:recv/2` over loopback, user instructions | 18,622 | 8,027 | 7,693 |
| received data | `gen_tcp:send/2` and `gen_tcp:recv/2` over loopback, user instructions | 18,622 | 7,244 | 6,748 |
| received data | the same with `{active, true}`, user instructions | 18,770 | 8,992 | 8,658 |

Tests: `crates/vm/tests/inet/inet_port_control.rs` against OTP 29.1.1, for every form of control data and
reply, controls that are queued, and port options and errors, and `crates/vm/tests/inet/inet_port_exec.rs`, for ports that are traced by the caller, traced by another process, profiled, closed, and used by several processes at once, for sends that are partial or fail, and for every shape of data on a free, busy, queueing and traced port, and for every form of received data.
