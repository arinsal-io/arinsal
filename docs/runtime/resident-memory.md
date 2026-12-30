# Memory a node does not use

Start a node, run nothing on it, and look at its resident memory. With OTP 29.1.1 it is 57 MiB. A good part of that
has never been read by anybody. There is a table for a million processes, although a fresh node runs only a few.
There is generated code that the node counts twice. And if the node was busy yesterday, the memory of yesterday's
peak may still be there today.

An operating system can do better if it is told what is not needed. It gives a page of 4 KB only when something is
written to it, and it takes a page back when a program says so. This page explains how Arinsal uses this in five
places. The idle node then needs 27 MiB. The limits, the identifiers of processes and all statistics stay as they
are.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Tables of processes, ports and timers | written in full at start | address space reserved, pages on first use (*demand paging*); pages that are empty again are given back |
| Free process identifiers | ring of 8 bytes for each of a million positions | the same ring in blocks of 8,192 positions; blocks that only wait are *delta encoded*, 1 to 9 bytes for each |
| Free blocks inside carriers | keep their pages, except in a carrier that a scheduler gives up | lose their pages when nobody used them for a second |
| Finding those blocks | | a list of the carriers in which something became free, and a mark in each free block (*second chance*) |
| Writable view of generated code | stays resident | dropped from the process after a load |
| Unused blocks of a fixed size | given back only when the scheduler has no other work | given back also under load |
| Idle node, RSS and PSS | 56.9 and 46.6 MiB | 27.3 and 20.9 MiB |
| Cost | | a process and its exit take 1.013 times the instructions; the memory of a peak needs 2 to 3 seconds to come back |

## Tables for a million processes

A node can hold 1,048,576 processes from its first second. OTP sets up the table for them at its full size when it
starts. That is a sound decision: a table that never grows needs no lock for a lookup, and no scheduler ever has to
wait until it has been moved. But OTP also writes every word of it at the start, so all of its pages become
resident.

| Table | Size | What an unused slot holds |
|---|---:|---|
| processes, at the default limit | 8 MiB of slots | nothing |
| | 8 MiB of free identifiers | the identifier that its position starts with |
| ports, at the same limit (it follows the limit of open files) | 8 MiB | nothing |
| timer wheel, one per scheduler | 256 KiB | nothing |

An empty slot is a zero, and a fresh page from the operating system is full of zeros. So there is nothing to write.
In Arinsal the tables have the same size, but their pages come into being when a slot is first used. Even
`processes/0`, which reads the whole table, takes no memory, because the system shows the same page of zeros
wherever nothing was written.

### They do not stay empty

That is half of the solution. New processes do not take the slots one after the other. Eight slots share a cache
line, and schedulers that create processes at the same time would disturb each other there. So consecutive
identifiers lie in different cache lines, in OTP as in Arinsal. After 131,072 processes every page of the slots has
been used once, even if there were never more than a hundred at a time.

So the pages have to be given back as well. One in 8,192 exits starts a pass over the table, a second later. The
pass goes in steps of 32,768 slots with a pause of a millisecond, and returns each page on which all slots are
empty. To insert or remove a process, a scheduler holds the lock of the table as a reader, as in OTP. The pass
takes it as the writer, for 16,384 slots at a time, so no slot changes between the look at a page and its return. A
lookup takes no lock. It finds the slot empty before, and empty after.

### The ring of free identifiers

The free identifiers are harder. They lie in a ring: a new process takes the identifier at one end, and a process
that exits puts its next identifier at the other. So an identifier is used again as late as possible. In this ring
no word is empty. Each says which identifier comes at this position, even where nobody will ask for it for a long
time.

What cannot be left out can perhaps be written shorter. Neighbours in the ring are often similar: if processes end
in the order in which they started, each identifier is the one before plus one. So Arinsal stores the differences,
small ones in one byte and large ones in up to nine. This is *delta encoding*, well known from the indexes of
search engines. The ring is divided into blocks of 8,192 positions, and each block has one of three forms:

| Form | Meaning | Memory |
|---|---|---|
| unused | no position was ever used; position *n* stands for identifier *n* | none |
| open | one word for each position, as in OTP | 64 KiB |
| short | the differences | about 8 KiB if processes end in the order they started, 24 to 32 KiB if the order is random |

