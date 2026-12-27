# Large blocks reuse the same memory

The allocators of OTP 29.1.1 get memory from the operating system in segments: one segment for each block of 512 KB or more, such as the heap of a process with a lot of data, and larger ones that hold many small blocks. Up to ten freed segments per scheduler are kept in a cache for the next request.

A garbage collection first takes a segment for the largest heap the process may need, copies the live data into it, and cuts it to the size that was needed. OTP unmaps the part that is cut off. When the heap is freed later, a smaller segment goes to the cache, and the next collection finds nothing that is large enough. It maps new memory, and the operating system has to fill every page with zeros when it is first written. A RabbitMQ node at full load mapped about 1,300 segments a second on two schedulers this way and took one to two page faults per message.

In Arinsal the part that is cut off goes to the cache as well, and free segments that lie side by side become one. The heap and its cut-off part are one whole segment again when the heap is freed, and the next collection uses it. The pages are there already.

## What stays the same

- **Flags.** `+MMmcs` still limits the number of cached segments, 10 by default, and `+MMmcs 0` turns the cache off. `+MMamcbf` and `+MMrmcbf` still say when a request takes a cached segment that is a little too large as it is. `+MMscs` and the other super carrier flags work as in OTP.
- **Statistics.** `erlang:memory/0,1`, and the sizes and numbers of segments in use in `erlang:system_info({allocator, mseg_alloc})`. A free segment is not counted as in use.
- **Which blocks get a segment.** The threshold and the size of a carrier do not change.

`cached_segments`, `cache_hits`, and the counts of `mseg_create`, `mseg_destroy` and `mseg_recreate` show what the cache did, so their values differ.

## Rules

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| End of a segment that shrinks | unmapped | cached |
| Neighbouring free segments | stay separate | become one |
| Request smaller than the cached segment | takes the start, the rest stays cached. For segments whose size is a power of two the rest is unmapped | takes the start, the rest stays cached |
| Segment that grows | the system extends or moves it | takes the free segment behind it if that is large enough; otherwise as in OTP |
| Cache full | the oldest goes; one whose size is a power of two is not cached | the smallest goes, or the new one if it is smaller |
| Once a second | one segment is unmapped, whatever its size | everything that no request needed since the last look is unmapped, 1 MiB at a time |
| Instances of dirty schedulers (`+Mdai`) | never looked at: their segments stay cached for the life of the node | looked at once a second like the others |

Ten segments in OTP are ten blocks. Here one of them can hold many, so the number alone is no limit on memory. There are two more:

- **By time.** Each second the cache notes the least it held. That much was not needed, and goes back to the system. A scheduler that stops using large blocks holds none after two seconds. This holds for every instance: those of the schedulers, the one shared by all other threads, and those of dirty schedulers.
- **By size.** When new memory is mapped although the cache is not empty, the segments in use and in the cache together may hold at most twice what was in use at one time during this second and the one before. The smallest free segments above that are unmapped, but no more bytes than were mapped.

### What it can cost, and why twice

A scheduler holds at most as much again as its programs had in use at one time, and at most for two seconds after they needed it. That is reached only when the sizes are so mixed that the free segments do not fit the next request. OTP has no limit in bytes: ten segments of any size, one of them unmapped per second.

