# Freed blocks kept for the next allocation

A process receives a packet, looks at it, passes it on and forgets it. Then comes the next packet, of the same
size. A few blocks of memory are allocated and freed for each of them, and they are always the same few sizes. An
allocator that knew this could simply give the block that was freed last to the next request.

The allocators of OTP 29.1.1 do much more. They search a tree, cut a block in two, and put the two pieces together
again a moment later, for every packet anew. This page explains why that is not foolish at all, and how Arinsal
keeps its advantage without doing it each time.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| When a freed block is merged with free neighbours | at once (*immediate coalescing*) | small blocks a little later (*deferred coalescing*) |
| Where a freed block goes | a search tree of the free blocks, ordered by address or size | a list for its exact size, 256 lists per allocator and scheduler (*quick fit*) |
| An allocation | O(log n): search the tree, take a block out, split it, put the rest back | O(1): take the first block of the list; the tree if there is none |
| Freeing | O(log n): take the free neighbours out of the tree, merge, put the result back | O(1): put the block at the head of its list |
| Limit | | 16 KB of waiting blocks per allocator and scheduler, blocks of up to 2,040 bytes |
| Memory for this | none | 2 KB of lists per allocator and scheduler |
| Appending 8 bytes to a binary, one at a time | | 484 cycles, and 591 before this change |
| Cost | | long runs of allocations followed by long runs of frees pay for looking: 277 cycles instead of 274 |

## Why OTP merges at once

Memory comes from the operating system in large pieces, the *carriers*, and each carrier is cut into blocks as
programs ask for them. When blocks are freed, holes remain between those that are still in use:

```
 | used | free 48 | free 48 | used | free 48 | used |
```

Nobody can get a block of 96 bytes from this, although there are 144 free bytes. This is called *fragmentation*.
The remedy is to merge: if a block is freed and its neighbour is free as well, the two become one.

```
 | used | free 96           | used | free 48 | used |
```

OTP does this for each block at the moment when it is freed. So there are never two free blocks side by side, the
free memory is always in pieces that are as large as they can be, and a carrier is empty as soon as its last block
is freed. For a server that runs for months this is a very good property.

The free blocks of a carrier are kept in a search tree, so that a good one is found quickly. To free a block means
to look at both neighbours, to take the free ones out of the tree, to merge them with the block, and to put the
result back. The next allocation searches the tree, takes a block out, splits it, and puts the rest back. With our
packets, it splits exactly what was merged just before.

## Merge a little later

