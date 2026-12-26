# ETS lookups that collect first

`ets:lookup/2` copies the rows it finds to the heap of the calling process. When they do not fit, OTP 29.1.1
copies them to a heap fragment, a block of its own beside the heap, because it cannot collect garbage while it
holds the rows in the table. When the fragments have become large enough, the code after the function starts a
collection, and that moves the rows from the fragment to the heap: a second copy. A process that reads rows in a
loop fills its heap with them, so most of its collections begin this way.

A lookup changes nothing, so it can be made again. When OTP would collect after the function, Arinsal leaves the
table, collects, and looks up once more. The rows are then copied once, to a heap that has room for them.

## How it works

1. The lookup finds the rows and knows how many words their copies take. If the heap has the room, they are
   copied as before. This is one comparison, the same as in OTP.
2. If not, the lookup asks whether the code after the function would collect these rows from a fragment. If it
   would not, they go to a fragment as in OTP.
3. If it would, nothing is copied. The lookup leaves the table: it holds no lock, and what it found is not
   used any more. The process collects its garbage. The table and the key are copied to a place outside the heap
   for that time. In OTP they are dead when the collection runs, so they must not keep anything alive here.
4. The lookup is made again from the start. It returns what it finds then. If another process has changed
   the row meanwhile, the result is that of a call made a moment later. It is `badarg` if the table was deleted
   or made private, or if the call named it and it was renamed. If the row has grown and does not fit again, it
   goes to a fragment; there is no third lookup.

OTP compares the words in the fragments with the free part of the heap. Its code for arm64 compares words with
words. Its code for x86-64 compares the words with the free bytes (`emit_call_light_bif_shared` in
`jit/x86/instr_bif.cpp`), so there the fragments grow to eight times the free part before a collection.
Arinsal makes the same comparison as OTP on each of the two.

The collection does the same work as in OTP, except for the rows:

- the new heap and the limits for binaries outside the heap are sized as if the rows and their binaries were there;
- the process is charged as if the collection had moved the rows: one reduction for ten words, and one for a
  hundred words if the heap was resized;
- the rows count as old enough for the old heap at the next collection, like everything a collection has moved;
- `max_heap_size` is checked with the rows, and with their binaries if the limit includes those.

The process does not collect first when

- the rows are small. Moving a few words costs less than another lookup. The limit is 32 words, and 256 words for
  a lookup that takes the table lock, since other readers want that lock too. That is every lookup in an
  `ordered_set` or a `compressed` table, and [some in other tables](ets-lock-free-reads.md#when-a-lookup-takes-the-lock);
- its collections are disabled or wait for something else. If the collection has to wait for a dirty scheduler, the
  rows go to a fragment and that scheduler moves them, as in OTP.

`ets:next_lookup/2` and its relatives, `ets:lookup_element/3,4` and `ets:take/2` copy as in OTP.

## What stays the same

The result of every lookup, the errors, and the order of rows in a bag. Unless another process changes the rows
between the two lookups, also

- the reductions of a process, and so the length of its turns;
- the number of its collections and which of them are major, and all sizes in `garbage_collection_info` after them;
- the read at which `max_heap_size` ends a process;
- the words that `call_memory` tracing counts.

If the row does change in between, or the second lookup ends with `badarg`, the process has paid for the row that
was there first. If the new row is larger and does not fit, it pays for a second collection too.

What can be seen from outside:

- the trace events of such a collection tell about a heap without the row. `mbuf_size` in `gc_minor_start` and
  `gc_major_start` is smaller by the row, as are `heap_size` and `recent_size` in `gc_minor_end` and
  `gc_major_end`. All other fields are the same.

## What it brings

Ryzen 7 9700X (Zen 5), user-space instructions / cycles per read, including the loop around it, from seven runs:
the median of the instructions and the least cycles. A process reads rows of about the given size in a loop.
"Before" is the build without this change.

| rows | words | OTP 29.1.1 | before | now | now / before |
|---|---:|---:|---:|---:|---:|
| `set` | 5 | 465 / 77 | 295 / 46 | 296 / 50 | 1.00 / 1.09 |
| `set` | 25 | 894 / 150 | 814 / 131 | 813 / 133 | 1.00 / 1.02 |
| `set` | 45 | 1329 / 218 | 1236 / 185 | 1213 / 186 | 0.98 / 1.01 |
| `set` | 211 | 4667 / 852 | 4600 / 729 | 4282 / 661 | 0.93 / 0.91 |
| `set` | 605 | 12879 / 2102 | 13241 / 2034 | 11364 / 1574 | 0.86 / 0.77 |
| `set` | 2005 | 49589 / 7877 | 44845 / 6922 | 37023 / 5269 | 0.83 / 0.76 |
| `set` | 6005 | 113197 / 19555 | 118271 / 19872 | 105685 / 16606 | 0.89 / 0.84 |
| `bag`, 3 rows a key | 5 | 808 / 137 | 580 / 119 | 583 / 121 | 1.01 / 1.02 |
| `bag`, 3 rows a key | 45 | 3448 / 602 | 3398 / 493 | 3200 / 489 | 0.94 / 0.99 |
| `bag`, 3 rows a key | 211 | 14401 / 2469 | 14632 / 2084 | 12141 / 1641 | 0.83 / 0.79 |
| `ordered_set` | 5 | 430 / 93 | 286 / 49 | 291 / 48 | 1.02 / 0.98 |
| `ordered_set` | 45 | 1276 / 210 | 1207 / 174 | 1203 / 163 | 1.00 / 0.94 |
| `ordered_set` | 211 | 4581 / 757 | 4508 / 643 | 4429 / 627 | 0.98 / 0.98 |
| `ordered_set` | 605 | 12791 / 2077 | 13014 / 1692 | 11152 / 1483 | 0.86 / 0.88 |

The cycles of the small rows differ by up to four from run to run. A read that always finds room costs 267
instructions instead of 266 for a row of three fields in a `set`, and 261 instead of 256 in an `ordered_set`.

Four processes that read the same row of 1,000 list cells at the same time need 1021 ns a read in a `set`
instead of 1497, and 938 instead of 1307 in an `ordered_set` (OTP: 1507 in both). With 20 cells there is no
difference beyond that between two runs.

The tests are in `crates/vm/tests/ets/ets_collect_first.rs`. They compare the reductions, the heap after every
twenty steps of random programs, every collection event and the read at which a limit ends the process with OTP, and
random reads on tiny heaps, also beside writers and with tables that are deleted, renamed, made private or inherited
meanwhile.