Twice is what a mix of sizes needs. If the sizes are spread evenly up to L, the average segment is L / 2. In a steady state there is one free range for two segments in use (Knuth's fifty-percent rule). A free range that is as long as L would have been used, so each is shorter. One range shorter than L for two segments of L / 2: the free memory stays below the memory in use.

A smaller limit unmaps segments that are needed a moment later. A program that works in rounds asks for the same sizes in each round, so whatever is unmapped in one is mapped again in the next, whichever segments the rule picks. In the first row the cache serves the requests of a RabbitMQ node, 60,000 in ten seconds, for which OTP's cache maps 1,278 segments a second. The second is `maps:map/2` over 10,000 elements in a loop. The last column is a limit of another kind, the peak and one segment of the largest size:

| Limit | 1.25 × peak | 1.5 × | 2 × | 3 × | peak + largest |
|---|---:|---:|---:|---:|---:|
| RabbitMQ, segments mapped per second | 138 | 147 | 143 | | |
| `maps:map/2`, page faults per call | 16 to 152 | 12 to 15 | 9 to 10 | 9 to 11 | 49 |
| append to a binary of 2 MB, page faults per call | | | 34 | | 142 |
| 16 schedulers, heaps of 0.2 to 6 MB, highest RSS in MB | | | 366 | | 405 |

A smaller limit does not lower the peak: that is set by the segments in use.

### No long pauses

Unmapping takes the system 0.1 to 0.2 ms per MiB. After a large peak a scheduler may have hundreds of MiB to give back. It unmaps 1 MiB, runs processes and ports, and goes on a millisecond later. What a request takes from the cache in between is no longer given back. The instances that belong to no scheduler (the one shared by all other threads, and with `+Mdai` those of dirty schedulers) are looked after by the aux thread, which runs no processes, so there the steps follow each other at once. Each step takes the lock of its instance for 1 MiB only.

### Instances of dirty schedulers

With `+Mdai` dirty schedulers have allocator instances of their own. OTP 29.1.1 starts the looks at a cache from the thread that owns the instance (`erts_mseg_late_init`), and no thread owns these: a segment freed there stays cached until ten newer ones replace it. A cache limited by the peak instead of by ten segments would keep even more. Arinsal lets the aux thread look at them together with the shared instance. The timer is switched off when none of them has anything cached. Another thread can free a segment at that moment, so the timer is switched off first and then on again for each instance that still needs it, under the lock of that instance.

## Segments of more than one mapping

Free segments can be neighbours although the system mapped them at different times. Linux may then keep them as two mappings, and refuses to resize a range that covers both. In that case a new segment is mapped and the contents are copied, as OTP does where the system has no `mremap`.

With a super carrier (`+MMscs`), segments of its two areas and segments outside of it never become one, since each is given back in its own way.

### Free pages before an aligned segment

The lower area of the super carrier holds the segments whose address is a multiple of 16 KB. A segment of whole pages can lie there too when the upper area is full, and when a part of it is given back, the free pages begin at an address that is no such multiple. The next aligned request takes the aligned part. OTP 29.1.1 puts the pages before it into the list of free segments of the upper area (`erts_mmap` in `erl_mmap.c`, in two places; a third branch keeps them in the lower one). A segment that is unmapped goes to the list its address says, so those pages never meet their free neighbours again and the lower area cannot shrink below them. A segment made of them is counted by the upper area when it is mapped and by the lower one when it is unmapped, so the sizes of the two areas in `erlang:system_info({allocator, erts_mmap})` drift apart. A debug build of OTP stops at an assertion when the upper area later begins right behind them.

OTP gets there only when such a segment shrinks. The cache gives back parts of segments more often, and the random requests with a full super carrier reached the assertion in 8 of 30 runs. Arinsal keeps the pages in the list of the area they lie in.

## Other ways memory is given back

- **Free blocks inside carriers.** Arinsal gives the pages of [free blocks](resident-memory.md#free-memory-of-the-allocators) back when nobody used them for a second. Those blocks belong to a carrier that is in use; the segments here belong to none. No page is looked at by both. A carrier that is freed goes to the cache with the pages it still has.
- **`madvise`.** The cache does not use it. A segment has all its pages until it is unmapped.
- **Huge pages.** As in OTP they are asked for only with `+MMlp on`. Where the system uses them for every process, one long free range suits them better than many short ones.

## Measured effect

Ryzen 7 9700X, Linux 7.0. "Before" is the same runtime without this change. Medians of three runs in turn, one scheduler, packaged builds, user and kernel cycles.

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

RabbitMQ 4.4.2, 10 publishers and 10 consumers with persistent messages of 1 KB, medians of three packaged runs in turn. They were taken with a limit of 1.25 times the peak. One run each with the limit of today gave 207,630, 232,830 and 261,308 messages per second for quorum queues, with 141,437, 123,949 and 109,801 cycles per message and a peak RSS of 618, 679 and 787 MB.

| | OTP | Before | After |
|---|---:|---:|---:|
| quorum queues, messages per second | 206,991 | 230,859 | 250,261 |
| quorum queues, cycles per message | 139,960 | 121,897 | 112,678 |
| quorum queues, peak RSS, MB | 614 | 647 | 788 |
| classic queues, messages per second | 237,876 (2 runs) | 300,695 | 341,946 |
| classic queues, cycles per message | 138,700 (2 runs) | 112,856 | 99,450 |

What is worse: the memory of a node under load, by at most what the programs of a scheduler had in use at one time. With 16 schedulers that all work on heaps of very different sizes, the highest RSS was 323 MB against 254 MB in OTP and 248 MB before. 2.5 seconds later it was 38 MB, in OTP 137 MB. The largest difference measured: four schedulers, heaps of mixed sizes that grow and shrink without a pause, 150 MB on average and 182 MB at most, against 89 and 109 MB before and 112 and 132 MB in OTP. 1.5 seconds after the load the node was back at the 29 MB it holds at rest; before, that took 9.5 seconds.

With `+Mdai max` and four dirty schedulers that collect heaps of 2 to 40 MB for six seconds, the node at rest holds 689 MB in OTP and 683 MB before, for as long as it lives. Now it holds 30 MB two seconds after the load.

## Tests

`crates/vm/tests/alloc/mseg.rs`: a cut segment becomes whole again, the rest of a cached segment, growth into the free segment behind, both limits on memory, segments of two mappings, and random requests that check the contents of every live segment, that no two overlap, and that the mapper has all its memory back at the end. The random requests also run with a super carrier that is full at once (with and without the system behind it, and with pages reserved on demand), with a cache of 0, 1 and 30 segments, and with `mmap`, `mremap` and `munmap` refused at random (`os_faults.rs`). `segments_of_two_areas_stay_two` puts a segment at the end of the lower area of a full super carrier and one at the start of the upper area: free, they are two segments, and the lower one does not grow into the other. `segments_of_different_areas_do_not_join` and `free_pages_before_an_aligned_segment_stay_in_their_area` in `mmap.rs` cover the areas in the mapper. `crates/erl_main/tests/alloc_instances_differential.rs` checks beside OTP 29.1.1 that the cache of every scheduler is emptied and no look follows, and that the caches of dirty instances are emptied, which OTP does not do.
