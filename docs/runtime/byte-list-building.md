# Lists to binaries, binaries to lists, `lists:reverse` and moving lists

A string as a list of bytes is a chain. Each byte sits in a cell of two words, and the second word says where the next
cell is. `list_to_binary/1` of 8,000 bytes has to visit 8,000 cells, and in OTP 29.1.1 it needs 9.3 processor cycles
for each. In Arinsal it needs 1.1. This page explains where the other eight cycles go, and why the same idea also
helps `lists:reverse/1` and the garbage collector.

The page is about `list_to_binary/1`, `iolist_to_binary/1`, `binary:list_to_bin/1`, `list_to_bitstring/1`,
`iolist_to_iovec/1` and `iolist_size/1`, about `binary_to_list/1,3` and the other functions that make a list of bytes,
and about `lists:reverse/1,2`.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Following a list | pointer chasing: load a cell, take the link, load the next | the same for 16 cells, then blocks of eight cells whose addresses are guessed and checked |
| iodata to a binary | two walks: check and measure, then copy | one walk that checks, measures and collects; then the result is allocated and filled |
| What is kept between the two steps | the size | the collected bytes: 4 KiB on the stack, then chunks of 16 to 256 KiB; long binaries by reference |
| Bytes to a list | one cell per step | eight cells per step from 16 bytes on, with AVX2 |
| Moving a new heap fragment in a collection | copy it, then sweep the copy and correct each reference | references within the fragment are corrected during the copy |
| Moving a list in a collection | the sweep moves one cell and comes back for the next | the sweep moves a run of cells in one loop, in blocks where they are adjacent |
| Work for n bytes | n dependent loads, twice for iodata | n / 8 blocks that do not wait for each other, once, if the cells are adjacent |
| `list_to_binary/1`, 8,000 bytes | 9.26 cycles per byte | 1.10 cycles per byte |
| Cost | none for short or scattered lists | the collected bytes exist twice while the result is filled; leaves of 300 to 400 bytes cost 1 to 6% more; scattered lists gain nothing from blocks |

## Why a list is slow to read

The obvious way to walk a list is to follow the links, and it is right for any list. The cells may lie anywhere: a
program can build a list over an hour, with other data between the cells.

But the processor cannot load a cell before it knows the address, and the address is in the cell before it. A load
takes about four cycles even when the data is in the nearest cache. So the walk costs at least that much for each
cell, however little is done with it. The processor could do many additions and comparisons in this time, but it has
nothing to work on.

## Guessing where the next cells are

Most lists were not built over an hour. A loop built them in one go, or the collector moved them, and then the cells
lie side by side, each 16 bytes above or below the one before.

So if we know where one cell is, we have a good guess for the next eight. Arinsal reads all eight at the guessed
addresses at once, and then compares the eight links it found with the guess. If all of them agree, these are the
cells the list names, and their eight bytes are taken together. If one link disagrees, nothing of the block is used,
and the walk goes on by the links. Working with a guessed value and checking it afterwards is known as *value
prediction*, a form of *speculation*.

```
the list:        "abcdefgh..."     each cell: [ byte | link ]

address   1000      1016      1032      1048            1112
         [a|1016]  [b|1032]  [c|1048]  [d|1064]  ...   [h|1128]
            |         |         |         |               |
            +---------+----- read at once ----------------+
                      then compare: 1016 1032 1048 1064 ... 1128
```

What makes this safe is that a guess is never believed. The memory beside a list may hold anything, also an older list
that looks similar, but a block is taken only if the links themselves lead through it. There is also the question
whether we may read the guessed address at all. Arinsal reads ahead only within the used part of the heap of the
process, of its old heap and of its newest heap fragment. Cells elsewhere, for example in a literal of a module, are
followed by their links.

## When the guess does not pay

A wrong guess costs time, and a short list ends before a block has paid for itself. So every walk begins with 16 cells
by their links. Then it looks at only two addresses: those where the last cells of the next two blocks would be. If
these two link on as guessed, the blocks are tried. If not, the walk follows 16 more cells by their links and looks
again.

A list of fewer than 32 cells therefore never reaches the block code. A scattered list costs its single steps and one
look for every 16 cells.

## One walk over iodata instead of two

`iolist_to_binary/1` does not know how much memory the result needs until it has seen the whole argument. The argument
can also be wrong at its very end. OTP solves both with a first walk that checks everything and adds up the sizes.
Then it allocates the result, and a second walk copies. The result has the exact size from the start, and an error
leaves nothing behind. The price is that every cell is visited twice.

