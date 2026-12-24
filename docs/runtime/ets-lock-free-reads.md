# ETS lookups without the table lock

`ets:lookup/2`, `ets:lookup_element/3,4` and `ets:member/2` on `set`, `bag` and `duplicate_bag` tables
read the table without taking its lock. Any number of schedulers can look up in one table at the same
time, also while another one writes to it, and none of them waits.

OTP 29.1.1 takes the read lock of the table for every lookup, and a second lock, that of the bucket, in
tables with `write_concurrency`. Taking a read lock writes to memory that all readers share, so readers on
different schedulers slow each other down. `read_concurrency` spreads those writes over several cache
lines, which helps until the first write to the table: a writer has to stop all readers.

## How it works

**Memory stays readable.** A lookup runs on a normal scheduler, between two reports of
[thread progress](thread-progress.md). A row or a bucket segment that is taken out of a table is kept in a
list of the scheduler that removed it and freed after every scheduler has made progress. A lookup can
therefore follow any pointer that it finds.

**A row has a version.** The size word of a row also holds a 22-bit version. A writer that changes a row in
place, for example `ets:update_counter/3`, makes the version odd first and even again afterwards. A lookup
copies the row and then compares the version. A row whose version is used up is moved to a new block, so
that a version never repeats while a lookup runs. Rows with data outside the row, such as large binaries,
are always replaced and never rewritten.

**A chain changes with one store.** Inserting, replacing and removing a row each change one link. Splitting
or joining buckets, removing several rows of one key from a bag, and the changes that `ets:select_delete/2`,
`ets:match_delete/2` or `ets:select_replace/2` makes under one lock are more than one: such a change is
counted in the table before it begins and when it ends. A lookup does not start while such a change is open,
and one that found nothing, or that read a bag, checks that none was open or began in the meantime.

**The lock is still there.** Writers take the same locks as in OTP. A lookup takes the lock, as in OTP, when

- the table is `compressed` or an `ordered_set`;
- a writer changed the row during the lookup, or is making several changes that are one for other processes;
- a list of objects is being inserted, or all objects are being deleted: to other processes these are one
  change;
- a key of a bag has more than 16 objects;
- the protection or the name of the table changed during the lookup.

**Writers pay only when there are readers.** A table remembers which scheduler looked up in it: none, one, or
several. As long as no lookup can run on another scheduler, a write changes and frees rows as before.
The first lookup from a second scheduler takes the write lock once to change this. A private table never
leaves the first state while it stays private.

## What stays the same

Results, exceptions, `error_info`, reductions, traversal order, fixation, access rules, tracing, match
specifications and `ets:info/1,2` with `memory` are those of OTP 29.1.1. Memory of removed rows leaves
`ets:info(T, memory)` at once; `erlang:memory(ets)` follows when the rows are freed, which normally takes
less than a few milliseconds.

## Measured

x86-64 (AMD Ryzen 7 9700X), release builds with a profile, 4 schedulers, tables of 1,000 rows, random keys, nanoseconds per call in each
process.

| Call | Table options | OTP, 1 process | before | now | OTP, 4 processes | before | now |
|---|---|---:|---:|---:|---:|---:|---:|
| `lookup/2` | none | 24.9 | 15.4 | 14.3 | 116 | 125 | 14.3 |
| `lookup/2` | `read_concurrency` | 62.9 | 17.2 | 14.5 | 64.1 | 17.8 | 14.3 |
| `lookup/2` | `write_concurrency` | 66.7 | 24.5 | 14.4 | 76.4 | 27.2 | 14.2 |
| `lookup_element/3` | `read_concurrency` | 59.4 | 16.6 | 12.0 | 61.0 | 17.1 | 12.6 |
| `member/2` | `read_concurrency` | 56.6 | 15.9 | 9.4 | 57.9 | 16.6 | 9.7 |
| `lookup/2`, three processes, `insert/2` in the fourth, all calls | none | | | | 326 | 341 | 19.5 |
| `lookup/2`, three processes, `insert/2` in the fourth, all calls | `read_concurrency` | | | | 534 | 704 | 19.8 |

Supavisor, a PostgreSQL connection pooler, release builds with a profile, medians of 6 rounds, transactions per
second:

| Mode | Clients | OTP | before | now |
|---|---:|---:|---:|---:|
| transaction | 16 | 120,132 | 169,187 | 172,031 |
| transaction | 64 | 130,503 | 175,462 | 179,341 |
| session | 16 | 177,724 | 224,243 | 226,207 |
| session | 64 | 191,393 | 254,616 | 258,876 |

Writes to a table that no other scheduler looks up in cost what they did before (within 3.5 % of the
instructions). The first lookup from a second scheduler makes later writes to that table more expensive: 40
to 50 instructions for replacing a row or updating a counter in place, about 80 for an insert and a delete
together.
