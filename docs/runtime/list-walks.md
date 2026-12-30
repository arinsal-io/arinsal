# Searching and subtracting lists

`lists:member(X, List)` on a list of 100 small integers that does not contain X has very little to do: compare 100
words. A processor compares several words in one cycle, and still OTP 29.1.1 needs 375 cycles, almost four for each
element. Nearly all of this time is spent waiting, and not for the elements, but for the links between them. Arinsal
executes more instructions for this call, 1,022 instead of 826, and needs 218 cycles.

The page is about the functions that look at a list in order: `lists:keyfind/3`, `lists:keymember/3`,
`lists:keysearch/3`, `lists:member/2` and `--/2`.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Following a list | pointer chasing | pointer chasing with a predicted link: the next address is guessed from the distance of the cells, and checked before it is used |
| Is this element the key? | one loop for small integers, one for other values of one word, one with the general comparison for the rest | the same, and loops of their own for floats and for binaries |
| `--/2`, at most 16 terms on one side | linear search in an array of 16 | the same; a 256-bit filter in front of it when the array holds the terms to remove |
| `--/2`, longer lists | red-black tree | the same |
| Work | n steps, each waits for the one before | n steps, several at a time if the cells are at an even distance |
| `lists:keyfind/3` with a binary key, 100 tuples | 1,653 cycles | 765 cycles |
| Cost | the wait for each link | often a few more instructions for each cell; no gain when the cells are scattered or the list has fewer than nine cells |

## The next cell is where we expect it

A cell holds an element and a link to the next cell. The simple walk loads the link, goes there, and loads the next
one. This is right for every list, because a link can lead anywhere. But a load takes about four cycles, and the next
load cannot begin before it, since its address is not known yet. So 100 cells cost almost 400 cycles, however little
is done with them.

Now look at the addresses in a typical list. A list made in one go, or moved by the garbage collector, has its cells
16 bytes apart. If the list was built together with the pairs in it, there may be a pair between any two cells, and
the distance is 40 bytes. In both cases the distance is the same from cell to cell.

So we do not have to wait for the link to know where it leads. Arinsal adds the distance to the address of the cell
and goes on there. When the link has arrived, it is compared with this address:

```
cells at     1000      1040      1080      1120
distance     40        40        40

at 1000:     expect 1040;   link says 1040;   go on at 1040
at 1040:     expect 1080;   link says 1080;   go on at 1080
at 1080:     expect 1120;   link says 5008;   go on at 5008 and measure the distance again
```

At first this looks like more work and no gain, because the link is still loaded and there is a comparison on top. The
gain comes from the way a processor handles a comparison. It does not wait for the result, but predicts it and works
on. As long as the prediction "the link is as expected" is right, the addresses come from additions, which take one
cycle, and the loads of several cells overlap. This is *value prediction* done in software, with the *branch
predictor* of the processor as the part that takes the risk.

