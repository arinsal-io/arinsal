# Large blocks reuse the same memory

A program appends 100 bytes at a time to a binary of 2 MB. In OTP 29.1.1 each append costs 415 page faults. Memory
that was given back to the operating system a moment ago is asked for again, page by page.

The memory was there all the time. It had only been cut into pieces that no longer fitted. This page explains how
that happens, and how Arinsal puts the pieces together again. The same append then costs 35 page faults, and less
than half the cycles.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| What the cache holds | up to 10 freed segments, each as it was freed | up to 10 free ranges, merged with their neighbours (*coalescing*) |
| Data structure | lists: one for each power of two, one for all other sizes | an array in address order for each of the two kinds |
| The end of a segment that shrinks | unmapped | cached |
| A request smaller than what is cached | takes the start, the rest stays cached; for powers of two the rest is unmapped | takes the start, the rest stays cached |
| A segment that grows | the system extends or moves it | takes the free range behind it if that is long enough, otherwise as in OTP |
| Cache full | the oldest goes; a freed power of two is not cached | the smallest goes, or the new one if it is smaller |
| Once a second | one segment is unmapped, whatever its size | everything that no request needed is unmapped, 1 MiB at a time |
| Limit in bytes | none | in use and cached together, twice the peak of what was in use |
| Append to a binary of 2 MB | 5.66 million cycles | 2.40 million cycles |
| Cost | | more memory under load, at most as much again as the programs had in use at one time |

## Where the memory goes

The allocators get memory from the operating system in *segments*. A block of 512 KB or more, such as the heap of a
process with a lot of data, has a segment of its own. Smaller blocks share larger segments. To map a segment costs
a system call, and that is the small part. The large part comes later: the system hands out the pages only when
they are first written, and it has to fill each of them with zeros. A segment of 2 MB has 512 pages.

So it is wise not to unmap a freed segment at once. OTP keeps up to ten of them per scheduler in a cache, and the
next request takes one that is long enough. If the sizes repeat, this works very well.

With garbage collection they do not repeat. A collection copies the live data into a new heap, and nobody knows
beforehand how much of it is live. So it takes a segment for the largest heap that may be needed, and cuts it to
the right size when the copying is done. OTP unmaps the part that is cut off:

```
 the collection takes 2 MB     | heap ........................................ |
 it needs 0.8 MB               | live data ..... |          unmapped           |
 later the heap is freed       | cached, 0.8 MB  |
 the next collection wants 2 MB                      nothing fits: map, fill with zeros
```

The segment that comes back to the cache is shorter than the one that went out. The next collection needs a long
one again, finds only short ones, and maps new memory. A message broker at full load mapped 1,300 segments a second
in this way on two schedulers, and took one to two page faults per message.

## Keep the part that is cut off

Arinsal puts the part that is cut off into the cache too. That alone would help little: then there are two short
segments instead of one. But the two lie side by side. When the heap is freed, its segment meets the free part
behind it, and they become one again:

```
 the collection takes 2 MB     | heap ........................................ |
 it needs 0.8 MB               | live data ..... | cached, 1.2 MB              |
 later the heap is freed       | cached, 2 MB ................................ |
 the next collection wants 2 MB  takes it; the pages are there already
```

Allocators have merged neighbouring free blocks for as long as there have been allocators. OTP does it [for the
small blocks inside a segment](block-cache.md). Here the same is done for the segments. The cache is an array of
free ranges in the order of their addresses, so a freed segment finds its neighbours by binary search.

It follows that a segment can also grow without a system call. If the range behind it is free and long enough, it
is simply added. And a request that needs less than a cached range takes the start of it and leaves the rest. There
is one exception, which is OTP's: if the rest would be small (less than 20 % of the request and less than 4 MB,
`+MMrmcbf` and `+MMamcbf`), it goes with the segment.

## How much may a cache hold?

