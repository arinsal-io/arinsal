# ETS lookups that do not wait for each other

Many programs keep their configuration, sessions or routing table in ETS, precisely because any process can read
it without asking another process. One would expect such a table to get faster with every core that reads from it.
Often the opposite happens. On OTP 29.1.1, one process that looks up random keys in a table of 1,000 rows needs
24.9 ns per call. Let four processes on four schedulers do the same, and each of them needs 116 ns. Four cores
together now do less work than one core did alone, although nobody writes to the table.

In Arinsal the same call takes 14.3 ns with one process, and 14.3 ns with four. This page explains where the time
goes, how a lookup can do without a lock, and what we pay for that.

## What was replaced

The table is the same in both runtimes: linear hashing, with a chain of rows for each bucket, so a lookup takes O(1)
steps on average. What differs is how a lookup is protected from writers.

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Protection of a lookup | readers-writer lock of the table; with `write_concurrency` also the lock of the bucket | a sequence lock (*seqlock*) in each row, checked after the copy |
| Shared memory written by a lookup | 2 atomic updates, or 4 with the bucket lock | none |
| "Not found", and rows of a bag | covered by the lock | a second sequence counter for the whole table |
| Memory of a removed row | freed at once, since the lock keeps readers out | freed after a grace period (quiescent-state-based reclamation) |
| A writer comes in between | it waits for the readers, or they for it | the lookup throws its copy away and takes the lock |
| Size of a row | 4 words and the tuple | the same: the version uses free bits of the size word |
| 4 processes, `lookup/2`, table without options | 116 ns | 14.3 ns |
| Cost | | writes to a table that several schedulers read take 40 to 80 instructions more |

## Why readers slow each other down

A lookup has to return a row that really existed. If a writer replaces `{alice, 10, open}` by
`{alice, 0, closed}` while we copy the row, we may return the old row or the new one, but never
`{alice, 0, open}`. Such a mixture of two versions is called a *torn read*.

OTP prevents torn reads with a *readers-writer lock*: any number of readers may hold it at once, but a writer
has it alone. This is simple, and it is correct for every operation on the table. Readers do not even wait for each
other, so why do they get slower?

The reason is that taking a read lock is itself a write. The lock must know how many readers there are, so every
lookup increments a counter at its beginning and decrements it at its end. A processor core can only write to memory
that it has in its own cache, and only one core can have a given cache line for writing at a time. The line with the
counter therefore travels from core to core, twice for each lookup. The row itself is never fought over. The counter
is.

The option `read_concurrency` makes this better by giving the readers several counters on different cache lines.
That helps for as long as nobody writes. A writer now has to visit all the counters and wait for the readers behind
each of them, so even a few writes take much of the gain back. In our measurement with three readers and one writer,
the table *with* `read_concurrency` is the slower one on OTP: 534 ns per call instead of 326 ns.

## Check afterwards instead of locking first

A lock is a pessimistic tool: it assumes that a writer will come, and pays for that in advance. In most lookups no
writer comes. So we can turn the order around: read first, without telling anybody, and find out afterwards whether
a writer was there. If there was one, throw the copy away. This is called *optimistic concurrency control*, and
databases use the same idea for transactions.

For this each row carries a *version*. No memory had to be added for it. A row begins with four words, and the size
needs only a part of its 64 bits:

```
 word 0   next row of the bucket
 word 1   hash of the key, 1 bit "deleted under a fixation"
 word 2   list of the things outside the row (large binaries, funs, ...)
 word 3   2 flags | version, 22 bits | size of the row in words, 40 bits
 word 4…  the tuple
```

A writer that changes a row in place, as `ets:update_counter/3` does, follows two rules:

1. Before the first change, add one to the version. It is now odd, which means "being changed".
2. After the last change, add one again. It is now even, which means "at rest".

A lookup reads the version, copies the row, and reads the version once more. If the version was even and is still the
same, no writer touched the row in between, and the copy is a row that existed. The size and the version lie in one
word, so one load gives the lookup both. This protocol is a *seqlock*, as the Linux kernel uses it for its clock, only
that here each row has its own. Here is what happens when a writer does get in between:

```mermaid
sequenceDiagram
    participant R as Lookup
    participant T as Row
    participant W as Writer
    R->>T: read the version: 4
    R->>T: copy the balance: 10
    W->>T: the version becomes 5
    W->>T: balance 0, state closed
    W->>T: the version becomes 6
    R->>T: copy the state: closed
    R->>T: read the version: 6
    Note over R: 6 is not 4, so drop the copy,<br/>take the lock and read again
```

The lookup has copied `10` from the old row and `closed` from the new one, but nobody ever sees this mixture. It has
gone only to the heap of the process that asked, where the call can still take it back. Until the versions have been
compared, the lookup does not follow a single pointer in the copy.