We can save the second walk if the first one keeps what it finds. It cannot write into the result, because its size is
not known, so Arinsal collects the output beside it, in a *staging buffer*:

- Bytes, and binaries of up to 256 bytes, are copied into the stage. It begins with 4 KiB on the stack, so a small
  call allocates nothing for it. After that come chunks of 16 to 256 KiB. A full chunk is never moved or made larger.
- A longer binary is only noted: which one, which part of it, and between which staged bytes it belongs. The same is
  done in `list_to_bitstring/1` for a binary that is no whole number of bytes.

Take `iolist_to_binary(["HTTP/1.1 200 OK\r\n", Headers, Body])` with a body of 50 KB. The status line and the short
headers go into the stage as they are found, and the body becomes one note. At the end of the walk the size is known
and everything is valid. Now the result is allocated, once and in its exact size as in OTP, and filled from the stage
and the notes. Each chunk is freed as soon as it has been read.

`iolist_to_iovec/1` uses the same walk. A binary that OTP puts into the vector as it is becomes an element of the
vector, and the rest goes into the common binary.

Nested iodata needs a stack of the places to return to. OTP begins with 16 entries and allocates a larger stack when
they are used up. Arinsal begins with 256, and does not note a place where nothing is left to do. So iodata such as
`[[[A, B], C], D]`, which gets one level deeper with every append, can be 256 levels deep before the walk allocates.

## Making a list from bytes

In the other direction there is nothing to guess. `binary_to_list/1` knows the length, so it reserves all cells in one
piece. Then the address of each cell is known before the first is written, and so is every link. OTP writes one cell
at a time, which is short and simple. Arinsal makes eight cells from one load of eight bytes with four stores of two
cells each, if there are at least 16 bytes.

The same is done in `binary:bin_to_list/1,2,3`, `bitstring_to_list/1`, `atom_to_list/1`, `integer_to_list/1,2` and
`float_to_list/1,2`. It needs the AVX2 instructions of x86-64. Other processors, arm64 among them, and bits that do
not begin at a byte boundary use single cells.

## The collector moves these lists again

A new list is often moved soon after it was made. If a result does not fit on the heap, the function puts it into a
*heap fragment* beside the heap, and a collection follows when the function returns. The result is alive then, so it
is moved. In a loop over `binary_to_list/1` of 1 KB this happens in every third turn, with 1,024 cells each time, in
OTP as well.

OTP already has a short way for a fragment in which everything is alive. It copies the fragment from the first word to
the last, without asking for each object whether somebody needs it. Afterwards it sweeps over the copy and corrects
each reference, because the objects have new addresses. So every cell is visited twice.

But the fragment moves as a whole. If the list begins at address 1000 and its copy at 5000, every reference into the
fragment changes by the same 4,000. The collector can correct it while it copies, and nothing is left for the sweep.
This holds as long as the objects refer only to their own fragment, as a fresh list of bytes does. At the first object
that refers to something else, or is not a list cell, tuple, float, large integer or binary on the heap, the sweep
takes over. The objects lie in the same order as in OTP.

A list on the ordinary heap is moved by the sweep itself: it finds a reference to a cell, moves the cell to the end of
the new heap, comes to that cell, finds the next reference, and so on. When the cells land one behind the other in
this way, and their heads need no work, Arinsal stays in one loop and moves the run, in blocks of eight where the old
cells were adjacent. It looks for such a run at every eighth cell of this kind, so short lists stay in the sweep. The
order in the new heap and the choice between new and old heap are those of OTP.

## Reductions, yields and memory

A long conversion must not keep the scheduler for itself, so it counts its work. OTP counts both walks. Arinsal counts
an eighth of a reduction for each cell, each end of a list, each block of eight cells, each noted binary and each 32
bytes copied into the result. That is never more than OTP counts, and often less. `lists:reverse/1,2` counts as in
OTP. `iolist_to_iovec/1` counts every cell of its walk, because the stack trace of a failed call shows whether it had
yielded before.

When the reductions are used up, the call notes where it is and lets other processes run. The bytes collected on the
stack move into a chunk first. As in OTP, the process does not collect garbage while such a call is unfinished. If the
process is killed, the stage is freed with it.

The price of the single walk is memory. While the result is filled, the staged bytes exist twice, less the chunks that
were already read. Long binaries are not staged, so this concerns bytes in lists and short binaries.

## What a program can notice

The results are the same, also in their representation: which argument is returned unchanged, whether a binary lies on
the heap or outside of it, and the segments of `iolist_to_iovec/1`. The first error in the argument is reported with
the same class, reason, stack trace and `error_info`, and `badarg` and `system_limit` come in the same order.

