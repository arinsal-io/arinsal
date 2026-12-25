# ETS lookups that do not wait for each other

An ETS lookup returns whole rows: each one was in the table at some moment during the call, and is never
a mixture of two versions. A process finds what it wrote before. OTP 29.1.1 ensures this with locks: the
read lock of the table for every lookup, and a second lock, that of the bucket, in tables with
`write_concurrency`. That works for every operation in the same way. But taking a read lock writes to memory
that all readers share, so readers on different schedulers slow each other down. `read_concurrency` spreads
those writes over several cache lines, which helps until the first write to the table: a writer has to stop
all readers.

In Arinsal a lookup checks instead of locking. It copies the row and then looks at a version in the row,
which tells whether a writer changed the row meanwhile. Reading writes nothing that schedulers share, so any
number of them can look up in one table at the same time, also while another one writes to it. If a writer
did change the row, the lookup takes the lock as in OTP and reads again.

This covers `ets:lookup/2`, `ets:lookup_element/3,4` and `ets:member/2` on `set`, `bag` and `duplicate_bag`
tables. Writers take the same locks as in OTP.

## What stays the same

Results, exceptions, `error_info`, reductions, traversal order, fixation, access rules, tracing, match
specifications and `ets:info/1,2` with `memory` are those of OTP 29.1.1. Memory of removed rows leaves
`ets:info(T, memory)` at once; `erlang:memory(ets)` follows when the rows are freed, which normally takes
less than a few milliseconds.

## When a lookup takes the lock

- The table is `compressed` or an `ordered_set`.
- A writer changed the row during the lookup, or is making several changes that are one for other processes.
- A list of objects is being inserted, or all objects are being deleted: to other processes these are one
  change, and a lookup that began before it does not return a part of it either.
- An update with a default is putting a new object into the table, until it is clear that the update succeeds.
- A key of a bag has more than 16 objects.
- The protection or the name of the table changed during the lookup.

## How it works

**Memory stays readable.** A lookup runs on a normal scheduler, between two reports of
[thread progress](thread-progress.md). A row or a bucket segment that is taken out of a table is kept in a
list of the scheduler that removed it and freed after every scheduler has made progress. A lookup can
therefore follow any pointer that it finds.

**A row has a version.** The size word of a row also holds a 22-bit version. A writer that changes a row in
place, for example `ets:update_counter/3`, makes the version odd first and even again afterwards. A lookup
copies the row and then compares the version. A row whose version is used up is moved to a new block, so
that a version never repeats while a lookup runs. In a row with data outside the row, such as a large binary,
only small integers, atoms and numbers change in place; any other change replaces the row.

**A chain changes with one store.** Inserting, replacing and removing a row each change one link. Splitting
or joining buckets, removing several rows of one key from a bag, and the changes that `ets:select_delete/2`,
`ets:match_delete/2` or `ets:select_replace/2` makes under one lock are more than one: such a change is
counted in the table before it begins and when it ends. A lookup does not start while such a change is open,
and one that found nothing, or that read a bag, checks that none was open or began in the meantime.

**Writers expect readers only when there are some.** A table remembers which scheduler looked up in it: none, one, or
several. As long as no lookup can run on another scheduler, a write changes and frees rows as in OTP.
The first lookup from a second scheduler takes the write lock once to change this. A private table never
leaves the first state while it stays private.

## Why a lookup sees no torn, lost or freed row

Each case below is a pair of stores and loads that must not be seen in the wrong order, also on arm64, where
the hardware may reorder them. The names are those of the tests in `tools/litmus`, written from the arm64
instructions of the release build. `tools/litmus/run.sh` runs them with `herd7`: the forbidden outcome has to
be impossible, and possible in the same test with one barrier less.

- **A copy belongs to one version** (`row_update`). The writer stores the odd version, then a release fence,
  then the words, then the even version with release. The lookup loads the version with acquire, copies, and
  loads the version again after an acquire fence. A copy with one newer word finds a newer version. A version
  that is used up moves the row to a new block (`row_version_reused`). Both sides access every word of the row
  with relaxed atomic loads and stores, so that this also holds in the memory model of Rust and C
  (`c11_row_update`): with plain words it would be a data race (`c11_row_update-plain_words`).
- **Nothing in a copy is used before the check.** The words go to the heap of the caller first. Only when the
  version is still the same are the pointers in them adjusted and references to large binaries, processes of other
  nodes and the like taken, all from the private copy. The row itself keeps these alive: it is not freed before
  the lookup ends, and a change in place never touches them.
- **A link leads to a complete row** (`row_publish`), a directory entry to a complete segment
  (`segment_reuse`), and a name to a complete table (`name_slot_reuse`): a store with release, a load with
  acquire. This also holds when the place was used before and the lookup came with an old size.
- **A miss is a miss** (`section_split`). A split or a join runs between the opening of a section, which is
  followed by a release fence, and its closing with release. A lookup that saw one of its stores also sees that
  the section was opened.
- **An own change comes first** (`unlock_then_lookup`). The first load of a lookup is sequentially consistent
  and so stays behind the store that released an earlier lock of the same thread. Two processes that each write
  a row and then look up the row of the other cannot both miss.
- **The first shared lookup** (`share_lookups`, `private_to_public`). Writers that expect no lookup change and
  free rows in place. The word that allows lookups is stored with release after them, under the write lock, and
  loaded with acquire. A table that was deleted meanwhile is not shared any more.
- **Taking access away** (`revoke_access`). A private table, a new name, a list insert and
  `delete_all_objects` first change the status and then a counter, followed by a release fence. A lookup
  compares the counter at its end after an acquire fence, so it never returns something written after that.
- **Freed after use** (`retire_and_free`, `retire_and_new_walk`). A scheduler confirms thread progress with a
  release store after its last lookup, the leader stores the new value after it has loaded all confirmations,
  and rows are freed after an acquire load of that value.

`persistent_term` publishes terms and tables the same way (`persistent_term_put`, `persistent_term_table`).

The compiler does not join atomic loads into wide ones, so three words and more are copied with vector registers in
inline assembly: 32 bytes per instruction on arm64, 16 on x86-64, and 32 there for more than 16 words when
the processor has AVX. In the memory model such a block is a set of relaxed atomic loads of the words. It may
load a word more than once and take a part from each load, which covers a processor that splits a vector
access. The version check discards such a word like any other.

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
