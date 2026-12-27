# Memory a node does not use

A node can hold a million processes from its first second. OTP 29.1.1 sets up the tables for them at their full size when it starts, so that no table has to grow while schedulers use it. It also maps generated code twice, once to run it and once to write it. All of this counts as resident memory, whether it is used or not.

In Arinsal the tables have the same size and the same limits, and the address space for them is reserved at start. A page takes memory when something is stored in it, and pages that hold nothing any more are given back.

## What stays the same

Process and port identifiers and their order, limits, the order of `processes/0` and `ports/0`, timers, breakpoints and tracing, `erlang:memory/0,1`, `erlang:system_info/1` and the allocator statistics. A crash dump names one more kind of scheduler work, `FREE_PAGES`. A table is still one block of its full size to the allocators.

## Tables

| Table | Size | Contents of an unused slot |
|---|---:|---|
| processes, at the default limit of 1,048,576 | 8 MiB of slots, 8 MiB of free identifiers | empty; the identifier the position starts with |
| ports, at the same limit (taken from the file descriptor limit) | 8 MiB | empty |
| timer wheel, one per scheduler | 256 KiB | empty |

OTP writes every word of these tables at start. In Arinsal they begin as pages of zeros, which the operating system provides when a page is first written. An empty slot is zero already, so nothing has to be written. Reading an unused page, as `processes/0` does, takes no memory either.

A node that has run for some time has used every slot once: consecutive identifiers lie in different cache lines, as in OTP, so that schedulers creating processes do not disturb each other, and 131,072 of them touch every page of slots. Arinsal therefore gives the parts of a table that hold nothing back again.

### Slots

One in 8,192 returned identifiers asks for a release pass, which starts a second later unless one is due already. The pass goes over the table in steps of 32,768 slots, one step a millisecond, on a scheduler. A page whose slots are all empty goes back to the operating system. Inserting and deleting an element hold the table's lock as readers, as in OTP; the pass holds it as the writer for 16,384 slots at a time, so no slot changes between the look at a page and its return. A lookup takes no lock and finds the slot empty before and after.

### The ring of free identifiers

The free identifiers of the process table lie in a ring: a new process takes the identifier at one end, an exiting one puts its next identifier at the other. Every word of it means something, also in the large part that only waits, so its pages cannot be given back as they are.

The ring is divided into blocks of 8,192 positions (64 KiB), each in one of three forms:

| Form | Meaning | Memory |
|---|---|---|
| unused | no position was ever used; position *n* stands for identifier *n* | none |
| open | one word for each position, as in OTP | 64 KiB |
| short | every position holds an identifier; each is stored as its distance from the one before, in one to nine bytes | about 8 KiB when processes end in the order they started, 24 to 32 KiB when the order is random |

A release pass puts open blocks into the short form when all of their positions hold identifiers. A block whose short form would take more than half of its size stays open. A new process that finds its block unused or short opens it, under the table's lock as the writer, once in 8,192 processes. Returning an identifier never opens a block: the position it needs was taken before, so its block is open; if it is not, all its positions are taken and the search goes on, as in OTP.

Consecutive positions lie in different cache lines within a block; in OTP they are spread over the whole ring. The identifiers and their order are those of OTP.

## Free memory of the allocators

Memory carriers hold free blocks between blocks in use. OTP keeps their pages, except in a carrier that a scheduler gives up. In Supavisor under load that is 10 to 13 MiB of process heap carriers.

Giving pages back at each release of a block would cost page faults, since most free blocks are used again at once. Arinsal gives back only what lies unused:

- When a scheduler frees a block of 8 KiB or more, it asks for a look at its free blocks within the next second (the periodic timer that OTP uses for its segment cache).
- The look goes over the largest 100 free blocks of each carrier and marks each with its size. (With blocks ordered by address, `+M<S>as aoff`, they are the 100 at the highest addresses, as when OTP gives up a carrier.)
- The next look starts a second after this one has ended. If it finds the block with the same mark, nobody has used it for a second, and its whole pages go back. A block that was used, split or merged meanwhile starts anew.
- When a look finds nothing new to mark, the looks stop until a block is freed again. An idle node does no work.

