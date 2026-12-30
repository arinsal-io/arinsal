# Immediate port calls

A process that monitors a socket adds one entry to a list, and `demonitor/1` takes it out again. On OTP 29.1.1 the
two calls together take 1,522 instructions. Nothing about the list is expensive. The work lies around it: the process
has to make sure that nobody else uses the socket meanwhile, that the driver may run now, that a tracer would see it,
and afterwards it has to undo all this in reverse order.

A process that serves a connection pays for this several times for each request, because it sends, receives and changes options
all the time. This page is about the work around such a call, and how much of it can be left out without changing what
the call does. In Arinsal the two calls take 887 instructions.

## What was replaced

Both runtimes decide in the same way whether a process may do the work of a port itself. What differs is the way
through the call.

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Mutual exclusion on a port | a lock taken with *try-lock*; if it is not free, the operation is queued | the same |
| Mark "a process is executing this port" | a bit in the shared flag word, set and cleared by atomic updates | a byte of its own, written by plain stores under the lock |
| `monitor/2`, `demonitor/1,2`, `link/1` | the whole call sequence, 6 atomic updates | the lock of the port alone, 2 atomic updates |
| Gathering the data of a TCP send | two walks over the data; copied bytes in an allocated block | one walk; up to 128 copied bytes on the stack |
| System call for data in one piece | `writev` through the C library | `send`, called in place (on Linux) |
| Message with received data | built by an interpreter of small instructions, in two passes | built directly, if the socket delivers whole binaries |
| Data of `port_control/3` given as a list | an allocated block of 8 KB | up to 64 bytes on the stack |
| `monitor/2` and `demonitor/1` on a port | 1,522 instructions | 887 instructions |
| Cost | | tools that replace `writev` of the C library do not see a send |

## Doing the work oneself

A port, for example a TCP socket, handles one thing at a time, and what a process asks of it happens in the order in
which it was asked. The simple way to ensure this is a queue: every request becomes a task, and a scheduler
executes the tasks of the port one after the other.

If the port has nothing to do, this is a detour. The request is written into a task, the port waits in a run queue,
and some scheduler does what the process could have done at once. OTP therefore has the *immediate driver call*. The
process does the work of the port itself, if the port is free:

1. take the lock of the port, but do not wait for it;
2. mark the port as executing, so that others queue their requests;
3. give up the main lock of the process, because the driver may send messages to it;
4. run the driver;
5. clear the mark, release the port, and take the main lock back.