What matters most for speed is what is missing from the picture: the lookup has written nothing that another
scheduler reads. Every core can keep the row and its version in its own cache, and all of them read at full speed.

When the check fails, the lookup does not try its luck again. It takes the lock, as OTP does. A row that is written to
all the time can therefore make a lookup as slow as on OTP, but it can never keep a lookup from finishing.

## A row that disappears while it is read

The version solves only half of the problem. Suppose a lookup has found a row and is about to copy it, and at this
moment another process deletes the row. With a lock this could not happen. Without one, the memory of the row might
already belong to something else, and the version we compare might not be a version any more.

We cannot ask the readers whether they are done, because they tell nobody that they have begun. But we know something
about *schedulers*: a lookup never runs across the end of a time slice. If a scheduler has gone through its main loop
once since the row was removed, any lookup it was in at that time is over. The runtime already collects exactly this
information, called [thread progress](thread-progress.md).

So a row that leaves the table is not freed at once. The scheduler that removed it puts it into a list, and frees it
when every scheduler has made progress. This normally takes less than a few milliseconds. Until then a lookup can
follow any pointer it has found. This way of deciding when memory can be freed is called *quiescent-state-based
reclamation*. It is best known from read-copy-update in the Linux kernel.

## Changes that are more than one step

Inserting, replacing or removing one row changes one link in the chain of a bucket. A single store is either visible
or not, so a lookup sees the chain before the change or after it, and nothing in between.

Some operations need several stores. When a table grows, a bucket is split, and for a moment a row is no longer
reachable where it was and not yet reachable where it will be. A lookup that comes at this moment would report that
the key does not exist. That answer is worse than a torn row, since nothing about "not found" looks suspicious.

Such changes are therefore counted in the table itself, once before they begin and once when they end. This is a
seqlock again, one level up: one word holds the number of changes that are open now and the number ever begun. A lookup that begins while such a change is open takes the lock. One
that found nothing, or that read the rows of a bag, checks at its end that none began meanwhile. A lookup that found its row
in a `set` can skip this check, because the row itself is the proof.

The operations counted this way are splitting and joining buckets, removing several rows of one key from a bag, and
the changes that `ets:select_delete/2`, `ets:match_delete/2` and `ets:select_replace/2` make under one lock.

## What writers pay

An optimistic reader is cheap because the writer does part of its work. In a table that only its owner uses, that
would be a price for nothing. So each table remembers who has looked up in it: nobody, one scheduler, or several. As
long as no lookup can run on another scheduler, writers change and free rows exactly as in OTP. The first lookup of all
and the first one from a second scheduler each take the write lock once, to change what the table remembers. In a private
table only the owner looks up and writes, so nothing has to be remembered while it stays private.

Once several schedulers read a table, replacing a row or updating a counter in place takes 40 to 50 instructions more, and an insert
together with a delete about 80 more. Writes to a table that no other scheduler reads cost what they did with locks,
within 3.5 % of the instructions.

## Where a lock is still taken

The lookups described here are `ets:lookup/2`, `ets:lookup_element/3,4` and `ets:member/2` on tables of the types
`set`, `bag` and `duplicate_bag`. Writers take the same locks as in OTP. So do walks: with `write_concurrency`,
`ets:first/1`, `ets:next/2`, their `lookup` variants and `ets:select/2` hold the lock of a group of buckets until they
have gone through all of them. A row that a step returns cannot change or disappear before it is copied.

A lookup falls back to the lock when

- the table is `compressed` or an `ordered_set`;
- a writer changed the row during the lookup, or a change of several steps is open;
- a list of objects is being inserted, or all objects are being deleted: to other processes these are one change, and
  a lookup that began before it does not return a part of it either;
- an update with a default is putting a new object into the table, until it is clear that the update succeeds;
- a key of a bag has more than 16 objects;
- the protection or the name of the table changed during the lookup.

## What a program can notice

Nothing but the time. Results, exceptions, `error_info`, reductions, traversal order, fixation, access rules, tracing
and match specifications are those of OTP 29.1.1. A process finds what it wrote before. The memory of removed rows
leaves `ets:info(T, memory)` at once, as in OTP. Only `erlang:memory(ets)` follows a little later, when the rows are
really freed.

## Measurements

AMD Ryzen 7 9700X (x86-64), optimised release builds, 4 schedulers, tables of 1,000 rows, random keys, nanoseconds
per call in each process. "With locks" is Arinsal before this change.

| Call | Table options | OTP, 1 process | With locks | Now | OTP, 4 processes | With locks | Now |
|---|---|---:|---:|---:|---:|---:|---:|
| `lookup/2` | none | 24.9 | 15.4 | 14.3 | 116 | 125 | 14.3 |
| `lookup/2` | `read_concurrency` | 62.9 | 17.2 | 14.5 | 64.1 | 17.8 | 14.3 |
| `lookup/2` | `write_concurrency` | 66.7 | 24.5 | 14.4 | 76.4 | 27.2 | 14.2 |
| `lookup_element/3` | `read_concurrency` | 59.4 | 16.6 | 12.0 | 61.0 | 17.1 | 12.6 |
| `member/2` | `read_concurrency` | 56.6 | 15.9 | 9.4 | 57.9 | 16.6 | 9.7 |

