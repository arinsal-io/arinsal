# ETS lookups that collect garbage before they copy

A process walks through a table of sessions and calls `ets:lookup/2` for each key. The rows are of some size, say a
key and a list of a hundred numbers. Each lookup copies one row to the heap of the process, and that copy should be
most of the work. On OTP 29.1.1 many of these rows are copied twice. The second copy brings the program nothing, and
with rows of 2,000 words a lookup without it takes 24 % fewer cycles in Arinsal than one with it.

This page explains where the second copy comes from, how a lookup can avoid it by doing its search twice, and when
that is a good trade.

## What was replaced

Both runtimes find the row in the same way and use the same generational copying collector. What differs is the order
of two steps when the heap is full.

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| A row that does not fit on the heap | copied to a *heap fragment*, a block beside the heap; the next collection moves it to the heap | the process collects first, looks the row up again and copies it to the heap |
| Copies of such a row of n words | 2, so 2n words | 1, so n words |
| Searches in the table | 1 | 2 |
| Extra memory | a fragment as large as the row | the table and the key, outside the heap, during the collection |
| Rows it is used for | | from 32 words on, from 256 if the lookup takes the table lock |
| Rows of 2,005 words in a `set`, cycles per lookup | 7,877 | 5,269 |
| Cost | | 1 to 5 instructions more for a lookup that finds room |

## Where the second copy comes from

An ETS table lives outside all heaps, and a process gets a copy of a row, never a pointer to it. So `ets:lookup/2`
needs free space on the heap for the copy. How much it needs, it learns only when it has found the row. At that moment
it may hold the lock of the table, and it holds a pointer to a row that another process may want to delete.

If the space is not there, the usual answer of a runtime with a copying collector would be to collect now. OTP does
not do this inside the lookup, and for a good reason: a collection takes as long as the live data of the process
demands, and for all this time writers would have to wait for the lock. Instead OTP asks for a heap fragment. This
always works at once, the row is copied to it, and the lock is released.

The fragment is only a temporary place. When the fragments of a process hold more than the free part of its heap, the
code that runs directly after `ets:lookup/2` starts a collection. It moves everything the process still uses to a heap
of sufficient size, and the row, which the program has just asked for, is always among it.

```
 OTP       table ──copy──▶ fragment ──collection──▶ heap      the row is copied twice
 Arinsal   collection, then  table ──copy──▶ heap             the row is copied once
```

One might think that this is a rare case. But a process that reads rows in a loop fills its heap with nothing else.
Whenever the heap runs full, it runs full in a lookup, so most of its collections begin exactly in this way.

## A lookup can be made again

The collection has to come before the copy, and it must not happen while the lookup is in the table. Both are possible
because a lookup changes nothing. We can break it off at any point, forget what it has found, and begin again later.

So when a lookup finds that a row does not fit, and that OTP would collect directly after it, it copies nothing. It
leaves the table and keeps nothing but the size of the row and of its binaries. The process collects its garbage, and
the new heap is made large enough for a row of this size. Then the lookup starts from the beginning, finds the row
again, and copies it to the heap, where it stays.

