# Walking a large map

Count some of the values of a map with a comprehension, `[1 || _ := V <- M, V >= 10]`. With 32,508 keys, OTP 29.1.1
needs 45 processor cycles for each pair and Arinsal 24. Both runtimes make the same terms on the way: for every pair a
tuple of four words, which the comprehension reads once and forgets.

Those tuples are part of the interface between the library `stdlib` and the runtime, so they have to stay. What can
change is how they are made. This page is about a loop that runs once for each pair of every map that is walked, and
about the work that it did twice.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Algorithm | depth-first walk of the tree with an explicit stack, in batches | the same |
| A level of the stack | 4 words: node, index of the child, number of children, pointer to them | 3 words: next child, end of the children, first child |
| Work for a child | address from pointer and index; index compared with the number | read through the pointer; pointer compared with the end |
| Link from a pair to the next | written when the next pair is made | written with the pair itself, since the place of the next one is known |
| Number of children of a node | bits counted by a library function on x86-64, one instruction on arm64 | one instruction on both |
| Length of a batch, form of its terms, reductions | | the same |
| `maps:fold/3`, 32,508 keys: instructions for each pair | 151 | 126 |
| Cost | | none in instructions; in maps of about 1,000 keys no gain in time |

`maps:fold/3`, `maps:foreach/2`, `maps:map/2`, `maps:filter/2`, comprehensions over a map and `maps:next/1` all walk in
this way. `maps:to_list/1`, `maps:keys/1` and `maps:values/1` build a list and have loops of their own, which are those
of OTP. On arm64 they follow a pointer as well, see [Loops that have a version for arm64](arm-loops.md).

## Batches

