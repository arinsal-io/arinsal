# Immediate port calls

A process that sends to a port, controls it, or monitors it does the work itself when the port is free. OTP 29.1.1 calls this an immediate driver call: the process takes the port's lock without waiting, marks the port as executing, gives up its own main lock, runs the driver's callback, and undoes these steps in reverse. If the port is busy, the operation is queued.

Arinsal does the same with less work around the callback.

## The mark of a running call

OTP sets and clears a bit in the port's atomic flag word, with a locked instruction for each. Only the holder of the port's lock ever changes this bit. Arinsal keeps it in a byte of its own, written with a plain store under that lock. Everything that reads the flags together (the test for a free port, the crash dump, the profiler) reads both.

When `runnable_ports` is profiled the byte is written under the lock that orders the profile messages, so that `active` and `inactive` come out as in OTP.

## Signals that only change the port's lists

`monitor(port, P)`, `demonitor/1,2` and `link/1` on a free port only add an entry to a list of the port or remove one. No driver code runs and no process is involved, so the caller keeps its main lock. OTP releases it and takes it again.

If the port is traced, or `runnable_ports` is profiled, the operation sends messages, possibly to the caller itself. The lock is then given up as in OTP. Commands, controls, `unlink/1`, exits and `port_info` always give it up.

## Sending

A send ends in the `writev` system call. Two things around it are different from OTP:

- The system call is made in place. The C library's `writev` is a cancellation point for POSIX threads and goes through several nested functions, and the runtime never cancels a thread. (On macOS the C library is used.)
- The functions between the BIF and the driver are inlined into each other. After a system call the processor has forgotten the return addresses it predicted, so every function above the call costs a mispredicted return, about 65 cycles on Zen 5.

## Controls

`port_control/3` carries `inet:setopts/2`, `inet:getopts/2`, `inet:getstat/1`, `gen_tcp:recv/2` and
most other operations of a socket. OTP 29.1.1 flattens an iolist into a block of 8 KB that
it allocates for the call, and hands the reply back through memory.

Arinsal keeps the path in one function. The address and size of the data and of the reply stay in
registers. An iolist of up to 64 bytes is flattened into a buffer of the caller, a larger one into a
block as in OTP, and the reply list is built directly on the heap of the process. Data that must
outlive the call, because the port is busy, is moved into the queued signal by a separate function.

## What stays the same

Order of port signals and replies, busy ports and suspended callers, `badarg` and the other errors, trace and profile messages, reductions, error handling of partial and failed sends, and the choice between an immediate and a queued operation.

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

Tests: `crates/vm/tests/inet/inet_port_control.rs` against OTP 29.1.1, for every form of control data and
reply, controls that are queued, and port options and errors, and `crates/vm/tests/inet/inet_port_exec.rs`, for ports that are traced by the caller, traced by another process, profiled, closed, and used by several processes at once, and for sends that are partial or fail.
