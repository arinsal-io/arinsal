# Searching and subtracting lists

`lists:keyfind/3`, `lists:keymember/3`, `lists:keysearch/3` and `lists:member/2` look at the terms of a
list in order and answer with the first that fits. `--/2` removes the first occurrence of each term of one list
from the other. OTP 29.1.1 follows the links of the list, since a list can lie anywhere in memory, and each
link names the place of the next cell.

A processor needs four to five cycles to load a link, and it cannot load the next one before. This is what a
walk costs, however little it does with a cell. But most lists were built in one go or moved by the
collector, so their cells are at an even distance. Arinsal computes the place of the next cell from this
distance and checks it against the link. The check is made before the cell is used, so the walk reads the cells
that the links name, in their order, and nothing else. The processor can work on several cells at a time.

## What stays the same

Results, including which of several equal tuples is found, and numbers that are equal but not
identical (`1` and `1.0`); exceptions with their `error_info`, reductions, and where a long call yields.

## Walking a list

The cells of a list are 16 bytes apart when it was made in one go or moved by the collector, and 40
when each cell is followed by its pair. The walk follows eight cells singly and takes the distance to the next
one. It goes on at the address one distance further, and compares this address with the link of the cell
when the link has arrived. The processor predicts the comparison, so the latencies overlap.

When a comparison fails, the walk goes on from the link itself, follows sixteen cells singly and takes the
distance anew. A list of up to eight cells is followed singly all the way.

The code is `walk_cells` in `term/raw/cons_walk.rs`, for x86-64 and arm64 alike. It counts the cells
against the budget of the call in both of its loops.

## What is done with a cell

- **Is it a tuple that long?** One rotation and one comparison answer "is a tuple" and "has this
  position" together.
- **An immediate key.** The same word is the only equal term. A small integer is also equal to a
  float, which is looked at only for elements that are on the heap.
- **A float key** is compared with floats in the loop.
- **Two binaries or bitstrings** are compared directly. The general comparison of two terms, with its
  stack, is called for what is left: tuples, lists, maps, large integers and mixed numbers.

## Subtraction

OTP copies the left list to an array when it has at most 16 terms, and otherwise the right one when
that has at most 16, and scans the array for every term of the other list. Most scans find nothing,
and the processor predicts the end of such a scan wrongly.

Arinsal does the same. When the array holds the right list, the terms to remove, a filter of 256
bits stands in front of the scan. It has one bit for the hash of each term of the array. An
immediate whose bit is clear is in no array element, because only the same word is equal to it, and
the scan is left out. Its comparisons are counted all the same. Terms on the heap are always
scanned for. When the array holds the left list there is no filter. It would make the walk faster
while four or more terms are left, and slower for one or two, which is how such calls often end.

A scan for an immediate compares words. The general comparison is a function of its own, called for
terms on the heap only, so the loop over immediates keeps its state in registers. The end of the
result and the free part of the heap stay in registers as well, here and in the last stage of the
tree.

Once nothing is left of the left list, the rest of the right one can only be found improper. It is
walked to its end like any list whose length is wanted, and costs the reductions it costs in OTP.

Longer lists use OTP's red-black tree.

## Measured effect

x86-64 (Ryzen 9700X), one scheduler, user cycles (instructions) per call, medians of rotated runs.
"Before" is the same runtime without what this page describes. Lists have 100 elements and the hit is
at a random place unless the row says otherwise.

| Workload | erts | before | now |
|---|---:|---:|---:|
| `keyfind/3`, small integer | 273 (1,095) | 284 (1,304) | 231 (1,179) |
| `keyfind/3`, atom | 271 (1,043) | 275 (1,056) | 227 (1,031) |
| `keyfind/3`, float | 345 (1,573) | 1,693 (11,679) | 305 (1,316) |
| `keyfind/3`, binary | 1,653 (9,570) | 1,844 (10,049) | 765 (5,259) |
| `keyfind/3`, small integer, cells in random order | 861 (1,097) | 850 (1,304) | 860 (1,115) |
| `keyfind/3`, small integer, 3 elements | 47 (167) | 43 (181) | 44 (163) |
| `member/2`, small integer | 259 (475) | 254 (536) | 192 (565) |
| `member/2`, small integer, not found | 375 (826) | 378 (935) | 218 (1,022) |
| `member/2`, binary | 1,353 (5,841) | 1,230 (5,213) | 841 (3,819) |
| `member/2`, small integer, 8 elements | 59 (150) | 54 (164) | 54 (164) |
| `--/2`, 100 integers less 10 | 2,748 (11,686) | 2,208 (11,201) | 1,093 (5,606) |
| `--/2`, 100 binaries less 10 | 18,489 (121,524) | 24,329 (107,262) | 10,470 (73,221) |
| `--/2`, 10 integers less 3 | 266 (918) | 206 (838) | 208 (763) |
| `--/2`, 100 integers less 31 | 4,906 (18,140) | 5,718 (19,497) | 4,788 (18,180) |
| `--/2`, 10 integers less 100 | 1,748 (8,636) | 1,586 (7,483) | 1,238 (6,023) |

The search of a pair in Go, over a linked list of pointers to structs, takes 265 cycles (326
instructions), and the search of an integer 254.

A list whose cells are at random distances costs what it did.

The cycles of the short rows and of `--/2` depend on where the linker puts the loops: the same code
of "before", linked in seven orders, took between 1,820 and 2,431 cycles for 100 integers less 10.
The instructions do not depend on it.

Tests: `crates/term/src/raw/cons_walk/tests.rs` compares the walk with a plain one, for even
distances, a change at every cell and distances that keep changing, and every budget.
`crates/vm/tests/bifs/list_walks_differential.rs` compares random lists with OTP 29.1.1: every kind
of key, elements that are no tuples or too short, improper tails, positions out of range, cells at
even, changing and random distances, pauses, and reductions.