A node with 100,000 connections has thousands of carriers per scheduler, and giving pages back is a system call for each block. A look is therefore made in steps, so that no process waits for the whole of it:

- A step ends when it has done a fixed amount of work, which takes about 0.1 ms: some 50 small blocks given back, or 1,000 pages, or 500 carriers or blocks looked at. Only the system call under way is finished, and one call gives back at most 1,000 pages, so a step does at most twice that work: a free block of any size, and any number of carriers without free blocks, take as many steps as they need. The next step follows one to two milliseconds later, on the scheduler's timer wheel. In between the scheduler runs processes and ports as usual.
- The allocator remembers the carrier where the look stands. When that carrier is released or given up to the pool, the look goes on with the one after it. A step that ends inside a carrier starts with that carrier again.
- Looks are numbered odd and even, and a mark names the kind of look that made it. A step that goes on in the middle of a carrier can so tell the blocks marked a moment ago from those marked by the look before.
- A block that is larger than one call gives back notes how far its pages are gone, in the word after its mark.
- A block freed while a look is under way asks for another one after it. That one starts a second after the end of the look under way, however long it took: the periodic timer only starts the first look, since it could come a moment after a long look has ended, and the blocks marked at its end would lose their pages at once.

The mark lies in the free block itself, behind the part the allocator uses. It is a hint: whatever a former user of the block left there, only pages of free blocks are given back.

This covers the instances that belong to one scheduler. The shared instances and the carriers given up to the pool behave as in OTP.

### Blocks of a fixed size

Some types, such as process structures, monitors and links, have one size. A scheduler keeps their freed blocks in a list for the next request, and once a second gives back those that were not needed since the last look. OTP 29.1.1 passes the wrong set of flags to that step (`handle_fix_alloc` in `erl_process.c`): with no other work of the scheduler pending it gives back every block of the list, and with any other pending it gives back none. On a busy scheduler, which always has some, the blocks can stay for as long as the load lasts. Arinsal passes the flags that ask for the work, so the rule holds under load too.

## The writable view of generated code

The memory with generated code is mapped twice on Linux: one view can be executed, the other can be written. Both views show the same pages, but the resident size of the process counts them twice. OTP keeps both.

Loading a module writes all of its code. When the load is finished, Arinsal removes the pages of the writable view from the process. The code itself stays where it is. A later change, such as setting a breakpoint, writes a few words: it maps the pages it needs again, and they stay.

This lowers the resident size (RSS). It does not change the memory the machine has to provide: the proportional size (PSS) counts such pages once in either case. Where code is mapped once, as on Apple silicon, there is nothing to remove.

## Loader input kept for the second JIT tier

The [tier-2 JIT](tier2-jit.md) needs parts of the BEAM file of a module when one of its functions becomes hot. They are kept compressed with Zstandard at its fastest regular level, at about 0.6 of their size, and unpacked by the compiler thread when they are needed.

## Measured effect

Ryzen 7 9700X, Linux 7.0, MiB. "Before" is the same runtime without these changes.

| | OTP | Before | After |
|---|---:|---:|---:|
| idle node, RSS | 56.9 | 55.1 | 27.3 |
| idle node, PSS | 46.6 | 48.7 | 20.9 |
| idle node after 2.2 million short processes, RSS | 57.3 | 57.5 | 42.8 |
| idle node after 2.2 million short processes, PSS | 46.9 | 51.1 | 36.4 |
| input kept for tier 2 in Supavisor, about 800 modules | – | 8.1 | 5.4 |
| Supavisor, session mode, 64 clients under load, RSS | 152.5 | 153.2 | 106.2 |
| the same, PSS | 125.8 | 127.0 | 100.3 |
| the same after 300,000 processes and 140,000 ports, RSS | 183.8 | 185.3 | 160.3 |
| the same, PSS | 157.6 | 159.5 | 154.9 |
| Supavisor, transaction mode, 64 clients under load, RSS | 152.4 | 156.9 | 112.5 |
| the same, PSS | 125.7 | 130.7 | 106.5 |
| the same after 300,000 processes and 140,000 ports, RSS | 182.1 | 190.5 | 165.9 |
| the same, PSS | 155.9 | 164.7 | 160.4 |

