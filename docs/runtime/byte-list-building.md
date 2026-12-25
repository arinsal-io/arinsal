# Lists to binaries, binaries to lists, `lists:reverse` and moving lists

`iolist_to_binary/1`, `list_to_binary/1`, `binary:list_to_bin/1`, `list_to_bitstring/1`,
`iolist_to_iovec/1`, `iolist_size/1` and `lists:reverse/1,2` go through a list cell by cell, and so does the
garbage collector when it moves one. OTP 29.1.1 follows the link of every cell, which is right for any list. The
conversions walk twice: the first walk checks everything and finds the size, so that an error leaves nothing behind
and the result is allocated once, and the second one copies.

Most lists lie in one piece, because a loop built them or the collector moved them. Where the links confirm this,
Arinsal takes eight cells at once. The conversions collect their output during the walk that checks and
sizes it; the result is still allocated once, when everything is known to be valid.

## What stays the same

Results and their representation, which term is returned unchanged, the segments of
`iolist_to_iovec/1`, the first error and its class, reason, stack trace and `error_info`, and the
order of `badarg` and `system_limit`.

A call can cost fewer reductions than in OTP and yield less often, see
[Reductions, yields and memory](#reductions-yields-and-memory).

## Blocks of cells

A list walk follows one pointer per cell, so it is bound by the latency of a load: about four
cycles per cell however little work a cell needs. But most lists were built by a loop or moved by
the collector and lie in consecutive cells, 16 bytes up or down from one to the next.

`term/raw/cons_run.rs` uses that. A walk follows sixteen cells singly (`lists:reverse`
seventeen), then looks at the two addresses where the last cells of the next two blocks of eight
would be. If both link on as predicted, it reads eight cells at the predicted addresses at once and
compares all eight links (and, where bytes are wanted, the eight heads) with the prediction. Only
if everything matches is the block taken, so a block consists of the cells the pointers name,
whatever the memory next to a list holds. Otherwise the walk follows sixteen more cells singly and
looks again. The look ahead is inline and the blocks are a call, so a list of fewer than 32 cells
never pays for the call, and a list that is not adjacent costs its single steps and one look per
sixteen cells.

Predicted addresses are read only inside the used part of the process's young heap, old heap and
newest heap fragment. Other cells (literals, older fragments) are followed singly.

There is one algorithm with two implementations of the block step, chosen once by the CPU, as the
JIT chooses its instructions: AVX2, and portable code that arm64 uses.

## Gathering

OTP walks the argument to validate and size it, allocates the result, and walks it again to copy.
Here one walk in the same order, with the same checks, also collects the output:

- bytes, and leaves of up to 256 bytes, are copied into a *stage*: 4 KiB on the stack, then
  chunks of 16 to 256 KiB. A full chunk is never moved or resized;
- a longer leaf, and in `list_to_bitstring/1` one that is no whole number of bytes, is recorded
  as a reference with its position between the staged bytes and its own start and length, so
  that filling the result does not decode the leaf again.

Then the exact size is known. The result is allocated once, as in OTP (on the heap up to 64
bytes, reference counted above), and filled from the stage and the references; a chunk is freed
as soon as it is read. There is no second walk. `iolist_to_iovec/1` is the same
walk: a referenced leaf that OTP puts into the vector as it is becomes an element, the rest goes to
the common binary.

The stack of pending tails has 256 entries inline instead of 16, and an empty tail is not pushed,
so left-nested iodata does not allocate for it.

## Binaries to lists

`binary_to_list/1,3`, `binary:bin_to_list/1,2,3`, `bitstring_to_list/1`, `atom_to_list/1`,
`integer_to_list/1,2` and `float_to_list/1,2` make a list whose length is known, in one piece of
memory. OTP writes one cell a turn, and so does Arinsal for fewer than 16 bytes. From there on it
makes eight cells at a time: both words of a cell follow from its byte and its address, so one load
of eight bytes gives four stores of two cells each. This takes AVX2, which is looked up once; other
processors, arm64 and bytes that do not start at a byte boundary keep the single cells.

## The collector

A result that does not fit on the heap is put in a heap fragment, and a collection follows when
the function returns. The result is alive then: a loop over `binary_to_list/1` of 1 KB collects in
every third turn and moves 1,024 cells each time, in OTP as well. When a fragment is completely
alive, OTP copies it word by word and then sweeps the copy to correct each reference in it.

Such a result mostly refers to nothing but itself. The collector therefore corrects the references
within the fragment while it copies, as the new address of everything in it is known: the fragment
moves as a whole. A list cell or a tuple is checked, copied and corrected in one pass. This goes on
from the start of the fragment up to the first object that refers to something else or is of
another kind than a list cell, tuple, float, large integer or binary on the heap. The sweep begins
there. The order of the objects is that of OTP. In a debug build the collector then checks that
nothing in front of the sweep refers to a place outside the moved fragments.

When a cell has been moved right behind the reference to it and its head needs no scan, the sweep
would find the reference to the next cell there and move that one behind it, and so on. The
collector now does this in one loop, whole blocks at a time where the source cells are adjacent.
It enters the loop at every eighth such cell, so short lists stay in the sweep.
The order of objects in the new heap, the choice between new and old heap and the forwarding
words are those of the cell-by-cell sweep.

## Reductions, yields and memory

A walk counts one tick, an eighth of a reduction, per cell, list end or block of eight cells.
Publication counts one per reference and one per 32 bytes copied. These are at most the counts of
OTP's two walks, and there is one rounding instead of two, so a call never costs more reductions
than in OTP. `iolist_to_iovec/1` counts every cell of its walk: the stack trace of a failed call
shows whether it had trapped before. `lists:reverse/1,2` charges as OTP does.

A tick is bounded work, also for a list scattered over slow memory: one dependent cell read, one
leaf header and at most 256 bytes copied; or one block, which is three cache lines whose addresses
do not depend on one another; or 32 bytes copied. A slice has at most 32,000 ticks.

A call that runs out of reductions parks its cursor, references and stage in a magic binary, with
collection disabled as in OTP. The bytes on the stack move to a chunk first. The destructor of the
state frees all of it, so nothing is left after an error, the result or the exit of the process.
While a result is filled, its staged part exists twice, less the chunks already read.

## Measured effect

x86-64 (Ryzen, AVX2), one scheduler, user cycles and instructions per output byte (per cell for
`lists:reverse/1`), medians of rotated runs with the same result digest. "Before" is the same
runtime with OTP's two walks and cell-by-cell loops.

| Workload | erts cycles | before | now | erts instr. | before | now |
|---|---:|---:|---:|---:|---:|---:|
| `list_to_binary/1`, flat 1 KiB | 9.62 | 4.51 | 1.29 | 38.5 | 15.6 | 7.9 |
| `list_to_binary/1`, flat 8,000 B | 9.26 | 8.23 | 1.10 | 37.4 | 29.0 | 6.6 |
| `iolist_to_binary/1`, nested 1 KiB | 11.68 | 6.59 | 5.27 | 73.6 | 40.7 | 32.7 |
| `iolist_to_binary/1`, 1 KB of 1-40 byte leaves | 4.27 | 3.98 | 1.79 | 26.2 | 26.2 | 11.4 |
| `Enum.join/2`, 100 strings (692 B) | 15.42 | 9.81 | 7.79 | 63.5 | 48.4 | 39.4 |
| `lists:reverse/1`, 10,000 cells | 9.90 | 8.65 | 2.34 | 27.6 | 25.4 | 12.4 |
| `lists:reverse/1`, 100 cells | 7.85 | 7.13 | 4.85 | 26.9 | 25.4 | 21.9 |
| build and collect a live list of 1,000 bytes | 41.35 | 20.55 | 10.05 | 84.9 | 74.9 | 45.2 |
| `binary_to_list/1`, 1,024 bytes | 4.51 | 4.77 | 3.41 | 26.5 | 24.2 | 17.8 |

Lists of up to 40 cells cost what they did before, within a few percent either way. Leaves of 300
to 400 bytes, which are referenced and not staged, cost 1 to 6% more per byte than before; from
1,000 bytes on the difference is gone. Lists whose cells are not adjacent gain nothing from blocks.

Tests: `crates/term/src/raw/cons_run/tests.rs` checks every block implementation against a
cell-by-cell walk, with a break at each position. `crates/vm/tests/bifs/iolist_byte_stage.rs`,
`lists_reverse_interval.rs` and `crates/vm/tests/gc/list_move_differential.rs` compare with OTP
29.1.1: stage, chunk and leaf edges, bit offsets, late errors, traps with collection and kill,
lists that ascend, descend, mix and cross heap areas. `closed_fragments_differential.rs` there puts
random results into fragments, with references to the heap, literals and other fragments, collects,
and compares contents, sharing and heap sizes; `live_fragment_copy.rs` compares every word of the
new heap with a model of OTP's copy and sweep, for random graphs in fragments;
`crates/term/src/raw/byte_cells.rs` checks every size and alignment of the cells.