If the lock is not free, or the port has tasks, is busy or is closing, the operation is queued. Arinsal makes the
same choice at the same points. One thing is added: the port moves to the scheduler of the process, see
[Sockets follow their process](wake-affinity.md#sockets-follow-their-process).

Let us follow a small server that works with `{active, once}`. For each request it gets a message `{tcp, Socket, Data}`,
sends an answer, and calls `inet:setopts(Socket, [{active, once}])` to get the next one. That is one delivery and two
immediate calls. Where can we save?

## A mark that needs no atomic instruction

Steps 1, 2, 3 and 5 contain six updates of shared words: three things are taken and three are given back. Each update
is an atomic instruction, which on a current x86 core costs 15 to 20 cycles even if nobody else touches the word.

The mark is a bit in the flag word of the port. The word needs atomic updates, because other schedulers set other bits
in it at any time: this port has a task now, this port is in a run queue. But the bit of the mark is different from
its neighbours. Only the process that holds the lock of the port ever changes it. If it did not share a word with the
others, a plain store would do.

So Arinsal gives it a byte of its own. Whoever wants to know whether the port is free reads both, the flag word and
the byte, and combines them. A reader without the lock may see the mark a moment too late. It then tries to take the lock and
fails, which is the same answer.

## Changing a list is not a driver call

Four atomic updates are left, and for a send they are needed. But look at `monitor/2` again. It only adds an entry to a
list that belongs to the port. No driver code runs, so nobody can send a message to our process in the meantime, and
there is no reason to give up its main lock. The list is protected by the lock of the port, and nobody who holds that
lock can be interrupted by a second executor, so there is no need for the mark either.

`monitor(port, Port)`, `demonitor/1,2` and `link/1` therefore take the lock of the port, change the list, and release
the lock. They are charged the same reductions as in OTP. The full sequence runs when it does something that this
short one does not:

- the port is traced, or the caller is traced with the flag `running`, because then the trace shows the caller as
  scheduled out and the port as scheduled in;
- `erlang:system_profile/2` watches `runnable_ports` or `runnable_procs`;
- the port has queued tasks, is executing or closing, or was opened with `{parallelism, true}`. Then the full sequence
  finds this too, and the operation is queued.

Commands, controls, `unlink/1`, exits and `erlang:port_info/1,2` always use the full sequence. (A TCP send has an
even shorter way back to its caller, which [has its own page](inet-send.md).)

## Gathering the data once

The data of `gen_tcp:send/2` is a list or a binary, or a nested list of both, for example
`["HTTP/1.1 200 OK\r\n", Headers, <<"\r\n">>, Body]`. The operating system wants a *vector*: an array of addresses
and lengths. A large binary becomes one entry that points to its bytes. Bytes from lists and from small binaries have
to be copied together first.

OTP walks over the data twice. The first walk checks it and counts the entries and the bytes to copy. Now the right
amount of memory can be allocated, and the second walk fills it. This is right for data of any size, since nothing has
to be estimated or moved. But a typical answer is short, and then the counting and the allocation cost more than the
copying.

Arinsal first tries to do it in one walk, with a vector of 15 entries and 128 bytes for copies that lie on the stack.
This works because the driver of a TCP socket has written the bytes, or put a copy of them into its queue, when the
call returns. If the data is longer or not valid, the two walks of OTP run from the beginning, and they also decide
about errors. If the port turns out to be locked or a trace wants to see the data, the copied bytes move to an allocated
binary at that moment, because then they have to outlive the call.

## The way into the operating system

The system call itself is not ours to improve, but the way to it is.

- Data in one piece is sent with `send`. This has the same result as `writev` with one entry. The operating
  system does not have to copy a vector or to go through its file layer, and that saves about 280 cycles.
- The call is made in place. `writev` in the C library is a *cancellation point* for POSIX threads and goes through
  several nested functions. The runtime never cancels a thread, so it does not need this. On macOS the C library is used,
  because there the system calls are not a stable interface.
- The functions between the BIF and the driver are compiled into one. A processor predicts where a function will
  return to by remembering the last calls. After a system call this memory is lost, so each function that we are still
  inside of costs a mispredicted return, about 65 cycles on Zen 5.

## Messages without an interpreter

Now to the other direction. A driver cannot build Erlang terms by itself. In OTP it describes a message as a list of
instructions: "this atom, this port, this binary, a tuple of three". The runtime reads the list twice, once to check
it and to compute the size, and once to build the term. This is a good interface for drivers that anybody can write,
because a mistake in the list is found before it does damage.

The socket driver is part of the runtime, though, and two messages make up nearly all of its traffic: `{tcp, Socket, Data}`
of an active socket, and the result of `gen_tcp:recv/2`. Their form is known when the runtime is compiled, and their
size follows from the length of the data. If the socket delivers binaries, Arinsal builds these two directly. A
socket in `list` mode or with the option `{header, N}` uses the instructions, and so do errors, HTTP packets and
every other message.

## Controls

The last step of our small server is `inet:setopts/2`. It becomes `port_control/3`, like `inet:getopts/2`,
`inet:getstat/1`, `gen_tcp:recv/2` and most other operations of a socket. Its argument is a short list of bytes that
the driver wants in one piece. OTP allocates 8 KB for this, which is nearly always enough, and frees them after
the call.

Arinsal uses 64 bytes on the stack, and the block of OTP only if they do not suffice. The control path is one
function, so that addresses and sizes of the data and of the reply stay in registers. If the port is busy, the data has
to outlive the call, and a separate function moves it into the queued operation.

## What it costs

The short ways are chosen by tests, and a call that cannot use them has made these tests for nothing. For a send
with more than 15 pieces or more than 128 copied bytes this is a walk that is given up at that point and started
again. We have not measured this case alone.

There is also more code to keep correct: a second way to gather data, and a second way to change the lists of a port. Both have
to give the same result as the first one in every case, so the tests compare them with OTP for every shape of data and
every state of a port.

## What a program can notice

The order of port signals and replies, busy ports and suspended callers, `badarg` and the other errors, messages of
traces and profiles, reductions, the handling of partial and failed sends, and the choice between an immediate and a
queued operation are those of OTP.

What differs can only be seen from outside. On Linux a tool that watches or replaces `writev` of the C library, for example
with `LD_PRELOAD`, does not see a send. Tools that watch system calls do: data in one piece shows as `sendto`, data in
several pieces as `writev`.

## Measurements

AMD Ryzen 7 9700X (x86-64), interleaved runs, one scheduler unless noted. "Before" and "Now" differ only in the change
named, and the changes were measured one after the other. That is why the same workload can appear with
different numbers. All instructions and cycles are those in user mode.

| Change | Workload | OTP 29.1.1 | Before | Now |
|---|---|---:|---:|---:|
| mark, and lists without the main lock given up | `monitor/2` and `demonitor/1`, cycles | 488 | 495 | 346 |
| functions compiled into one | the same, cycles | 522 | 334 | 278 |
| lists under the lock of the port alone | the same, instructions | 1,522 | 1,122 | 887 |
| mark | `inet:setopts/2`, cycles | 751 | 746 | 726 |
| controls | `port_control/3` with a list, cycles | 352 | 246 | 231 |
| controls | `inet:setopts/2` with `{active, once}`, cycles | 408 | 304 | 280 |
| sending | request and reply over loopback, `{active, true}`, cycles | 8,508 | 5,437 | 5,099 |
| sending | TCP proxy, 4 schedulers, CPU per transaction | 13.43 µs | 10.43 µs | 10.28 µs |
| one walk, `send` | `gen_tcp:send/2` and `gen_tcp:recv/2` over loopback, instructions | 18,622 | 8,027 | 7,693 |
| received data | the same, instructions | 18,622 | 7,244 | 6,748 |
| received data | the same with `{active, true}`, instructions | 18,770 | 8,992 | 8,658 |

For a whole request each change gives between 1 and 7 percent. Such a request also does everything else that a
request has to do, and most of its instructions are those of the operating system.

## Summary

- A process may do the work of a free port itself. OTP does this too; the choice is the same.
- A word that only the holder of a lock changes needs no atomic update, if it does not share its place with others.
- Changing a list of a port runs no driver code, so the lock of the port is enough.
- Short data is gathered in one walk on the stack, and leaves it only if it has to outlive the call.
- The two most frequent messages of a socket are built directly and not by an interpreter.

## For those who change this code: who reads the mark, and tests

**The mark** is written only under the lock of the port. The test for a free port, the crash dump and the profiler read it
together with the flags. When `runnable_ports` is profiled, it is written under the lock that orders the
profile messages, so that `active` and `inactive` come out as in OTP.

**The short way for lists** looks at the flags before it takes the lock and once more under it. Tasks and executors
that appear later wait for the lock.

**Bytes on the stack** have no binary in their vector entry. This is how the driver's queue and a scheduled task know
that they have to copy them. A path that keeps the address of such an entry would read a stack frame that is gone.

**Tests.** `crates/vm/tests/inet/inet_port_control.rs` compares with OTP 29.1.1 every form of control data and reply,
queued controls, port options and errors. `crates/vm/tests/inet/inet_port_exec.rs` does this for ports that are
traced by the caller, traced by another process, profiled, closed, and used by several processes at once, for sends
that are partial or fail, for every shape of data on a free, busy, queueing and traced port, and for every form of
received data.