The Supavisor rows are medians of three rounds in rotation with release builds, taken before unused table memory and free blocks were given back. Throughput and the time per transaction are the same as before.

What giving that memory back adds, measured with release builds; "before" already has everything else on this page. PSS, MiB, medians of three rounds in rotation:

| Supavisor, 64 clients | OTP | Before | After |
|---|---:|---:|---:|
| session mode, under load | 128.3 | 102.4 | 98.8 |
| right after 300,000 processes and 140,000 ports | 158.7 | 159.6 | 135.4 |
| eight seconds later | 127.6 | 125.5 | 91.8 |
| transaction mode, under load | 125.1 | 104.8 | 101.7 |
| right after 300,000 processes and 140,000 ports | 154.7 | 157.3 | 129.7 |
| eight seconds later | 127.5 | 132.2 | 98.6 |

The process that makes the 300,000 processes and 140,000 ports keeps lists of them. That is most of the memory in the "right after" rows, in every runtime, and it goes within seconds. What stayed in Arinsal was the tables.

Throughput and the time per transaction are the same as before. The cost: creating a process and its exit run 1.013 times the instructions of the version before, a `gen_server` call the same number.

The earlier changes on this page: `code_load` runs 1.013 times the instructions of the version before them, and creating a process 1.003 times.

### Looks in steps

"Before" is the same runtime with a look in one go. Packaged builds of both, in rotation with OTP. The first row is the longest time a process that is ready to run waits while the pages of 33,000 free blocks go back (one scheduler, medians of 12 to 18 rounds). The others are [Supabase Realtime](https://github.com/supabase/realtime) on 4 cores with the VM flags of its release, clients in channels of six, 100,000 messages a second to all of them together; medians of nine steps of four seconds in three rounds for OTP and "before", of three steps at 50,000 connections and six at 100,000 for "after".

| | OTP | Before | After |
|---|---:|---:|---:|
| longest wait of a process, ms | 0.04 | 23.2 | 0.09 |
| Realtime, 50,000 connections: 99th percentile of the latency, ms | 1.25 | 2.75 | 0.75 |
| the same, slowest message, ms | 5.50 | 19.25 | 6.25 |
| Realtime, 100,000 connections: 99th percentile of the latency, ms | 1.50 | 10.50 | 1.25 |
| the same, slowest message, ms | 11.50 | 29.75 | 15.13 |

All schedulers look at their free blocks at the same time, since one timer asks for it. In one go that held up every process of the node for up to 45 ms, once a second while blocks are freed. In steps each scheduler goes on by its own timer, and a step takes 0.1 to 0.2 ms.

The cost: the memory of a peak comes back later, since a step gives back at most 8 MiB and a look waits a second for the one before. After a peak of 4.3 GiB in 60,000 processes, of which a third stays, RSS reached its final 2.7 to 2.8 GiB after 2.0 to 3.2 seconds; in one go it took 1.0 to 1.5 (four schedulers, three rounds in rotation). OTP stays at 4.3 GiB. The library functions run the same number of instructions as before (median of 128 cases 1.0000), and so do creating a process, a `gen_server` call, a timer, an ETS row and a send over TCP (0.998 to 1.003).

Tests: `crates/vm/tests/term/unit_ptab.rs`, `crates/vm/tests/misc/pid_layout_differential.rs` (identifiers over four laps of a small table, with release passes between them, compared with OTP 29.1.1; the memory of a node after many processes), `crates/vm/tests/alloc/instances/free_pages.rs` (free blocks: what is given back and what never is, the work of a step for small blocks, large blocks and carriers without free blocks, changes between two steps, several allocators in one step), `crates/vm/tests/alloc/instances/random.rs` (random use of every instance from several threads, with looks in steps of random size; every block is checked against its pattern), `crates/vm/tests/process/longest_wait_differential.rs` (how long a process waits meanwhile, compared with OTP 29.1.1), `crates/vm/tests/process/free_block_age.rs` (a free block keeps its pages for a second), and unit tests in `crates/alloc/src/raw/mmap.rs` and `crates/asmjit/src/jitallocator/raw.rs`.