OTP limits the cache to ten segments. That was a limit for the memory too, at least roughly: ten segments are ten
blocks. Now a single range can be what many blocks have left behind, and the number says nothing about the bytes.
So we need other limits, and there are two of them.

The first is time. The cache notes the least that it held during a second. Whatever happened in that second, this
much was never needed, and it goes back to the system. A scheduler that stops using large blocks holds none after
two seconds. OTP unmaps one segment per second instead, so it needs ten seconds for a full cache, whether the
segments are large or small.

The second is size. Suppose new memory has to be mapped although the cache is not empty, because nothing in it is
long enough. If this happens often, the cache fills with ranges that fit nobody. So at this moment, and only then,
the scheduler compares: segments in use and cached ranges together may be at most twice as large as the most that
was in use at one time, in this second and the one before. What is above that is unmapped, the smallest ranges
first, but no more bytes than were just mapped. The work stays in proportion to the request.

### Why twice

Imagine segments of all sizes up to some length L, evenly spread, so that the average is L / 2. They are allocated
and freed all the time. Knuth's *fifty-percent rule* says that in such a steady state there is one free range for
every two segments in use. A free range as long as L would fit every request and would have been taken, so each is
shorter. That makes less than L of free memory for two segments, and two segments are L. The free memory stays
below the memory in use, and twice is enough for any mix of sizes.

Would less do? A program that works in rounds asks for the same sizes in every round. What is unmapped in one is
mapped again in the next, whichever range the rule picks. The table shows what other limits cost. The first row
replays 60,000 requests that a RabbitMQ node made in ten seconds, for which OTP's cache maps 1,278 segments a
second. The last column is a limit of another kind, the peak and one segment of the largest size.

| Limit | 1.25 × peak | 1.5 × | 2 × | 3 × | peak + largest |
|---|---:|---:|---:|---:|---:|
| RabbitMQ, segments mapped per second | 138 | 147 | 143 | | |
| `maps:map/2` over 10,000 elements, page faults per call | 16 to 152 | 12 to 15 | 9 to 10 | 9 to 11 | 49 |
| append to a binary of 2 MB, page faults per call | | | 34 | | 142 |
| 16 schedulers, heaps of 0.2 to 6 MB, highest RSS in MB | | | 366 | | 405 |

A smaller limit does not even lower the peak, since that is set by the segments in use.

## Giving back without a pause

After a large peak a scheduler may have hundreds of MiB to give back, and unmapping takes the system 0.1 to 0.2 ms
per MiB. Done at once, this would stop all processes of the scheduler for tens of milliseconds. So it unmaps 1 MiB,
runs processes and ports, and goes on a millisecond later. If a request takes something from the cache in between,
that part is needed after all and is no longer given back.

Not every cache belongs to a scheduler. One is shared by all other threads, and with `+Mdai` dirty schedulers have
caches of their own. The aux thread looks after these. It runs no processes that would have to wait, so its steps
follow each other directly. Each step holds the lock of the cache for 1 MiB only.

In OTP nobody looks after the caches of dirty schedulers. The look is started by the thread that owns the cache,
and these belong to no single thread, so a segment freed there stays until ten newer ones have replaced it. The
effect can be large. Four dirty schedulers collected heaps of 2 to 40 MB for six seconds with `+Mdai max`.
Afterwards OTP held 689 MB at rest, for as long as the node lived. Arinsal holds 30 MB two seconds after the load;
before this change it was 683 MB.

## Neighbours that must stay apart

Two ranges can lie side by side and still have different origins. Three cases need care.

**Two mappings.** The system may have mapped the two at different times. Linux can then keep them as two mappings,
and it refuses to resize a range that covers both. In this case a new segment is mapped and the contents are
copied, as OTP does on systems that cannot resize at all.

**Two kinds.** Segments for many small blocks have a power of two as their size and begin at a multiple of 16 KB.
They never merge with the others.