The pass described above turns open blocks into short ones, if every position holds an identifier and the short
form takes at most half of the space. A new process that comes to a block which is not open opens it, once in 8,192
processes. A process that exits never has to: the position it needs was taken before, so its block is open.

The identifiers and their order are those of OTP.

## Free memory of the allocators

A node that had a peak keeps the memory of it for a reason that has nothing to do with tables. The allocators get
memory in large pieces, the carriers, and cut them into blocks. A carrier can be returned only when its last block
is freed, and there is nearly always one that stays. Between the blocks in use lie free ones, some of them many
pages long. In a connection pooler under load this is 10 to 13 MiB in the carriers for process heaps alone.

The pages of a free block could be given back at once, but this would be a bad bargain. Most free blocks are used
again a moment later, and then each page costs a page fault and has to be filled with zeros. OTP gives such pages
back only in a carrier that a scheduler gives up, and lets the system keep them there until memory runs short
(`MADV_FREE`; with `+Mumadtn true` they go at once). What we want is to tell the free blocks that are about to be
used from those that are forgotten.

Nobody knows the future, but there is a proven way to guess it. Look twice, and take what did not change in
between. Operating systems choose the pages they swap out in this way, under the name *second chance*. When a block
of 8 KiB or more has been freed, the scheduler goes over the free blocks of its carriers within the next second,
and writes a mark with the size of the block into each that contains a whole page. A second later it looks again.
If it finds the same mark with the same size, nobody has touched the block for a second, and its pages go back. On
Linux they go at once. On macOS the system takes them when memory runs short. A block that was used, split or
merged in the meantime has no valid mark and begins anew.

The mark needs no memory, since it lies in the free block. It is only a hint. Whatever a former user of the block
has left there, nothing but the pages of free blocks is given back.

When a look finds nothing new to mark, the looks stop until a block is freed again. An idle node does no work for
this.

### Only where something changed

A node may hold gigabytes in thousands of carriers, and change little in a second. To look at all of them each time
would be the larger part of its work. So the carriers to visit are in a list. A carrier joins it when 4 KiB or more
become free in it, and leaves it when the look finds nothing to mark there. The cost follows the memory that is
freed, and not the memory that is held. The list needs three words in the header of a carrier.

A look goes over the 100 largest free blocks of a carrier. (With `+M<S>as aoff`, where blocks are ordered by
address, it takes the 100 at the highest addresses.) If there are more, the others keep their pages until an
allocation takes a large one and another moves up. The carrier joins the list again then.

What this saves can be seen on a node that holds 2.2 GB after a peak of 3.0 GB, where one process builds and drops
a small list ten times a second. OTP wakes up 10 times a second there. Arinsal wakes up 13 times, and 23 times when
each look went over all carriers. The CPU time per second is 1.4 to 2.6 ms, 1.9 to 3.2 ms and 4.4 to 5.7 ms (three
runs each, four schedulers).

### Looks in steps

After a peak there is much to give back, and each block takes a system call. Done in one go, a look lets a process
that is ready to run wait for 23 ms in the test below. In a node under load it was up to 45 ms, and for all
processes, because one timer asks all schedulers at the same moment. So a look is made in steps of about 0.1 ms:
some 50 small blocks given back, or 1,000 pages, or 500 carriers or blocks looked at. The next step follows one to
two milliseconds later, and processes and ports run in between. A free block of any size takes as many steps as it
needs.

This is harder than it sounds, because the world changes between two steps. Carriers vanish, blocks are freed and
merged, and new ones are marked. Two simple means keep order. The look always stands at the first carrier of its
list; if that one goes away, the next is the first. And looks are numbered odd and even. A mark says which kind of
look has made it, so a step can tell a mark made a moment ago from one that is a second old. The next look starts a
second after the last one has *ended*, however long it took. If it came earlier, the blocks marked last would lose
their pages at once.