Three processes call `lookup/2` and a fourth calls `insert/2`, all calls:

| Table options | OTP | With locks | Now |
|---|---:|---:|---:|
| none | 326 | 341 | 19.5 |
| `read_concurrency` | 534 | 704 | 19.8 |

Two things stand out. The options no longer make a difference for lookups, so a table does not have to be tuned for
its readers. And a program gains only as much as it waits for these locks: Supavisor, a PostgreSQL connection pooler
with 64 clients in transaction mode, went from 175,462 to 179,341 transactions per second (OTP: 130,503).

## Summary

- A read lock is a write to shared memory. This write, not the row, is what slows readers on several cores down.
- A seqlock in the row lets a lookup find out afterwards that it was disturbed. It writes nothing that others read.
- Removed rows are kept until every scheduler has made progress, so that a lookup never reads freed memory.
- Changes of several steps are counted in the table, so that "not found" can be trusted.
- Writers pay a few dozen instructions, but only in tables that several schedulers read.

## For those who change this code: the order of loads and stores

So far we have pretended that all cores see the stores of a writer in the order in which it made them. Processors,
arm64 above all, do not promise that, and neither do compilers. Each pair below must not be seen in the wrong order.
The names are those of the tests in `tools/litmus`, written from the arm64 instructions of the release build.
`tools/litmus/run.sh` runs them with `herd7`: the forbidden outcome has to be impossible, and possible in the same
test with one barrier less.

- **A copy belongs to one version** (`row_update`). The writer stores the odd version, then a release fence, then the
  words, then the even version with release. The lookup loads the version with acquire, copies, and loads the version
  again after an acquire fence. A copy with one newer word finds a newer version. Both sides access every word of the
  row with relaxed atomic loads and stores, so that this also holds in the memory model of Rust and C
  (`c11_row_update`). With plain words it would be a data race (`c11_row_update-plain_words`).
- **A version never repeats** (`row_version_reused`). It has 22 bits in the size word of the row. A row whose version
  is used up moves to a new block.
- **Nothing in a copy is used before the check.** Only when the version is still the same are the pointers in the
  copy adjusted, and references to large binaries, processes of other nodes and the like taken. The row keeps these
  alive: it is not freed before the lookup ends, and a change in place never touches them, because only small
  integers, atoms and numbers change in place in a row with data outside the row. Any other change replaces the row.
- **A link leads to a complete row** (`row_publish`), a directory entry to a complete segment (`segment_reuse`), and
  a name to a complete table (`name_slot_reuse`): a store with release, a load with acquire. This also holds when the
  place was used before and the lookup came with an old size.
- **A miss is a miss** (`section_split`). A split or a join runs between the opening of a section, which is followed
  by a release fence, and its closing with release. A lookup that saw one of its stores also sees that the section was
  opened.
- **An own change comes first** (`unlock_then_lookup`). The first load of a lookup is sequentially consistent and so
  stays behind the store that released an earlier lock of the same thread. Two processes that each write a row and
  then look up the row of the other cannot both miss.
- **The first shared lookup** (`share_lookups`, `private_to_public`). Writers that expect no lookup change and free
  rows in place. The word that allows lookups is stored with release after them, under the write lock, and loaded
  with acquire. A table that was deleted meanwhile is not shared any more.
- **Taking access away** (`revoke_access`). A private table, a new name, a list insert and `delete_all_objects` first
  change the status and then a counter, followed by a release fence. A lookup compares the counter at its end after
  an acquire fence, so it never returns something written after that.
- **Freed after use** (`retire_and_free`, `retire_and_new_walk`). A scheduler confirms thread progress with a release
  store after its last lookup, the leader stores the new value after it has loaded all confirmations, and rows are
  freed after an acquire load of that value.

Another process can still fix and walk a private table, as `ets:info(T, binary)` does. The rows that the owner deleted
meanwhile are then removed by the process that ends the last fixation, by a call or by its exit. That process keeps
them until thread progress, because the owner may be in a lookup. The first write of such a process, which only an ETS
super user can make, ends the private state for good.

`persistent_term` publishes terms and tables the same way (`persistent_term_put`, `persistent_term_table`).

The compiler does not join atomic loads into wide ones, so three words and more are copied with vector registers in
inline assembly: 32 bytes per instruction on arm64, 16 on x86-64, and 32 there for more than 16 words when the
processor has AVX. In the memory model such a block is a set of relaxed atomic loads of the words. It may load a word
more than once and take a part from each load, which covers a processor that splits a vector access. The version check
discards such a word like any other.