The program itself never uses a cell to which no link has led. The comparison comes first, so nothing is read beside
the list, and no question arises whether that memory may be read. In this the walk differs from the [blocks of eight
cells](byte-list-building.md#guessing-where-the-next-cells-are) used for bytes, which read first and check afterwards.
Blocks need cells that are exactly adjacent; this walk only needs an even distance.

## When the distance changes

A wrong guess throws away the work that was begun, which costs about as much as four cells. In a list whose cells are
at random distances this would happen all the time. So the walk begins with eight cells by their links and only then
measures the distance to the next one. After a wrong guess it follows 16 cells by their links before it tries again.

A list of up to eight cells is never guessed at. A list in random order costs what it cost before: 860 cycles instead
of 861 in OTP.

## What is done with a cell

When the walk no longer waits, the work for each element counts. A search with a key in tuples asks three questions:
is the element a tuple, is it long enough, and is the key equal?

The first two are answered by one comparison. The header of a tuple holds its size and a mark that says "tuple". If
the header is rotated so that the mark comes to the top, anything that is not a tuple looks like a very large number,
and one check of a range rejects it together with the tuples that are too short.

The third question depends on the key, and the key does not change during the search. So OTP looks at its kind once,
before the loop, and has a loop for small integers, one for other values that fit in a word, and one for the rest.
Arinsal divides the rest further:

- An atom, or another value that fits in a word, is equal only to the same word.
- A small integer is also equal to a float, since `1 == 1.0`. Only elements on the heap can be floats, so only those
  are looked at.
- A float is compared with floats in the loop itself.
- A binary is compared with binaries directly.
- For tuples, lists, maps, large integers and mixed numbers the general comparison is called, which can handle nested
  terms and needs a stack for that.

## Subtraction

`List -- Remove` takes the first occurrence of each term in `Remove` out of `List`. OTP chooses the way by the sizes.
If the left list has at most 16 terms, it is copied into an array, and each term of the right list is searched there.
Otherwise, if the right list has at most 16 terms, that one goes into the array, and each term of the left list is
searched. If both are longer, the right list becomes a red-black tree. For a handful of terms an array is better than
a tree or a hash table, because there is nothing to build.

Arinsal keeps this. But look at a call that removes 10 numbers from 100. Most of the 100 are not among the 10, so most
searches run through the whole array and find nothing. The processor also predicts the end of such a short loop badly.

It would be good to know in advance that a search is useless. A small *Bloom filter* with a single hash function tells
us: 256 bits, one of them set for each term in the array. Before a search, Arinsal hashes the term and looks at its
bit. If the bit is clear, the term is certainly not in the array. If it is set, we have to search; with 16 terms in
the array that happens in vain for at most one term in 16.

This works only for terms that fit in a word, for which equal means the same word. Terms on the heap are always
searched. The filter stands only in front of the right list. If the array holds the left list, it shrinks with every
hit, and the last few searches are so short that a filter would cost more than it saves. The filter would help there
with four or more terms left and hurt with one or two, and such calls often end with one or two.

## What a program can notice

Nothing but the time. The results are the same, also which of several equal tuples is found, and numbers that are
equal but not identical (`1` and `1.0`) are treated as in OTP. Exceptions carry the same `error_info`. The reductions
are the same as well, and a long call yields at the same place: a search that the filter left out is counted as if it
had been made. When nothing is left of the left list, the rest of the right one is still walked to its end, because it
could be improper, and this costs the reductions it costs in OTP.

## Measurements

x86-64 (Ryzen 9700X), one scheduler, processor cycles in user mode for each call, instructions in brackets, medians of
rotated runs. The lists have 100 elements and the element that is found is at a random place, unless the row says
otherwise. "By links" is Arinsal without what this page describes.

| Workload | OTP 29.1.1 | By links | Arinsal |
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

For comparison, the same search in Go, over a linked list of pointers to structs, takes 265 cycles (326 instructions)
for a pair and 254 for an integer.

The cycles of the short rows and of `--/2` depend on where the linker happens to put the loops. The code of the middle
column, linked in seven different orders, took between 1,820 and 2,431 cycles for 100 integers less 10. The
instructions do not depend on it.

## Summary

- A walk over a list spends its time waiting for links, because each load needs the result of the one before.
- Arinsal computes where the next cell should be, goes on there, and compares the link when it arrives. No cell is
  used before a link has led to it.
- Short and scattered lists are followed by their links and gain nothing.
- The kind of the key is looked at once, before the search; floats and binaries have loops of their own.
- In `--/2`, a filter of 256 bits saves most of the searches that would find nothing.

## For those who change this code

- **The guess must stay hidden from the compiler.** After the comparison the compiler knows that the guess and the
  link are equal, and it may continue with the link, which brings the wait back. An empty assembler instruction
  prevents this, on x86-64 and arm64 alike.
- **The budget** of a call is counted in both loops, the one by links and the one that guesses.
- **Registers.** The comparison for terms on the heap and the end of a subtraction are functions of their own, so that
  the loops over words in registers do not save registers for calls they do not make. The end of the result and the
  free part of the heap stay in registers while a subtraction adds to its result.

Tests:

- `crates/term/src/raw/cons_walk/tests.rs` compares the walk with a plain one: even distances, a change at every cell,
  distances that keep changing, and every budget.
- `a_walk_reads_no_cell_behind_the_last_one` in `crates/vm/src/natives/erl_bif_lists.rs` puts the last cell in front
  of memory that cannot be read.
- `crates/vm/tests/bifs/list_walks_differential.rs` compares random lists with OTP 29.1.1: every kind of key, elements
  that are no tuples or too short, improper tails, positions out of range, cells at even, changing and random
  distances, pauses, and reductions.
