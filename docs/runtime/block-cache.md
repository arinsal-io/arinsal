# Freed blocks kept for the next allocation

The allocators of OTP 29.1.1 merge a freed block with its free neighbours at once, so that memory does not break up into small pieces. The free blocks of a carrier are kept in a search tree. Freeing a block looks at both neighbours, takes the free ones out of the tree, merges them with the block and puts the result back. The next allocation searches the tree, takes a block out, splits it and puts the rest back.

A process that receives a packet, passes it on and forgets it does this for the same few sizes again and again. Arinsal merges such small blocks a little later: a scheduler that frees a block puts it on a list for its exact size, and an allocation of that size takes the last one back. At most 16 KB per allocator and scheduler wait like this, and they are merged before more memory is taken from the system.

## What stays the same

- **Statistics.** A block leaves `erlang:memory/0,1`, `erlang:system_info({allocator, _})` and the counters of its carrier when it is freed, cached or not. The call counters count every call.
- **Carriers.** Cached blocks alone never keep a carrier, and all of them are given back before a new carrier is made. The limits for moving a carrier to the pool are checked at every free.
- **Scans.** `instrument:allocations/0,1` and `instrument:carriers/0,1` see cached blocks as free space.
- The `+M` flags and allocation tags.

The address of a new block can differ from the one OTP would choose. No function shows it.

## Memory

At most 16 KB of cached blocks are held per allocator and scheduler, in carriers that have live blocks as well. The lists take 2 KB per allocator and scheduler.

A freed block is used again where it lies, while OTP prefers the lowest address. The difference in resident memory is smaller than the spread between runs of one build:

| Workload | Before, mean MB | After, mean MB | Single runs, MB |
|---|---:|---:|---|
| blocks of varying size and lifetime, 2 schedulers, 5 minutes, 6 pairs of runs side by side | 185.8 | 186.4 | 183 to 189 |
| Supavisor, mean of four client setups, 5 runs | 149.3 | 151.3 | 144 to 158 |

## When it applies

- The allocator instance belongs to one scheduler. Instances shared under a lock work as in OTP.
- The block has at most 2,040 bytes with its header, and lies in a multiblock carrier that is not in the carrier pool.
- The cached blocks of the instance do not exceed 16 KB in total.

A request takes a block of its own size, or one up to 56 bytes larger with the default strategy, which OTP would not split either because the rest is too small for a free block.

Everything else goes through the tree. Blocks freed by another scheduler travel through the queue to their owner as in OTP, and are cached when the owner takes them out.

## How it works

Each instance has 256 lists, one per 8 bytes of size, and a map of 256 bits that tells which are not empty. The list runs through the first word of the blocks themselves. No other memory is needed, and no lock, since only the owner touches it.

A cached block keeps the header of an allocated block, so its neighbours do not merge with it. All cached blocks go back to the tree, merged as usual, when

- the last live block of a carrier is freed. The carrier is then released as in OTP;
- a carrier is moved to the carrier pool;
- the tree has no block for a request. Only then is a pooled or a new carrier taken;
- `instrument` scans the carriers;
- a freed block finds the cache full. It is cached after that, so sizes that are no longer in use do not stay in the way. A full cache that no allocation used since it was last emptied is in a long run of frees, as at the end of a garbage collection: 127 blocks go past it before it is emptied.

A block that grows in place first takes a cached neighbour out of its list, so `realloc` moves a block no more often than before.

## Measured effect

Ryzen 7 9700X (Zen 5), interleaved runs. "Before" and "After" differ only in this change.

| Workload | Unit | Before | After |
|---|---|---:|---:|
| TCP proxy, 1 scheduler | user cycles per transaction | 15,968 | 15,588 |
| TCP proxy, 4 schedulers | user cycles per transaction | 22,453 | 21,801 |
| TCP proxy, 4 schedulers | transactions per second | 436,051 | 442,340 |
| Supavisor, 16 clients in transaction mode | transactions per second | 149,477 | 151,753 |
| Supavisor, 64 clients in transaction mode | transactions per second | 158,578 | 161,369 |
| spawn a process that sends one message and exits | cycles | 2,673 | 2,592 |
| append 8 bytes to a binary, one at a time | cycles | 591 | 484 |
| delete and insert an ETS row | cycles | 302 | 256 |
| copy a binary of 1 KB, garbage collected in bulk | cycles | 274 | 277 |

The unfavourable case is a long run of allocations followed by a long run of frees: it finds few blocks in the cache and pays for looking.

Tests: `crates/vm/tests/alloc/instances/block_cache.rs` checks reuse, both limits, shared instances, growth in place, carrier release, and random use from three schedulers with every allocation strategy. `freed_blocks_are_free_in_statistics_and_scans_match_erl` compares statistics and scans with OTP 29.1.1.