What if the freed block is left alone for a moment? The next request for the same size gets it as it is, and the
merging and the splitting have both been saved. If there is no such request, it is merged later, and nothing is
lost but a little time. This is an old idea. Doug Lea's allocator, on which the one of the C library is based, does
it with its "fast bins", and OTP itself does it for the few types that have [one fixed
size](resident-memory.md#blocks-of-a-fixed-size), such as process structures.

So a scheduler that frees a small block puts it at the head of a list. There is one list for each size, in steps of
8 bytes. An allocation of this size takes the block that was put there last, which is also the one that is most
likely still in the cache of the core.

The list needs no memory of its own. It runs through the freed blocks themselves, whose contents nobody needs any
more. It needs no lock either, since only the scheduler that owns the allocator touches it. 256 bits tell which
lists are not empty, so a scheduler can see at once whether there is a block of the right size, or one that is so
little larger that OTP would not split it either.

A block that waits in a list keeps the header of an allocated block. When its neighbour is freed and merged, the
neighbour sees a block in use and leaves it alone. So nothing else in the allocator has to know about the lists.

## When merging can wait no longer

Deferred merging has a well-known weakness. If the program changes its habits, the lists are full of sizes that
nobody asks for any more, and the memory is broken up into the small pieces that OTP avoids. So the lists have a
limit and are emptied when they could do harm. All waiting blocks then go back to the tree, merged as usual. This
happens when

- **a carrier could be given back.** The last live block of a carrier is freed, or the carrier moves to the pool
  that all schedulers share. Waiting blocks alone never keep a carrier.
- **memory is short.** The tree has no block for a request. Only if there is none after that either, a pooled or a
  new carrier is taken.
- **the lists are full.** 16 KB are waiting, and another block is freed. The lists are emptied for the new one, so
  sizes that are no longer in use do not stay in the way.
- **somebody looks.** `instrument` scans the carriers, and sees all of these blocks as free.

The third point has an exception. At the end of a garbage collection hundreds of blocks may be freed in a row, and
nobody allocates in between. To fill and to empty the lists again and again would be work for nothing. If no
allocation has used the lists since they were last emptied, the next 127 blocks go straight to the tree, and only
then are the lists emptied again.

A block that grows in place first takes a waiting neighbour out of its list, so `realloc` moves a block no more
often than before.

## Where the old way is taken

Three conditions have to hold for a block to wait in a list. The allocator belongs to one scheduler; those that
several threads share under a lock work as in OTP. The block has at most 2,040 bytes with its header, and lies in a
carrier for many blocks that is not in the shared pool. And there is room for it.

A block that was freed on another scheduler travels [through a queue to its owner](batched-aux-work.md) as in OTP,
and is put into a list when the owner takes it out.

## What a program can notice

A waiting block is free, and all numbers say so. It leaves `erlang:memory/0,1`, `erlang:system_info({allocator,
_})` and the counters of its carrier when it is freed, whether it goes to a list or not. The call counters count
every call. The limits that decide when a carrier moves to the pool are checked at every free. The `+M` flags and
the allocation tags have their usual meaning.

The address of a new block can differ from the one that OTP would choose. No function shows it.

A freed block is used again where it lies, while OTP prefers the lowest address. In theory this could spread the
live blocks over more pages. The difference that we measured is smaller than that between two runs of one build:

| Load | Before, mean MB | After, mean MB | Single runs, MB |
|---|---:|---:|---|
| blocks of varying size and lifetime, 2 schedulers, 5 minutes, 6 pairs of runs side by side | 185.8 | 186.4 | 183 to 189 |
| Supavisor, a PostgreSQL connection pooler, mean of four client setups, 5 runs | 149.3 | 151.3 | 144 to 158 |

## Measurements

AMD Ryzen 7 9700X (x86-64), interleaved runs, before and after this change alone.

| Load | Unit | Before | After |
|---|---|---:|---:|
| TCP proxy, 1 scheduler | user cycles per transaction | 15,968 | 15,588 |
| TCP proxy, 4 schedulers | user cycles per transaction | 22,453 | 21,801 |
| | transactions per second | 436,051 | 442,340 |
| Supavisor, 16 clients in transaction mode | transactions per second | 149,477 | 151,753 |
| Supavisor, 64 clients in transaction mode | transactions per second | 158,578 | 161,369 |
| spawn a process that sends one message and exits | cycles | 2,673 | 2,592 |
| append 8 bytes to a binary, one at a time | cycles | 591 | 484 |
| delete and insert an ETS row | cycles | 302 | 256 |
| copy a binary of 1 KB, garbage collected in bulk | cycles | 274 | 277 |

The last row is the unfavourable case: a long run of allocations, then a long run of frees. It finds few blocks in
the lists and pays for looking.

## Summary

- Merging freed blocks keeps the memory in large pieces. OTP does it at every free, and has to split again when the
  same size is needed next.
- A small block that waits in a list for its size saves both, if somebody asks for this size soon.
- At most 16 KB wait per allocator and scheduler, and they are merged before more memory is taken and before a
  carrier could be given back.
- Statistics count a waiting block as free.

## For those who change this code: the tests

`crates/vm/tests/alloc/instances/block_cache.rs` checks reuse, both limits, shared instances, growth in place, the
release of carriers, and random use from three schedulers with every allocation strategy.
`freed_blocks_are_free_in_statistics_and_scans_match_erl` compares statistics and scans with OTP 29.1.1.

A request takes a block of its own size, or one up to 56 bytes larger with the default strategy, because the rest
would be too small for a free block. The main carrier of an instance is never given back, so it may hold waiting
blocks without a live one.
