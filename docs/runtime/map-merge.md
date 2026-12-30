# Merging large maps word by word

Merge two maps of 100 keys each with `maps:merge/2`. If the runtime copies the parts of the new map in wide blocks, as
compilers like to do it, the call executes 13,315 instructions. If it copies them word by word, it executes 13,743.
The second way is the faster one: 2,676 cycles instead of 2,867.

This short page explains why a copy with more instructions can take less time.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Algorithm | both trees are walked together, depth first, with a stack of frames | the same |
| Subtrees that exist in one map only | shared with the new map | the same |
| Finished node, up to 16 children | copied from the frame to the heap as one block | copied word by word |
| Positions in the two trees | read together or apart, as the compiler decides | always read as two words |
| Two maps of 100 keys, cycles | 2,826 | 2,676 |
| Two maps of 100 keys, instructions | 14,245 | 13,743 |
| Cost | | 3 % more instructions than with wide copies |

## The merge

A map with more than 32 keys is a tree, a *hash array mapped trie* with up to 16 children for each node, see [Finding
a key in a map](map-lookup.md). Two such trees can be merged without inserting the keys of one into the other. The
same digits of a hash lead to the same place in both, so the merge walks down both trees at once. Where only one of
them has a child, this child belongs to the result with everything below it, and it can be shared, because maps never
change. Where both have one, the merge goes a level deeper.

OTP keeps a stack of frames for this, one for each level. A frame holds the position in either tree, the bitmaps of
the children that are still to be visited, and an array of 16 words in which the children of the new node are
collected. When a node is complete, its children are copied from the array to the heap. The algorithm is a good one,
and Arinsal uses it as it is.

## A load that comes too early

The array is filled one word at a time, since every child is found by a step of its own. A few instructions after the
last one, the whole array is read and copied to the heap. The natural way is a block copy, and compilers turn it into
loads of 16 or 32 bytes. Half or a quarter of the instructions, so it should be faster.

A processor, however, does not write a store to the cache at once. The store waits in a queue, the *store buffer*.
When a load asks for the same address, it gets the value directly from this queue. This is called *store-to-load
forwarding*, and it costs next to nothing, but it has a condition: a single store must cover everything that the load
wants. Look at two children that have just been collected:

```
 stores, 8 bytes each      │ child 1 │ child 2 │
 one load of 16 bytes      │      waits        │      no single store has all of it
 two loads of 8 bytes      │   ok    │   ok    │      each has its store
```

The wide load has to wait until both stores have left the queue and reached the cache. The two narrow loads do not
wait at all.

So Arinsal reads the children of a finished node one word at a time. The same is true for the two positions of a
frame. They lie next to each other, they are written separately, and a compiler is glad to load them as a pair. The
code prevents this and reads each of them as a word of its own.

Wide loads are normally the better choice, when the data has been in memory for a while. What matters here is only
that it was written a moment ago. The JIT meets the same effect with X and Y registers, which it keeps in memory and
has often just written, see [Slot pair moves](jit-slot-pair-moves.md).

On arm64 the merge does not collect the children in a frame at all. Its processors have other weak points, see [Loops
that have a version for arm64](arm-loops.md).

## What a program can notice

Only the time. The resulting tree, the sharing of unchanged subtrees, the reductions, and the points at which a long
merge lets other processes run are those of OTP.

## Measurements

AMD Ryzen 7 9700X (Zen 5), one core, `maps:merge/2` of two maps with 100 keys each. The numbers are user-space cycles
and instructions per call, medians of five rotated runs of the plain release build. "Wide" is Arinsal with the loads
that the compiler chooses.

| | OTP | Wide | Word by word |
|---|---:|---:|---:|
| cycles | 2,826 | 2,867 | 2,676 |
| instructions | 14,245 | 13,315 | 13,743 |

The gain is 7 % of the cycles of a merge. The walk itself is unchanged.

## Summary

- `maps:merge/2` walks two trees together and shares what only one of them has, in OTP and in Arinsal.
- The children of a new node are read a few instructions after they were written. A wide load must then wait for
  several stores, while a narrow one takes its value from the store buffer.
- Reading word by word takes 3 % more instructions and 7 % fewer cycles.

## For those who change this code: keep the loads apart

The merge is in `crates/maps/src/merge.rs` and `crates/maps/src/raw/hashmap_merge.rs`, the one for arm64 in the two
files named `aarch64.rs`. The reads of the positions and of the children are marked as volatile. This is not for the
sake of other threads, but because a compiler may join ordinary neighbouring reads into a wide one at any time. If
they become ordinary reads again, no test fails, and only the cycles show it.