The table shows the longest time that a process waits while the pages of 33,000 free blocks go back (one
scheduler), and a chat server ([Supabase Realtime](https://github.com/supabase/realtime)) on 4 cores with clients
in channels of six and 100,000 messages a second.

| | OTP | In one go | In steps |
|---|---:|---:|---:|
| longest wait of a process, ms | 0.04 | 23.2 | 0.09 |
| 50,000 connections: 99th percentile of the latency, ms | 1.25 | 2.75 | 0.75 |
| slowest message, ms | 5.50 | 19.25 | 6.25 |
| 100,000 connections: 99th percentile of the latency, ms | 1.50 | 10.50 | 1.25 |
| slowest message, ms | 11.50 | 29.75 | 15.13 |

The memory comes back more slowly in exchange. After a peak of 4.3 GiB in 60,000 processes, of which a third stays,
the RSS reached its final 2.7 to 2.8 GiB after 2.0 to 3.2 seconds, instead of 1.0 to 1.5 in one go (four
schedulers, three rounds). OTP stays at 4.3 GiB.

All this is done for the allocators that belong to one scheduler. Those that several threads share, and carriers in
the pool of all schedulers, behave as in OTP.

## Blocks of a fixed size

Process structures, monitors, links and some other types always have the same size. A scheduler keeps their freed
blocks in a list for the next request, in OTP as in Arinsal. Once a second it notes how many blocks nobody needed
since the last look, and gives that many back. It is the same rule as for [the cache of large
segments](segment-cache.md#how-much-may-a-cache-hold).

In OTP 29.1.1 the rule is not followed, because of a small mistake: the step that gives blocks back gets the wrong
flags (`handle_fix_alloc` in `erl_process.c`). If the scheduler has no other housekeeping to do at this moment, all
blocks of the list are given back, needed or not. If it has some, none are. A busy scheduler always has some, so
the blocks can stay for as long as the load lasts. Arinsal passes the right flags, and the rule holds under load
too.

## The writable view of generated code

Memory that can be written and executed at the same time is an invitation to attackers. So on Linux the memory of
the JIT compiler is mapped twice. One view can be executed, the other can be written, and both show the same pages.

The machine has these pages once, but the resident size (RSS) counts them for each view. When a module is loaded,
all of its code is written, so all of it is counted twice. OTP leaves it so. Arinsal removes the pages of the
writable view from the process when the load is finished. The code stays where it is. If a breakpoint is set later,
a few words are written, and only the pages of these words come back.

This is a gain in RSS and not in memory. The proportional size (PSS) counts such a page once in either case, and it
is the number to look at when you ask how much memory a machine has to provide. Where code is mapped once, as on
Apple silicon, there is nothing to remove.

## Loader input kept for the second JIT tier

One thing is resident in Arinsal that OTP does not have. The [tier-2 JIT](tier2-jit.md) compiles a function again
when it becomes hot, and needs parts of the BEAM file of its module for that. They are kept compressed with
Zstandard at its fastest regular level, at about 0.6 of their size, and the compiler thread unpacks them when it
needs them. For a program of about 800 modules this is 5.4 MiB, and it was 8.1 without compression.

## What a program can notice

Process and port identifiers, the order of `processes/0` and `ports/0`, the limits, timers, breakpoints and tracing
are the same. So are `erlang:memory/0,1`, `erlang:system_info/1` and the statistics of the allocators, for which a
table is still one block of its full size and a free block is a free block, with or without pages. Only the
operating system sees a smaller process. A crash dump can name one more kind of scheduler work, `FREE_PAGES`.

A multi-block carrier has room for 24 bytes less, of 128 KiB or more.

## Measurements

AMD Ryzen 7 9700X (x86-64), Linux 7.0, MiB. "Before" is Arinsal without what is described here.

| Idle node | | OTP | Before | After |
|---|---|---:|---:|---:|
| after the start | RSS | 56.9 | 55.1 | 27.3 |
| | PSS | 46.6 | 48.7 | 20.9 |
| after 2.2 million short processes | RSS | 57.3 | 57.5 | 42.8 |
| | PSS | 46.9 | 51.1 | 36.4 |

The other measurements use Supavisor, a PostgreSQL connection pooler, with 64 clients. The changes came in two
parts. The first table has the tables on demand, the single view of the code and the compressed loader input, but
gives nothing back yet (medians of three rounds):

| Supavisor | | OTP | Before | After |
|---|---|---:|---:|---:|
| session mode, under load | RSS | 152.5 | 153.2 | 106.2 |
| | PSS | 125.8 | 127.0 | 100.3 |
| after 300,000 processes and 140,000 ports | RSS | 183.8 | 185.3 | 160.3 |
| | PSS | 157.6 | 159.5 | 154.9 |
| transaction mode, under load | RSS | 152.4 | 156.9 | 112.5 |
| | PSS | 125.7 | 130.7 | 106.5 |
| after 300,000 processes and 140,000 ports | RSS | 182.1 | 190.5 | 165.9 |
| | PSS | 155.9 | 164.7 | 160.4 |

The second table shows what it adds to give back empty parts of the tables and unused free blocks. Its "before" is
the "after" of the first, measured again. PSS, medians of three rounds:

| Supavisor | OTP | Before | After |
|---|---:|---:|---:|
| session mode, under load | 128.3 | 102.4 | 98.8 |
| right after 300,000 processes and 140,000 ports | 158.7 | 159.6 | 135.4 |
| eight seconds later | 127.6 | 125.5 | 91.8 |
| transaction mode, under load | 125.1 | 104.8 | 101.7 |
| right after 300,000 processes and 140,000 ports | 154.7 | 157.3 | 129.7 |
| eight seconds later | 127.5 | 132.2 | 98.6 |

The process that creates all these processes and ports keeps lists of them. They are most of the memory in the rows
"right after", in every runtime, and they are gone within seconds. What stayed in Arinsal before were the tables.

Throughput and the time per transaction are the same in all of these runs. Creating a process and its exit take
1.013 times the instructions since empty parts are given back, and 1.003 times for the first part. Loading code
takes 1.013 times the instructions. Looks in steps cost nothing that could be measured: a `gen_server` call, a
timer, an ETS row and a send over TCP are at 0.998 to 1.003, and the median of 128 library functions is at 1.0000.

## Summary

- Tables have their full size and limits from the start, but a page takes memory only while something is stored in
  it.
- The free process identifiers, which always mean something, are stored as differences while they wait.
- A free block that nobody used for a second loses its pages. Two looks a second apart find such blocks, in the
  carriers where something changed, in steps of about 0.1 ms.
- Generated code is resident once, and the unused blocks of a fixed size are given back under load too.
- The price is a little more work for each new process, and 2 to 3 seconds until the memory of a large peak is
  back.

## For those who change this code: limits and tests

**Work of a step.** One system call gives back at most 1,000 pages, and only the call under way is finished when
the work of a step is used up. So a step does at most twice its work, and gives back at most 8 MiB. A block that is
larger notes in the word after its mark how far its pages are gone. A step that ends inside a carrier starts with
that carrier again and passes the blocks that are done.

**The list of carriers.** A carrier in the list has the number of the look after which, or during which, it was
listed. The look under way ends at the first one that has its own number. The periodic timer starts only the first
look; the look itself sets the timer for the next one. A carrier that is released or given to the pool leaves the
list at once, and the look goes on with the one after it. The three words lie behind the fields of OTP in the
header, and only carriers whose free blocks are ordered by address or fit within the carrier have looks.

**Tables:** `crates/vm/tests/term/unit_ptab.rs`, and `crates/vm/tests/misc/pid_layout_differential.rs`, which
compares the identifiers over four laps of a small table, with release passes between them, with OTP 29.1.1, and
checks the memory of a node after many processes.

**Free blocks:** `free_pages.rs` in `crates/vm/tests/alloc/instances/` has what is given back and what never is,
the work of a step, changes between two steps, and which carriers a look visits under every strategy. `random.rs`
beside it uses every allocator from several threads, with looks in steps of random size, and checks each block
against its pattern. In `crates/vm/tests/process/`, `longest_wait_differential.rs` and `idle_wakeups.rs` compare
the waiting time of a process and the wake-ups of a quiet node with OTP, and `free_block_age.rs` checks that a free
block keeps its pages for a second.

**Fixed sizes:** `a_busy_scheduler_gives_back_free_fixed_size_blocks` in `crates/vm/tests/alloc/typed.rs`. **Pages
and code views:** unit tests in `crates/alloc/src/raw/mmap.rs` and `crates/asmjit/src/jitallocator/raw.rs`.