We pay with a second search, which has a small and nearly fixed price, and save a copy whose price grows with the row.
For a row of a few words this is a bad trade. The lookup therefore collects first only from 32 words on. When it has
to take the table lock, the limit is 256 words, because a second search takes the lock a second time and other
processes want it too. This concerns every lookup in an `ordered_set` or a `compressed` table, and [some in other
tables](ets-lock-free-reads.md#where-a-lock-is-still-taken).

## The table can change in between

The lookup now has a gap in its middle. While the process collects, another process may replace the row, delete it, or
delete the whole table.

```mermaid
sequenceDiagram
    participant P as Reader
    participant T as Table
    participant W as Writer
    P->>T: look up alice: 211 words, no room
    Note over P: leaves the table, collects garbage,<br/>makes room for 211 words
    W->>T: replaces the row of alice
    P->>T: look up alice again
    T->>P: the new row, copied to the heap
```

This is harmless, since nothing from the first search is used any more except the size. The result is that of a call
made a moment later, and no program can know in which moment its call reached the table. If the table was deleted or
made private meanwhile, or if it was called by its name and has been renamed, the lookup ends with `badarg`, as a
later call would.

What if the new row is larger and does not fit again? Then a third attempt might fail in the same way, and a busy
writer could keep the reader going forever. So the second search never gives up. A row that does not fit now goes to a
fragment, as in OTP, and the process may then collect once more.

## The collection must not look different

A program can observe its garbage collections: through reductions, `process_info/2`, tracing, and above all through
`max_heap_size`, which ends a process whose heap grows too large. All this should not depend on the order in which the
runtime does its work. The collection therefore counts the row that is not there yet:

- The new heap is sized as if it already held the row, and the limit for binaries outside the heap as if the row's
  binaries were already referenced.
- The process is charged the reductions for moving the row: one for every ten words, and one more for every hundred
  words when the heap was resized.
- `max_heap_size` is checked with the row, and with its binaries if the limit includes those.
- After the copy the row counts as a survivor of one collection. The next collection moves it to the old heap, as it
  would have done after OTP's second copy.

## Where the row still goes to a fragment

A lookup copies to a fragment, as in OTP, when the row is smaller than the limits above, or when OTP would not collect
after it either. It also does so when the collections of the process are disabled or have to wait. One such case is a
heap so large that a dirty scheduler must collect it: that scheduler then moves the row as well.

Only `ets:lookup/2` looks twice. `ets:lookup_element/3,4`, `ets:take/2`, and `ets:next_lookup/2` and its relatives
copy as in OTP.

## What a program can notice

The results, the errors and the order of the rows of a bag are the same. As long as no other process changes the row
between the two searches, these are the same too:

- the reductions, and so the length of the turns of a process;
- the number of collections, which of them are major, and all sizes in `garbage_collection_info` after them;
- the lookup at which `max_heap_size` ends a process;
- the words that `call_memory` tracing counts.

If the row does change in between, or the second search ends with `badarg`, the process has paid for the row that was
there first.

There is one difference that remains visible. The trace events of such a collection describe a heap without the row,
because the row is not there yet. `mbuf_size` in `gc_minor_start` and `gc_major_start` is smaller by the row, and so
are `heap_size` and `recent_size` in `gc_minor_end` and `gc_major_end`. All other fields are the same.

## Measurements

AMD Ryzen 7 9700X (Zen 5). A process reads rows of about the given size in a loop. The numbers are user-space
instructions and cycles for each read, with the loop around it: the median of the instructions and the least cycles of
seven runs. "Without" is Arinsal with the lookup that always uses a fragment.

| Table | Words in a row | Instructions, OTP | Without | With | Cycles, OTP | Without | With |
|---|---:|---:|---:|---:|---:|---:|---:|
| `set` | 5 | 465 | 295 | 296 | 77 | 46 | 50 |
| `set` | 25 | 894 | 814 | 813 | 150 | 131 | 133 |
| `set` | 45 | 1,329 | 1,236 | 1,213 | 218 | 185 | 186 |
| `set` | 211 | 4,667 | 4,600 | 4,282 | 852 | 729 | 661 |
| `set` | 605 | 12,879 | 13,241 | 11,364 | 2,102 | 2,034 | 1,574 |
| `set` | 2,005 | 49,589 | 44,845 | 37,023 | 7,877 | 6,922 | 5,269 |
| `set` | 6,005 | 113,197 | 118,271 | 105,685 | 19,555 | 19,872 | 16,606 |
| `bag`, 3 rows a key | 5 | 808 | 580 | 583 | 137 | 119 | 121 |
| `bag`, 3 rows a key | 45 | 3,448 | 3,398 | 3,200 | 602 | 493 | 489 |
| `bag`, 3 rows a key | 211 | 14,401 | 14,632 | 12,141 | 2,469 | 2,084 | 1,641 |
| `ordered_set` | 5 | 430 | 286 | 291 | 93 | 49 | 48 |
| `ordered_set` | 45 | 1,276 | 1,207 | 1,203 | 210 | 174 | 163 |
| `ordered_set` | 211 | 4,581 | 4,508 | 4,429 | 757 | 643 | 627 |
| `ordered_set` | 605 | 12,791 | 13,014 | 11,152 | 2,077 | 1,692 | 1,483 |

The gain begins between 45 and 211 words and is largest at some hundred to a few thousand words. For the small rows
the cycles differ by up to four from run to run, so the table shows no gain and no loss there. A lookup that always
finds room executes 267 instructions instead of 266 for a row of three fields in a `set`, and 261 instead of 256 in an
`ordered_set`.

When several processes read, each of them saves its own second copy. Four processes read the same row of 1,000 list
cells at the same time, in nanoseconds per read:

| Table | OTP | Without | With |
|---|---:|---:|---:|
| `set` | 1,507 | 1,497 | 1,021 |
| `ordered_set` | 1,507 | 1,307 | 938 |

With rows of 20 cells there is no difference beyond that between two runs.

## Summary

- A lookup cannot collect garbage while it holds a row of the table, so OTP copies a row that does not fit to a heap
  fragment. The collection that follows copies it again.
- A lookup changes nothing and can be repeated. Arinsal leaves the table, collects, and looks up once more, so that
  the row is copied once, to its final place.
- This trades a copy for a search. It is done from 32 words on, or from 256 words if the search needs the table lock.
- The collection counts the row in advance. Sizes, reductions and limits are therefore those of OTP, and only the
  trace events of the collection show that the row was not there yet.

## For those who change this code: conditions and tests

The question "would OTP collect after this call?" has to be answered exactly as OTP answers it. OTP compares the words
in the fragments with the free part of the heap. The generated code for arm64 compares words with words. The generated
code for x86-64 compares the words with the free *bytes*, so there the fragments grow to eight times the free part
before a collection. Arinsal makes the comparison of OTP on each of the two. The answer is also yes when the binaries
of the row would take the process over its limit for binaries outside the heap.

The table and the key are copied to a place outside the heap for the time of the collection. In OTP they are dead when
the collection runs. They must not be roots here either, or the collection would keep something alive that OTP frees.

A process does not collect first while its collections are disabled, delayed or forced, or while a dirty scheduler has
one to do for it.

The tests are in `crates/vm/tests/ets/ets_collect_first.rs`. They compare Arinsal with OTP: the reductions, the heap
after every twenty steps of random programs, every collection event, and the read at which a limit ends the process.
Random reads on tiny heaps also run beside writers, and with tables that are deleted, renamed, made private or
inherited during the collection.
