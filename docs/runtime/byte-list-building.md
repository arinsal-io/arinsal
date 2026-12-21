# Lists to binaries, `lists:reverse` and moving lists

`iolist_to_binary/1`, `list_to_binary/1`, `binary:list_to_bin/1`, `list_to_bitstring/1`,
`iolist_to_iovec/1`, `iolist_size/1`, `lists:reverse/1,2` and the garbage collector's move of
list cells share two mechanisms that OTP does not have: they read cells in blocks, and the
conversions gather their output in one walk.

## Blocks of cells

A list walk follows one pointer per cell, so it is bound by the latency of a load: about four
cycles per cell however little work a cell needs. But most lists were built by a loop or moved by
the collector and lie in consecutive cells, 16 bytes up or down from one to the next.

`term/raw/cons_run.rs` uses that. After sixteen single cells it looks at the address where the
sixteenth cell from here would be. If that cell links on as predicted, it reads eight cells at the
predicted addresses at once and compares all eight links (and, where bytes are wanted, the eight
heads) with the prediction. Only if everything matches is the block taken, so a block consists of
the cells the pointers name, whatever the memory next to a list holds. Blocks continue while the
last cell of the next one passes the look ahead; otherwise eight cells are followed singly and the
walk looks again. A list that is not adjacent costs its single steps and one look per eight
cells.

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
  as a reference with its position between the staged bytes.

Then the exact size is known. The result is allocated once, as in OTP (on the heap up to 64
bytes, reference counted above), and filled from the stage and the references; a chunk is freed
as soon as it is read. There is no second walk. `iolist_to_iovec/1` is the same
walk: a referenced leaf that OTP puts into the vector as it is becomes an element, the rest goes to
the common binary.

The stack of pending tails has 256 entries inline instead of 16, and an empty tail is not pushed,
so left-nested iodata does not allocate for it.

## The collector

When a cell has been moved right behind the reference to it and its head needs no scan, the sweep
would find the reference to the next cell there and move that one behind it, and so on. The
collector now does this in one loop, whole blocks at a time where the source cells are adjacent.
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

## What stays identical

Results and their representation, which term is returned unchanged, the segments of
`iolist_to_iovec/1`, the first error and its class, reason, stack trace and `error_info`, and the
order of `badarg` and `system_limit`. Reductions are lower and yields fewer.

## Measured effect

x86-64 (Ryzen, AVX2), one scheduler, user cycles and instructions per output byte (per cell for
`lists:reverse/1`), medians of rotated runs with the same result digest.

| Workload | erts cycles | before | now | erts instr. | before | now |
|---|---:|---:|---:|---:|---:|---:|
| `list_to_binary/1`, flat 1 KiB | 10.30 | 4.88 | 1.63 | 39.8 | 16.5 | 8.9 |
| `list_to_binary/1`, flat 8,000 B | 10.56 | 8.36 | 1.07 | 37.4 | 29.0 | 6.5 |
| `iolist_to_binary/1`, nested 1 KiB | 12.29 | 6.32 | 5.31 | 73.6 | 40.7 | 33.4 |
| `iolist_to_binary/1`, 1 KB of 1-40 byte leaves | 4.35 | 3.69 | 1.87 | 26.1 | 26.1 | 11.3 |
| `iolist_size/1`, nested 1 KiB | 5.20 | 5.37 | 4.42 | 34.2 | 29.7 | 29.3 |
| `Enum.join/2`, 100 strings (692 B) | 15.36 | 12.03 | 11.11 | 63.4 | 48.0 | 39.4 |
| `lists:reverse/1`, 10,000 cells | 10.10 | 8.69 | 2.83 | 27.6 | 25.4 | 12.0 |
| `lists:reverse/1`, 100 cells | 10.30 | 9.19 | 7.49 | 26.7 | 25.2 | 21.8 |
| collect a live list of 1,000 bytes | 42.25 | 20.87 | 10.35 | 84.9 | 74.9 | 45.0 |

Lists of up to 16 cells take the single steps only and stay within a few cycles per call of the
earlier code. A `lists:reverse/1` of 17 to 31 cells pays for one look ahead that finds nothing,
10 to 15 cycles per call. Lists whose cells are not adjacent gain nothing from blocks.

Tests: `crates/term/src/raw/cons_run/tests.rs` checks every block implementation against a
cell-by-cell walk, with a break at each position. `crates/vm/tests/bifs/iolist_byte_stage.rs`,
`lists_reverse_interval.rs` and `crates/vm/tests/gc/list_move_differential.rs` compare with OTP
29.1.1: stage, chunk and leaf edges, bit offsets, late errors, traps with collection and kill,
lists that ascend, descend, mix and cross heap areas.
