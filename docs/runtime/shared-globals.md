# Globals on cache lines of their own

Take one program and link it twelve times. Each time the linker puts the global variables into another order, and
nothing else changes: the same source, the same machine code, the same work. Now let two processes on two
schedulers send each other a message in turn. With the best order a round trip takes 620 ns, with the worst one 747
ns.

So a change in some far corner of the program could make messages 20 % slower, or faster, for no visible reason.
This page explains how two variables that have nothing to do with each other can disturb each other, and how to
make their neighbourhood irrelevant.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Problem | *false sharing*: a word that is only read lies in the cache line of one that is written | the same |
| Separation | from both sides: globals that are only read go into a section of their own, some of the written ones are aligned to a cache line and padded | from the written side only: each one is aligned and padded |
| Which globals | those that carry a mark | every global that is written in normal work, about a hundred |
| Distance | 64 bytes | 128 bytes |
| Worst link order over best, message and answer | | 3.1 %, and 20.4 % with plain globals |
| Memory | | 13,608 bytes more per node |

## Bad neighbours

A running node keeps about a hundred values in global variables. Some are written all the time, for example the
number of schedulers that sleep, which changes whenever one begins or ends a wait. Others are set at the start and
only read after that, for example the number of run queues.

A processor does not load single words from memory but *cache lines* of 64 or 128 bytes. Many cores can have a copy
of the same line as long as they only read it. When a core wants to write, all other copies are thrown away first.

Now suppose that the linker puts the number of run queues beside the number of sleeping schedulers. A scheduler
that goes to sleep writes its number, and by that it takes the number of run queues away from every other core. The
next scheduler that wants to read it has to fetch the line from the core that wrote. This takes many times as long
as a read from its own cache, for a value that has not changed since the node was started. This is false sharing:
the cores do not share a value, only the line it lies in.

Nobody sees this in the source code. The two variables may be in different files.

## How OTP does it

OTP knows the problem and separates its globals from two sides. Globals that are written rarely can be marked with
`ERTS_WRITE_UNLIKELY`, and go into a section of their own, far from the others. And some of those that are written
often are aligned to 64 bytes and padded, for example the counts of active dirty schedulers.

This works well for every variable that somebody has marked. The weak point is the ones that nobody has. The
counters `no_empty_run_queues` and `no_waiting_scheds`, which are written at every wait, lie without a mark beside
whatever else has none.

## One side is enough

For a line to be disturbed, somebody has to write to it. So it is enough to look after the globals that are
written. If each of them has its lines for itself, no other global can lie beside it, and one that is only read is
safe wherever the linker puts it. It needs no mark.

Arinsal therefore declares every global that the runtime writes in its normal work (scheduling, messages, timers,
I/O, tables, code loading, tracing) with one macro, which aligns and pads it. Words that are written together at
the same place share a line on purpose, because then one transfer brings both: the counts of empty queues and of
waiting schedulers, and the two words that say when to look for I/O and whether somebody is doing it.

The distance is 128 bytes and not 64. That is the length of a line on Apple's arm64 cores. On Intel's x86
processors the lines have 64 bytes, but the hardware often loads them in pairs, so the second line of a pair can
disturb the first.

The structures that exist once per scheduler (scheduler data, run queue, sleep information) are as in OTP: arrays
whose elements begin at a line of 64 bytes.

## What is left out

Globals that are written only when a process changes a setting are plain: the settings of
`erlang:system_monitor/2`, `erlang:system_profile/2` and microstate accounting, the bookkeeping of trace sessions,
and the tables of loaded NIF libraries. OTP counts such globals among those that are rarely written, too.

Globals of Rust's standard library cannot be declared with the macro. One of them is written while a node works:
the address of the table of functions that describe an `errno`. Each library inside the runtime that makes a
`std::io::Error` from an `errno` has a copy of this table, and stores its address when the copy of another one is
installed. So the word is written when such errors come from two of them in turn, for example from the TCP driver
that opens sockets and from the file library that opens a file which does not exist.

And this change does nothing against *true* sharing. The count of waiting schedulers is really written by one core
and read by another, so its line has to travel whatever lies beside it.

## Measurements

The same program was linked in 12 orders of its data, once with plain globals and once with lines of their own. The
table shows the time per round trip between two processes on two schedulers, `+S 2:2`, as the median of 6 starts of
each order, on 4 cores of an AMD Ryzen server (x86-64) that were kept free for the measurement.

| Operation | Globals | Best order | Median order | Worst order | Worst over best |
|---|---|---:|---:|---:|---:|
| message and answer | plain | 620 ns | 639 ns | 747 ns | 20.4 % |
| | own lines | 632 ns | 646 ns | 652 ns | 3.1 % |
| `gen_server:call/2` | plain | 753 ns | 786 ns | 913 ns | 21.2 % |
| | own lines | 752 ns | 764 ns | 770 ns | 2.4 % |
| TCP echo on loopback | plain | 8,420 ns | 8,589 ns | 9,190 ns | 9.1 % |
| | own lines | 8,390 ns | 8,698 ns | 8,814 ns | 5.0 % |

The gain is not the best case. With a lucky order, plain globals are even 2 % faster for a message and answer (620
against 632 ns). The gain is that luck does not matter any more. The linker, left to itself, had chosen the worst
order of the plain globals for the first two operations.

With four schedulers the picture is less clear. A node with `+S 4:4` is in one of two states from its start on,
with either kind of globals, and the states differ by more than the link orders do. In 24 starts of the linker's
own order a message and answer took:

| Globals | Fast state | Slow state |
|---|---:|---:|
| plain | 581 ns in 16 starts | 765 ns in 8 starts |
| own lines | 518 ns in 17 starts | 659 ns in 7 starts |

## Summary

- A core that writes a word takes the whole cache line from the others, together with everything else in it.
- Which globals share a line is decided by the linker, so the speed of a program can depend on an unrelated change.
- If every written global has its lines for itself, those that are only read need no protection.
- The cost is 13,608 bytes of memory per node.

## For those who change this code: the macro and the tests

A new global that is written while the node runs is declared with `erts_cache_aligned!`
(`crates/thr_progress/src/cache_line.rs`). The macro also keeps a reference to the global, and marks the reference as
used. Without it, the optimiser of the release build keeps only the words that the program accesses, and the linker
fills the rest of the lines with other globals.

The mark is on the reference, not on the global: a marked global is external to the link-time optimiser, and each
access to it would first load its address from the *global offset table*.

The two counts of active dirty schedulers use the type of the macro directly, one line each, as in OTP.

Three tests in `crates/vm/tests/process/shared_globals.rs` check the built binary on Linux. The first reads the
addresses and sizes of the globals that are known to be written. The second looks whether their symbols are
local to the binary, so that no access goes through that table. The third runs a node with many kinds of work, watches
which globals change, and fails when one of them shares its lines. It leaves out the one word of the
standard library.
