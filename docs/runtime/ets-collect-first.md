# ETS lookups that collect first

`ets:lookup/2` copies the rows it finds to the heap of the calling process. When they do not fit, the process
needs a garbage collection. OTP 29.1.1 cannot collect while it holds the rows in the table, so it copies them to a
heap fragment, a block of its own beside the heap, and collects right after the function. The collection moves
the rows from the fragment to the heap, a second copy. A process that reads rows in a loop fills its heap with
them, so most of its collections begin this way.

A lookup changes nothing, so it can be made again. Arinsal leaves the table, collects, and looks up once more. The
rows are then copied once, to a heap that has room for them.

## How it works

1. The lookup finds the rows and knows how many words their copies take. If the heap has the room, they are
   copied as before. This is one comparison, the same as in OTP.
2. If not, nothing is copied. The lookup leaves the table: it holds no lock, and what it found is not
   used any more. The process collects its garbage. The table and the key are roots of the collection and are
   read again from where it moved them.
3. The lookup is made again from the start. It returns what it finds then. If another process has changed
   the row meanwhile, the result is that of a call made a moment later. It is `badarg` if the table was deleted
   or made private, or if the call named it and it was renamed. If the row has grown and does not fit again, it goes to a
   fragment as in OTP; there is no third lookup.

The new heap is sized as if the rows were on it already. Asking only for free room of that size makes the heap
smaller than in OTP after the same collection, and large rows were then slower than before.

The process does not collect first when

- its collections are disabled or wait for something else, for example for a dirty scheduler;
- the large binaries of the rows could make a collection necessary after the function anyway, which
  would be the second one. The binaries are compared with the smallest limit that a collection can leave;
- its `max_heap_size` counts shared binaries and the rows contain some.

`ets:next_lookup/2` and its relatives, `ets:lookup_element/3,4` and `ets:take/2` copy as in OTP.

## What stays the same

The result of every lookup, the errors, the order of rows in a bag, and the words that the collections
of a process free. `max_heap_size` ends a process at the same row: the size of the coming rows is part of the
check. `fullsweep_after`, `min_heap_size` and `min_bin_vheap_size` mean the same.

What can be seen from outside:

- the trace event `gc_minor_start` or `gc_major_start` of such a collection has a `mbuf_size` without the
  row and a `wordsize` with it;
- `heap_size` and `total_heap_size` of a process that reads in a loop are smaller, since there is
  no fragment beside the heap, and the number of its collections is higher;
- the reductions of such a process differ a little, because a collection costs reductions.

## What it brings

Ryzen 7 9700X (Zen 5), user-space instructions / cycles per read, including the loop around it, medians of three
runs. A process reads rows of about the given size in a loop. "Before" is the build without this change.

| rows | words | OTP 29.1.1 | before | now | now / before |
|---|---:|---:|---:|---:|---:|
| `set` | 5 | 572 / 230 | 360 / 132 | 337 / 113 | 0.94 / 0.86 |
| `set` | 45 | 1447 / 501 | 1371 / 446 | 1271 / 378 | 0.93 / 0.85 |
| `set` | 211 | 5060 / 1452 | 5092 / 1510 | 4374 / 1164 | 0.86 / 0.77 |
| `bag`, 3 rows a key | 5 | 1030 / 352 | 668 / 253 | 633 / 219 | 0.95 / 0.87 |
| `bag`, 3 rows a key | 45 | 3613 / 1182 | 3728 / 1249 | 3362 / 1017 | 0.90 / 0.81 |
| `bag`, 3 rows a key | 211 | 14403 / 3807 | 14768 / 3645 | 12041 / 2902 | 0.82 / 0.80 |

A single run of each of the following gave these instructions, now / before: `ordered_set` 0.96, 0.94 and 0.86 for
5, 45 and 211 words; four processes reading one `set` 0.94, 0.93 and 0.86. In a loop that builds and
formats terms of its own between two reads, most collections begin elsewhere: 0.99 for 45 words, 0.95 for 211.

A read that finds room costs the same as before: 245 instructions instead of 247 for a row of three fields in a
`set`, 340 instead of 337 in an `ordered_set`.

The process that reads rows of 45 words has 2208 words of heap instead of 3196, with 211 words 3573 instead of 4184.

The tests are in `crates/vm/tests/ets/ets_collect_first.rs`. They compare random reads on tiny heaps with OTP,
also beside writers and with tables that are deleted, renamed, made private or inherited meanwhile.