A conversion can cost fewer reductions than in OTP and then yields less often.

## Measurements

x86-64 (Ryzen, AVX2), one scheduler, processor cycles and instructions in user mode for each byte of the result, or
for each cell with `lists:reverse/1`. The values are medians of rotated runs, and all runs gave the same results. "Two
walks" is Arinsal with OTP's two walks and single cells.

| Workload | OTP, cycles | two walks | Arinsal | OTP, instructions | two walks | Arinsal |
|---|---:|---:|---:|---:|---:|---:|
| `list_to_binary/1`, flat, 1 KiB | 9.62 | 4.51 | 1.29 | 38.5 | 15.6 | 7.9 |
| `list_to_binary/1`, flat, 8,000 bytes | 9.26 | 8.23 | 1.10 | 37.4 | 29.0 | 6.6 |
| `iolist_to_binary/1`, nested, 1 KiB | 11.68 | 6.59 | 5.27 | 73.6 | 40.7 | 32.7 |
| `iolist_to_binary/1`, 1 KB in binaries of 1 to 40 bytes | 4.27 | 3.98 | 1.79 | 26.2 | 26.2 | 11.4 |
| `Enum.join/2`, 100 strings (692 bytes) | 15.42 | 9.81 | 7.79 | 63.5 | 48.4 | 39.4 |
| `lists:reverse/1`, 10,000 cells | 9.90 | 8.65 | 2.34 | 27.6 | 25.4 | 12.4 |
| `lists:reverse/1`, 100 cells | 7.85 | 7.13 | 4.85 | 26.9 | 25.4 | 21.9 |
| build and collect a live list of 1,000 bytes | 41.35 | 20.55 | 10.05 | 84.9 | 74.9 | 45.2 |
| `binary_to_list/1`, 1,024 bytes | 4.51 | 4.77 | 3.41 | 26.5 | 24.2 | 17.8 |

Three cases gain nothing. Lists of up to 40 cells cost what they did with two walks, within a few percent either way.
Binaries of 300 to 400 bytes inside iodata, which are noted and not staged, cost 1 to 6% more for each byte than with
two walks; from 1,000 bytes on the difference is gone. Lists whose cells are not adjacent gain nothing from the
blocks.

## Summary

- Following a list costs one load latency for each cell. Where the cells are adjacent, Arinsal reads eight at guessed
  addresses and uses them only if their links confirm the guess.
- iodata is walked once. The bytes wait in a stage until the size is known and the whole argument is valid.
- A list from bytes is written in blocks of eight cells on processors with AVX2.
- The collector corrects references within a new fragment while it copies it, and moves runs of cells in one loop.
- The price is memory for the staged bytes while the result is filled.

## For those who change this code

**Limits.** The walk follows 16 cells before its first look, `lists:reverse` 17. The look and the single steps are
inline, and the blocks are a call. The block step exists for AVX2 and in portable code, which arm64 uses; the
processor is asked at run time. There is one algorithm above both.

**Work between two yields.** One tick, an eighth of a reduction, is bounded also for a list scattered over slow
memory. It is one dependent read of a cell, one header of a binary and at most 256 bytes copied; or one block, which
is three cache lines whose addresses do not depend on each other; or 32 bytes copied into the result. A time slice has
at most 32,000 ticks. The state of an unfinished call is held by a magic binary, whose destructor frees all of it.

**The collector.** The forwarding words left in the old cells are those of the sweep that moves one cell at a time. In
a debug build the collector checks that nothing in front of the place where the sweep begins refers to memory outside
the moved fragments.

**Tests.**

- `crates/term/src/raw/cons_run/tests.rs`: every implementation of the block step against a walk by single cells, with
  a break at each position.
- `crates/term/src/raw/byte_cells.rs`: every size and alignment of the cells made from bytes.
- `crates/vm/tests/bifs/iolist_byte_stage.rs` and `lists_reverse_interval.rs`,
  `crates/vm/tests/gc/list_move_differential.rs`: comparison with OTP 29.1.1 at the edges of stage, chunks and noted
  binaries, with bit offsets, late errors, yields with collections and kills, and lists that ascend, descend, mix and
  cross heap areas.
- `crates/vm/tests/gc/closed_fragments_differential.rs`: random results in fragments, with references to the heap, to
  literals and to other fragments; contents, sharing and heap sizes are compared.
- `crates/vm/tests/gc/live_fragment_copy.rs`: every word of the new heap against a model of OTP's copy and sweep.