A map with more than 32 keys is a *hash array mapped trie*: a tree with up to 16 children for each node, whose leaves
are the pairs, see [Finding a key in a map](map-lookup.md#the-tree). An iterator has to visit the leaves from left to
right, and between two calls of `maps:next/1` it must remember where it was. To walk down from the root for every
pair would be slow. To turn the whole map into a list first would need memory for all pairs at once, and could keep
other processes waiting.

OTP does something between the two. It makes a *batch* of pairs at a time, as a chain of tuples. The last link of the
chain is not a pair but a note about where to go on:

```
 {k1, v1, ●}
          └─► {k2, v2, ●}
                       └─► {k3, v3, [Path | Map]}
```

`maps:next/1` only follows a link, until it meets the note and asks for the next batch. *Path* is an integer with four
bits for each level of the tree, the index of the child to take there. The first batch has at most 32 pairs, and the
later ones as many as the reductions of the process pay for, at most 1,000 for a fresh time slice.

This is a good design, and since the chain can be seen by programs that look into an iterator, Arinsal makes the same
one: the same pairs, the same lengths, the same paths, for the same reductions.

## A loop over the leaves

Let us look at the walk within a node with three leaves, `k1` to `k3`. For each of them OTP takes the pointer to the
children and the index from the current level, adds the two, reads the leaf, makes the tuple, increments the index,
and compares it with the number of children. Then it has the address of the new tuple, goes back to the tuple before
and writes the link there.

Two of these steps can be saved.

The first is the index. It is needed only when a batch ends, for the path. Within a node it is enough to move a
pointer from child to child until it reaches the end. The index can be computed from the pointer and the first child
when somebody asks for it, which is once for each level in a batch.

The second is the way back to the tuple before. The memory for a batch is reserved at once, and the tuples lie in it
one behind the other:

```
 word    0        1    2    3      4        5    6    7      8
         header   k1   v1   ● ──►  header   k2   v2   ● ──►  header  ...
```

So the address of the next tuple is known before there is one: it is the word behind this tuple. All four words are
written together, and the link is right as soon as the next pair is there. Only the last link of the batch points to
nothing. It is replaced by the note, one store for the whole batch.

When the walk goes down into a node, it has to know how many children this one has. A node stores only the children it
has, and a bitmap in its header tells which. Their number is the number of bits that are set. arm64 has an instruction
for this, `cnt`, and so have nearly all x86-64 processors, `popcnt`. An OTP that is built for every x86-64 processor
must not rely on it and calls a function. Arinsal asks the processor once and then uses the instruction.

Each of these is a small thing. Together they are 13 to 22 instructions for each pair. Most of the other instructions
of a walk are those of the function that is called with the pair.

## The path of a very deep map

The hash of a key has 64 bits, which are 16 levels of four bits. A map uses all of them only if its keys were chosen
to have nearly equal hashes. The path of such a map no longer fits in a small integer.

An integer in the runtime must not have zeros as its leading word, since comparisons, arithmetic and the external term
format rely on it. For trees with 15 or 16 levels OTP 29.1.1 can write such an integer, and the node crashes when a
program calls `term_to_binary/1` with the iterator. Arinsal computes the same number and writes it as an ordinary
integer.

## Where it does not gain

If one map of about 1,000 keys is walked again and again, the saved instructions save no time. For sizes from 900 to
1,300 keys, `maps:fold/3` was between 12 % faster and 4 % slower than with the loop of OTP, and the comprehension above
between 6 % faster and 10 % slower. Which of them it was depended on the order in which the runtime had been linked,
and it changed from one start to the next.

The batch of such a map is the whole map and takes 32 KB on the heap. Together with the pairs and the nodes this is
just what the first-level cache of the processor holds, 48 KB. This is probably the reason, but we have not proved it.
If the program walks 60 maps of 1,000 keys in turn, both walks are 16 % faster and `maps:next/1` 15 %.

## What a program can notice

The time. The order of the pairs, the terms inside an iterator, the size of the batches, the reductions, garbage
collections and call traces are those of OTP. The one difference is the integer in the iterator of a very deep map,
which can be used like any other.

## Measurements

AMD Ryzen 7 9700X (Zen 5), one core, user-space cycles and instructions for each pair with the function that is
called, medians of rotated runs. The keys are binaries. "Without" and "With" were each linked in two orders, so that
the place of the code in memory does not decide. One map is walked again and again.

| Walk | Keys | Cycles, OTP | Without | With | Instructions, OTP | Without | With |
|---|---:|---:|---:|---:|---:|---:|---:|
| `maps:fold/3` | 33 | 38 | 38 | 32 | 195 | 191 | 168 |
| | 200 | 34 | 32 | 30 | 168 | 158 | 145 |
| | 1,000 | 45 | 43 | 44 | 201 | 191 | 177 |
| | 32,508 | 43 | 38 | 33 | 151 | 141 | 126 |
| | 1,000,000 | 64 | 59 | 54 | 155 | 144 | 128 |
| comprehension | 33 | 39 | 27 | 24 | 143 | 130 | 115 |
| | 200 | 31 | 22 | 19 | 109 | 100 | 87 |
| | 1,000 | 45 | 32 | 36 | 143 | 136 | 122 |
| | 32,508 | 45 | 31 | 24 | 99 | 89 | 75 |
| | 1,000,000 | 66 | 52 | 46 | 96 | 86 | 70 |
| `maps:next/1` | 33 | 36 | 33 | 30 | 169 | 155 | 140 |
| | 200 | 28 | 27 | 25 | 134 | 124 | 111 |
| | 1,000 | 45 | 39 | 40 | 163 | 153 | 139 |
| | 32,508 | 39 | 35 | 31 | 119 | 108 | 94 |
| `maps:map/2` | 33 | 282 | 204 | 142 | 1,060 | 902 | 663 |
| | 1,000 | 334 | 272 | 133 | 1,205 | 1,050 | 581 |
| | 32,508 | 445 | 349 | 143 | 1,382 | 1,150 | 506 |
| | 1,000,000 | 557 | 465 | 196 | 1,692 | 1,339 | 479 |
| `maps:filter/2` | 33 | 68 | 55 | 52 | 343 | 287 | 272 |
| | 1,000 | 132 | 118 | 78 | 458 | 439 | 313 |
| | 32,508 | 168 | 134 | 69 | 514 | 445 | 260 |

Sixty maps of 1,000 keys, one after the other:

| Walk | Cycles, OTP | Without | With | Instructions, OTP | Without | With |
|---|---:|---:|---:|---:|---:|---:|
| `maps:fold/3` | 49 | 50 | 42 | 155 | 144 | 129 |
| comprehension | 48 | 38 | 32 | 96 | 86 | 71 |
| `maps:next/1` | 46 | 45 | 39 | 122 | 111 | 96 |

`maps:map/2` and `maps:filter/2` also make a new map, and most of their gain comes [from there](map-building.md).

## Summary

- An iterator over a large map is a chain of tuples, made in batches. Arinsal makes the same chains as OTP and charges
  the same reductions.
- The walk moves a pointer over the children of a node instead of computing each address from an index.
- Each tuple is written with its link, because the next tuple will lie right behind it.
- This saves 13 to 22 instructions for each pair and 9 to 23 % of the cycles, except in a map of about 1,000 keys,
  where the time stays the same.

## For those who change this code: limits and tests

The walk is `map_next_hamt_iter` in `crates/maps/src/raw/map_next.rs`. A node for keys with equal hashes is never cut:
if it does not fit into the batch, a new block is reserved for it, and then the last link before it is written again
too. There are at most 16 levels above such a node.

`tests/bifs/map_lookup_differential.rs` of the crate `arinsal_vm` compares the batches with OTP link by link, the
pairs, the path and the reductions, for the lengths 1 to 129, 200, 300, 500 and 990, in trees of up to 16 levels and
with nodes for keys with equal hashes. The same walks run on heaps filled to every level, and walks of maps of up to
20,000 keys are compared with `maps:to_list/1`. `tests/bifs/maps_iterator_differential.rs` compares the reductions of
whole walks, and turns each iterator of a deep map into an external term and back.