**The super carrier.** With `+MMscs` the node reserves one large area at the start. It has a lower part for the
aligned segments and an upper part for the others, and each part is given back in its own way. So ranges of the two
parts, or ranges inside and outside of the super carrier, never merge.

### Two faults in the super carrier

A cache that gives back parts of segments uses the super carrier in ways that are rare in OTP. Two faults of OTP
29.1.1 (`erl_mmap.c`) came to light, and both are corrected in Arinsal.

The first concerns a segment that lies in the wrong part because its own was full. When it is resized and its own
part has room again, it moves there. OTP looks for the room, releases the lock, and then maps the new segment, sure
that this will succeed. But another thread can take the room in between, and with `+MMscrpm false` the system can
refuse the pages. OTP then fails the whole request, even one that only makes the segment smaller. The allocator
then moves the block to memory from `malloc`, outside of the super carrier. Where that is not allowed (`+Musac
false`) it tries another segment, and if it gets none, the node stops for lack of memory. Arinsal resizes the
segment where it lies instead, or copies it to wherever there is room. The request fails only if there is no memory
for it.

The second concerns the free pages in front of an aligned segment. When a segment of whole pages in the lower part
is given back in pieces, a free range can begin at an address that is no multiple of 16 KB. The next aligned
request takes the aligned rest, and a few pages remain in front of it. OTP enters them in the list of the upper
part, although they lie in the lower one. They never meet their free neighbours again, and the sizes of the two
parts in `erlang:system_info({allocator, erts_mmap})` drift away from the truth. Arinsal keeps the pages in the
list of the part they lie in.

## What a program can notice

The flags have their meaning. `+MMmcs` limits the number of ranges, 10 by default, and `+MMmcs 0` turns the cache
off. `+MMscs` and the other flags of the super carrier work as in OTP. Which blocks get a segment of their own, and
how large a carrier is, does not change.

`erlang:memory/0,1` and the numbers and sizes of segments in use are the same, since a free range is not in use.
The values `cached_segments`, `cache_hits`, `mseg_create`, `mseg_destroy` and `mseg_recreate` in
`erlang:system_info({allocator, mseg_alloc})` tell what the cache did, so they differ.

