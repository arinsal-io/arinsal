# A TCP send as one operation

`gen_tcp:send/2` ends in `prim_inet:send/3`, Erlang code that OTP ships. It does this for every send:

1. monitors the socket's port;
2. encodes the reference of the monitor with `term_to_binary/2`;
3. builds a header with the length and the encoded reference in front of the data;
4. calls `erlang:port_command/3`, where the driver decodes the header and writes the data;
5. waits for the message `{inet_reply, Socket, Status, Ref}`;
6. removes the monitor and its possible `'DOWN'` message.

All of it serves one purpose: to match the driver's answer to the call, and to notice a port that closes before it answers. But the driver answers a TCP send before `port_command/3` returns, unless earlier data still waits in the port's queue. Then the caller only needs the write and its result.

Arinsal does a send as one operation when nobody can see the difference. The caller takes the port's lock, the driver writes the data with the same code as before, and its answer is the result of `prim_inet:send/3`. There is no monitor, no header, no message and nothing on the heap.

## Which code it stands for

The operation is a loader instruction, `i_inet_send`, at the start of `prim_inet:send/3`. The module file is not changed. When a module named `prim_inet` is loaded, the loader compares its `send/3` and `send/4` with the ones OTP ships, instruction by instruction: operations, registers, constants, called functions and branches. Only line numbers and the compiler's type hints are left out. The instruction is inserted if everything is equal.

So a `prim_inet` with any other send, for example one with a debug print or another return value, is loaded as it is and runs its own code. A `prim_inet` that is compiled again from the unchanged source gets the instruction. This is decided for each load, so a code change in either direction works. A module loaded with coverage counters (`code:set_coverage_mode/1`) does not get the instruction either, because the calls of `send/4` are counted.

The guards of `send/3` run before the instruction. A wrong argument fails with the same `function_clause` as in OTP.

## When the Erlang code runs

The instruction either does the whole send or does nothing and lets the code after it run. It looks first and writes afterwards, so there is no send that starts in one way and ends in the other. The Erlang code runs when:

| Condition | What could be seen |
|---|---|
| the caller has any trace flag | the calls, the messages, the garbage collections |
| any function in the node has a breakpoint (call trace, `call_count`, `call_time`, `call_memory`, meta trace) | calls of `monitor/2`, `port_command/3` and the others |
| the port is traced, or ports or processes are profiled | the command, the reply, `active` and `inactive` |
| the caller has a sequential trace token, or `save_calls` is on | the command and the reply; the called functions |
| a `long_message_queue` limit is monitored, and the reply could reach it or other messages wait to be fetched | the length of the queue with the reply in it |
| the caller has signals to handle | their effect during the calls |
| the port is busy, locked, closing, or has queued tasks | the wait, and the order with those tasks |
| the port was opened with `{parallelism, true}` | nothing; the lock is taken by a function that serves other operations too |
| the driver's queue is not empty, or a `sendfile` runs | the answer comes later |
| options are given, or the socket is not TCP | another protocol between the module and the driver |
| another `erlang` module was loaded, whose `port_command/3` may do something else | that function is called |
| the data is not valid iodata | the error and the exit of the port |

A partial write, a full socket buffer, a write error, `delay_send` and the packet headers of `{packet, N}` need no Erlang code. The driver deals with them as before and answers at once: the rest of the data goes to the port's queue and the answer is `ok`, or the answer is the error. The next send finds the queue and takes the Erlang code.

If the write fails on an active socket, the driver ends the port. Its messages and its exit signal are handled before the send returns, as after `port_command/3`.

## What stays the same

Results and exceptions, the bytes on the wire, the order of messages and signals, `port_info/2` and `inet:getstat/1` (the header still counts as output), the number of references taken, trace and profile messages, and the reductions. The send is charged for the operations it replaces, so a process that only sends is scheduled out as often as before. Messages in the caller's queue that look like a driver's answer stay there.

## What is different

- Another process that looks at the right moment does not see the monitor in `process_info(Pid, monitors)` or `port_info(Port, monitored_by)`, and does not see `prim_inet:send/4` or `erlang:port_command/3` as the current function.
- The caller makes no garbage in a send, so it collects less often.
- A signal from another process that arrives during the send is handled when the send returns or later, not between its steps. A process can also not be scheduled out between the steps.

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
