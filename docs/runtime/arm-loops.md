# Loops that have a version for arm64

Merge two maps of 100 keys with `maps:merge/2`. On a Ryzen with x86-64 instructions Arinsal needs less time for this
than OTP 29.1.1. The same loop, built for arm64 and run on an Apple M4, needs 24 % more. Nothing in it is wrong or
missing. It is written for the other processor.

A few functions of the runtime therefore exist twice: once for arm64, and once for all other processors. This page
tells which they are, why their loops differ, and what has to stay the same.

## Which functions, and what differs

| Function | Other processors | arm64 |
|---|---|---|
| `maps:to_list/1`, `keys/1`, `values/1` of a large map | levels of node, index, number and pointer, as in OTP | a level is a pointer and its two ends, as in [`maps:fold/3`](map-walks.md) |
| `maps:merge/2` of two large maps | children are collected in a frame and [copied word by word](map-merge.md) | children are written into the new node at once |
| `maps:remove/2`, `maps:take/2` of a small map | one key a turn | two keys a turn |
| `map_get/2`, `maps:get/2` and map patterns in generated code, small map | one key a turn | two keys a turn |
| `erlang:system_info(wordsize)` | in the order of OTP | asked first |
| Results, reductions | | the same as in OTP |
| Words on the heap | | the same as in OTP, but a removal from a map with one key takes up to 3 words less, in both versions |
| Cost | | the code of these functions exists twice |

The last function looks out of place. `binary_to_integer/1` asks for the size of a word whenever the integer has more
than a few digits, and had to pass more than forty comparisons with the names of other items before it got its answer.
Eleven of them compare the text of the name.

## Why the same code can be fast here and slow there

Two processors run the same loop in different ways, even if both can do every step of it. Three differences matter for
the functions above.

**How a load gets a value that has just been stored.** A store waits in a queue before it reaches the cache, see
[Merging large maps word by word](map-merge.md#a-load-that-comes-too-early). If a wide load asks for several such
stores at once, Zen 5 lets it wait, so on x86-64 the merge copies the children of a node one word at a time. An M4 waits
less, but for the word loop it pays in full: this loop alone took about half of the time of a merge. Neither copy is
needed if the children never lie in the frame. On arm64 the merge looks at the bitmaps of both nodes first. If each of
them has a child that the other has not, there will be a new node, and it is reserved before the children are visited:

```
 two bitmaps ──► both have children of their own?
                    yes: reserve the node ──► write each child into it
                    no:  write nothing, count ──► one of the two nodes is the result,
                                                 or the first new child: reserve, copy those before it
```

Whether a node becomes a copy of one of its inputs is often known only at the end. As long as it can, the arm64 loop
writes nothing. The children that it has passed still lie in the input, side by side, and are copied in one piece if
they are needed. One detail is left: where both inputs have equal nodes at one place that are not the same node in
memory, OTP takes that of the first input. The arm64 merge notes such places, and puts these nodes back if it has
copied from the second.

**What OTP costs on that processor.** Every walk through a large map counts the children of each node it enters. arm64
has an instruction for this, and OTP uses it. On x86-64 an OTP that is built for all processors calls a function, so
everything that Arinsal saves in a walk comes on top of that. The list walk of Arinsal was a copy of OTP's with this
one step made faster. On x86-64 this is a gain of a quarter. On arm64 there was no such step, and only the rest of the
loop counted.

**What surrounds the work in a short loop.** In a small map, the search for a key and the copy of the others is one
loop with four moves a turn, a load and a store for the key and for the value. An M4 does them side by side, so the
speed of the loop is decided by the checks and counters around them. Two keys a turn halve them. The turn has two
exits, one for each key, so that a key that is found at the same place again and again is still predicted.

The search that generated code makes in a small map has even less in its loop: one load and one comparison. Here, too,
two keys a turn need one check for the end and one jump back instead of two of each. A map with one to three keys
gains nothing, and a key that is found at once can take one cycle more.

## What does not differ

The results are the same terms in the same order. A merge shares the same nodes with its inputs, reserves the same
number of words, costs the same reductions, and lets other processes run after the same steps. The batches of
`erts_internal:map_next/3`, whose length can be seen, are the same.

In two respects the arm64 merge differs inside. Two leaves with the same key, or twice the same subtree, are settled in
the scan of their parents, without a frame of their own. It still counts as a step. And a new node lies on the heap
before the new nodes below it, not behind them.

## Measurements

Apple M4 Pro, Linux arm64 in a virtual machine, one scheduler, release build trained with a profile, medians. The
percentages compare with OTP 29.1.1 on the same machine: less is faster.

| | OTP | Loop of the other processors | Loop for arm64 |
|---|---:|---:|---:|
| `maps:to_list/1`, 1,000 keys | 4,474 ns | 5,226 ns (+17 %) | 3,105 ns (−31 %) |
| `maps:merge/2`, two maps of 100 keys | 689 ns | 854 ns (+24 %) | 562 ns (−18 %) |
| `maps:remove/2`, 8 keys | 13.9 ns | 14.8 ns (+6 %) | 11.3 ns (−18 %) |
| `maps:get/2`, 8 keys | 4.4 ns | 4.3 ns (−3 %) | 3.9 ns (−11 %) |
| `maps:is_key/2`, 8 keys | 8.1 ns | 4.2 ns (−49 %) | 3.7 ns (−55 %) |
| `binary_to_integer/1`, an integer of 200 bits | 151 ns | 155 ns (+2 %) | 148 ns (−2 %) |

Other sizes and shapes, in a build without a profile: merges of maps with 40 to 1,000 keys and every kind of overlap
need 5 to 43 % less time than in OTP. A removal depends on the place of the key. In maps of 16 and 32 keys the last one
takes 16 to 22 % less, a random one 14 to 24 % less, and the first one 7 to 8 % more.

## Summary

- Some loops exist in a version for arm64 beside the common one. The common one is written and measured on x86-64.
- The versions differ in the order of their loads, stores and branches, never in results, heap words or reductions.
- A version for arm64 is made only where a measurement shows that the common one is slower there than OTP, or gains
  much less than on x86-64.

## For those who change this code: two versions, one set of tests

The arm64 versions are in `crates/maps/src/aarch64.rs` and `crates/maps/src/raw/aarch64.rs`. They are selected with
`#[cfg(target_arch = "aarch64")]`, and nothing in them is compiled for another processor. The functions that they
replace are marked with `#[cfg(not(target_arch = "aarch64"))]`. The search in generated code is
`emit_flatmap_get_element` in `crates/beamasm/src/arm/map.rs`; the JIT has a directory for each processor anyway.

- A merge reserves a node before its children are known. While it is interrupted, the heap of the process has words that
  nobody has written yet, and nothing may read it word by word. Garbage collection is off during that time, as in OTP,
  and the search for references to old literals waits for its end.
- If you change what one of these functions does, change both versions. If you only make one faster, leave the other.
- The tests in `crates/vm/tests/bifs/map_lookup_differential.rs` compare each version with OTP on its own processor:
  every key of every small map found and removed, merges of trees with every kind of overlap, cut by the end of the
  reductions at many places, and lists made in batches of every length. A change to the common version has therefore
  not been tested on arm64 until these tests ran there.
- An arm64 version must not change the code for x86-64. Build the runtime for x86-64 before and after, and compare the
  instructions of the two binaries. They have to be identical.