The cache works with whole segments that nobody uses. The free blocks inside a segment that is in use are another
matter, and [their pages are given back in another way](resident-memory.md#free-memory-of-the-allocators). Huge
pages are asked for only with `+MMlp on`, as in OTP. Where the system uses them for every process, one long range
suits them better than many short ones.

## Measurements

AMD Ryzen 7 9700X (x86-64), Linux 7.0. "Before" is Arinsal without this change. Medians of three runs in turn, one
scheduler, user and kernel cycles.

| Per operation | Unit | OTP | Before | After |
|---|---|---:|---:|---:|
| append to a binary of 2 MB, 100 bytes at a time | million cycles | 5.66 | 4.64 | 2.40 |
| | page faults | 415 | 398 | 35 |
| append 64 KB up to 16 MB | million cycles | 49.0 | 46.2 | 21.4 |
| | peak RSS, MB | 215 | 187 | 44 |
| 20 processes whose heaps grow and shrink | million cycles | 249 | 149 | 104 |
| | peak RSS, MB | 90 | 61 | 83 |
| `maps:map/2` over 10,000 elements | million cycles | 9.46 | 5.95 | 5.62 |
| | page faults | 137 | 119 | 33 |
| `lists:reverse/1`, 10,000 elements | thousand cycles | 138 | 58 | 58 |

The last row has no large blocks, and nothing changes. The next table is a RabbitMQ 4.4.2 node with 10 publishers,
10 consumers and persistent messages of 1 KB, again medians of three runs in turn, except where two are noted. The
limit was 1.25 times the peak in these runs. With twice the peak there are single runs for quorum queues only:
207,630, 232,830 and 261,308 messages per second, 141,437, 123,949 and 109,801 cycles per message, and a peak RSS
of 618, 679 and 787 MB for OTP, before and after.

| | OTP | Before | After |
|---|---:|---:|---:|
| quorum queues, messages per second | 206,991 | 230,859 | 250,261 |
| quorum queues, cycles per message | 139,960 | 121,897 | 112,678 |
| quorum queues, peak RSS, MB | 614 | 647 | 788 |
| classic queues, messages per second | 237,876 (2 runs) | 300,695 | 341,946 |
| classic queues, cycles per message | 138,700 (2 runs) | 112,856 | 99,450 |

### The price

The price is memory under load. In the worst case a scheduler holds as much again as its programs had in use at one
time, and at most for two seconds after they needed it.

| Load | | OTP | Before | After |
|---|---|---:|---:|---:|
| 16 schedulers, heaps of very different sizes | highest RSS, MB | 254 | 248 | 323 |
| | 2.5 seconds later | 137 | | 38 |
| 4 schedulers, heaps that grow and shrink without a pause | mean RSS, MB | 112 | 89 | 150 |
| | highest RSS, MB | 132 | 109 | 182 |

The second load shows the largest difference that we measured. The other side is visible after the load: 1.5
seconds later the node was back at the 29 MB that it holds at rest, and before this change that took 9.5 seconds.

## Summary

- A garbage collection takes a long segment and cuts it. OTP unmaps the end, so the segment that is freed later is
  too short for the next collection.
- Arinsal caches the end as well and merges free segments that lie side by side. The next collection finds a long
  one, with its pages.
- Because a merged range can be of any size, the cache is limited in bytes: everything that was not needed for a
  second goes back, and in use and cached together stay within twice the peak.
- Memory is given back 1 MiB at a time, and processes run in between. The caches of dirty schedulers are looked
  after too.
- The price is a higher RSS under load, and a lower one soon after it.

## For those who change this code: the tests

`crates/vm/tests/alloc/mseg.rs` has the rules one by one: a cut segment that becomes whole again, the rest of a
cached segment, growth into the free range behind, both limits on memory, giving back in steps, and segments of two
mappings. `a_request_makes_one_system_call_at_most` counts the system calls. Random requests check the contents of
every live segment, that no two overlap, and that the mapper has all its memory back at the end. They also run with
a full super carrier, with a cache of 0, 1 and 30 segments, and with `mmap`, `mremap` and `munmap` refused at
random (`os_faults.rs`).

The parts of the super carrier are covered by `segments_of_two_areas_stay_two`,
`a_segment_in_the_wrong_area_is_resized_while_its_room_is_taken` (another thread takes the room during the call,
until it has got it 30 times) and `a_segment_in_the_wrong_area_is_resized_when_the_system_refuses_its_room` (Linux)
in the same file, and by `segments_of_different_areas_do_not_join` and
`free_pages_before_an_aligned_segment_stay_in_their_area` in `mmap.rs`. A debug build of OTP stops at an assertion
on the second fault above. The random requests with a full super carrier reached it in 8 of 30 runs.

In `mseg_at_once.rs` four schedulers and two threads on each shared cache take, resize and free segments at the
same time, with the same variants. The timer of the aux thread is part of this: another thread can free a segment
just when the timer is switched off. So it is switched off first and then on again for each cache that still needs
it, under the lock of that cache.

`an_sbc_whose_segment_cannot_be_resized_moves_to_malloc` in `alloc_util.rs` (Linux) checks a block whose segment
the system refuses to resize; it moves to memory from `malloc`, as in OTP.

Two tests run beside OTP 29.1.1. `crates/erl_main/tests/mseg_load_differential.rs` has processes with large heaps,
binaries and ETS tables on schedulers and dirty schedulers, while schedulers go offline and come back. The results
and the relations between the sums of `erlang:memory/0` are the same, no free segment is left in a cache at the
end, and a crash dump under such a load is complete. `crates/erl_main/tests/alloc_instances_differential.rs` checks
that every cache is emptied and that no look follows then.
