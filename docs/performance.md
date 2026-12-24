# Performance

Arinsal runs the same `.beam` files as Erlang/OTP 29.1.1 and gives the same results, messages, exceptions and trace events. It needs fewer instructions and less memory for them. This page says how much, where the gain comes from, what a program can notice, and where Arinsal is not faster.

Machine of all numbers here: AMD Ryzen 7 9700X (8 cores), Ubuntu 26.04, Linux 7.0, the packaged build of Arinsal (compiled with a recorded profile). The runs of the two runtimes take turns on a quiet machine, and each value is a median.

## An application

[Supavisor](https://github.com/supabase/supavisor), a PostgreSQL connection pooler written in Elixir, 6 rounds of 20 seconds for each cell:

| Mode | Clients | OTP, transactions/s | Arinsal, transactions/s | | CPU per transaction | Resident memory, peak |
|---|---:|---:|---:|---:|---:|---:|
| transaction | 16 | 119,972 | 171,348 | +43 % | -30 % | -28 % |
| transaction | 64 | 128,520 | 180,409 | +40 % | -29 % | -28 % |
| session | 16 | 177,787 | 228,121 | +28 % | -26 % | -28 % |
| session | 64 | 191,826 | 262,662 | +37 % | -27 % | -31 % |

A pooler spends its time on sockets, messages, timers and small maps, which is where most of the work went. An application that spends its time in the database or in its own arithmetic gains less.

## Library functions

[Library function benchmarks](benchmarks/results.md) time 128 calls of `lists`, `maps`, `binary`, `ets`, `Enum` and others as user code makes them, with the method in [its README](benchmarks/README.md). Of the 128 cases 120 are faster than on OTP, 6 are level and 2 are slower; the geometric mean of the time is 28 % lower.

## Where the gain comes from

Each page tells what OTP does, what Arinsal does instead, what stays the same, and what it brings.

**Messages and processes**

- [Signals their sender acts on itself](runtime/direct-signals.md): a message to a waiting process goes straight into its mailbox.
- [Copying a message in one pass](runtime/one-pass-message-copy.md)
- [Receiving and switching with fewer process locks](runtime/process-locks.md)
- [Leaving a `receive` with an empty queue](runtime/receive-returns.md)
- [Timers of `receive ... after`](runtime/receive-timers.md)
- [Waking a process next to its waker](runtime/wake-affinity.md)

**Sockets and ports**

- [A TCP send as one operation](runtime/inet-send.md)
- [Immediate port calls](runtime/immediate-port-calls.md)
- [Inet port protocol](runtime/inet-port-protocol.md)
- [The input event of an idle port](runtime/port-input-slot.md)

**Maps, ETS and `persistent_term`**

- [In-place map updates](runtime/maps-in-place-update.md): a loop that updates a small map does not copy it each time.
- [ETS lookups without the table lock](runtime/ets-lock-free-reads.md): readers do not wait for each other or for a writer.
- [Flat copy-out for ETS rows](runtime/ets-flat-copy.md)
- [The hash and the comparison of a table key](runtime/table-key-hash.md)
- [Finding a key in a small map](runtime/map-lookup.md)
- [Merging large maps word by word](runtime/map-merge.md)
- [The empty map literal](runtime/empty-map-literal.md)

**Binaries, lists and text**

- [Lists to binaries, `lists:reverse` and moving lists](runtime/byte-list-building.md)
- [Searching a binary for a short pattern](runtime/binary-search.md)
- [UTF-8 binaries to lists](runtime/utf8-to-list.md)
- [Large integers to decimal text](runtime/integer-to-text.md)
- [Short binaries to integers](runtime/decode-unsigned.md)
- [Finding an atom by its name](runtime/atom-lookup.md)
- [The hash of a local external term](runtime/local-external-hash.md)

**Generated code**

- [Tier-2 JIT](runtime/tier2-jit.md): hot loops are compiled a second time, with values in registers and fewer type tests.
- [Appending to a binary in the JIT](runtime/binary-append.md)
- [Slot pair moves in the x86 JIT](runtime/jit-slot-pair-moves.md)
- [Calls to a module and function known at run time](runtime/dynamic-apply.md)

**Schedulers, locks and memory**

- [Periodic duties of a scheduler](runtime/scheduler-duties.md)
- [Thread progress on demand](runtime/thread-progress.md)
- [Giving memory back in batches](runtime/batched-aux-work.md)
- [Freed blocks kept for the next allocation](runtime/block-cache.md)
- [Mutexes](runtime/mutexes.md)
- [Thread-specific pointers](runtime/thread-local-words.md)
- [Rare branches out of the way](runtime/cold-paths.md)
- [Memory a node does not use](runtime/resident-memory.md)

## What a program can notice

Nothing in results, exceptions, their stack traces and `error_info`, the order of messages between two processes, or trace events. Some numbers and moments that OTP does not promise are different:

- **Reductions** can be lower, never higher. A process then does more in one time slice, and processes are interleaved differently.
- **Garbage collections** can be fewer, because less garbage is made. `process_info/2` and `erlang:statistics/1` show it.
- **Schedulers**: the scheduler a process runs on, the lengths of the run queues and `scheduler_wall_time` differ.
- **A TCP send** is one step. Another process does not see its intermediate states in `process_info/2` or `port_info/2`.
- **`erlang:memory(ets)`** falls a few milliseconds after rows are deleted from a table that several schedulers read.

None of this has a switch. A difference that is not in this list or on one of the pages above is a bug: please [report it](https://github.com/arinsal-io/arinsal/issues).

## Where Arinsal is not faster

- `maps:get/2` in a map of 1,000 keys and `lists:foldl/3` over 100 numbers were 4 % and 2 % slower than on OTP in the last run.
- A program that computes with floats, or that counts in one large map, stays close to the speed of OTP. A float takes its own words on the heap, and each update of a large map copies a path of its tree. Go or Java do such work ten times faster.
