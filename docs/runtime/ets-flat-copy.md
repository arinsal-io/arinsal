# Short ETS rows

Counters, flags, routing entries: the rows of many ETS tables look like `{user_4711, 3}`. Such a row is three words
long, a header and two values, and copying three words takes three loads and three stores. On OTP 29.1.1,
`ets:lookup/2` in a `set` table with such rows executes 436 instructions. Copying the row alone accounts for about 78
of the instructions of the same lookup in Arinsal, when it is done in the general way.

This page is about these 78 instructions, and about a similar waste in a search. The first half explains why a copy
has to look at every word, and how one bit in the row can answer the question in advance. The second half is about the
search in an `ordered_set`, where the general way also asks at every step what it could have asked once.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Copy of a row out of the table | word by word, with a decision on the tag of each word | rows of one-word values as one block, all others as in OTP |
| How the row is known to be simple | | one bit beside its size, set when the row is stored |
| Size of a row that is stored | a function call for each value | a call only for values that are larger than a word |
| Search in an `ordered_set` | binary search in an AVL tree, O(log n), general comparison at each node | the same tree and the same path; the type of the searched key is found out once |
| Shared word that remembers the last walk | an atomic exchange in every lookup | read first, and exchanged only if there is something to use |
| Memory of a row | 4 words and the tuple | the same |
| `ets:lookup/2` in a `set`, instructions | 436 | 321 |
| Cost | | one test in each lookup of a row that is not simple |

## Why a copy looks at every word

Tables and processes share nothing that can change or be collected. A row is copied into the table when it is stored,
and out again when it is looked up. Both copies are deep: they contain everything that the row refers to.

In a deep copy a word is more than 64 bits to be moved. The lowest bits of each word, its *tag*, tell what it is. A
small integer or an atom can be moved as it is. A pointer to a list or a tuple must be changed to lead to the new
place. The header of a reference to a large binary means that the binary now has one more user, so its counter must be
incremented and the new reference must be entered in a list of the process.

OTP therefore copies a row in a loop that looks at the tag of each word and branches. That is a sound design. The rows
are stored in one block, so this one loop handles every term of any depth without recursion. But for our
`{user_4711, 3}` the loop finds out three times that there is nothing to do, and it does so again in each of the
lookups that follow, although the row has not changed since it was stored.

## Remember what the insert has seen

Every value of the row passes through the insert, which must know the sizes to allocate the block. That is the right
moment to ask whether all values fit in a word. *Immediate* values are small integers, atoms, `[]`, and pids and ports
of the own node. If the row has nothing else, its words are the complete copy, no matter where they lie.

The answer takes one bit, and the row has one to spare. The word for its size has 64 bits, and a size needs far fewer:

```
 bit 63    the row is compressed
 bit 62    all values are immediate
 61 … 40   version, for lookups without a lock
 39 … 0    size of the tuple in words
```

A lookup loads this word anyway, because it needs the size to reserve room on the heap. If the bit is set, it copies
the words as one block and is done. If not, it copies as OTP does. A lookup that [does not take the table
lock](ets-lock-free-reads.md) loads all the words first and corrects the pointers afterwards; with the bit set, it
leaves out the second step.

The insert gains too. For an immediate value it does not call the function that determines the size of a term, and a
row with the bit is also copied into the table as a block.

## Keeping the bit true

A bit that is wrong would be a disaster: a lookup would hand out pointers into the table. So every operation that
changes a row has to keep it true.

`ets:update_counter/3` and `ets:update_element/3` change a row in place when a one-word value replaces another. The
row stays simple, or stays not simple, and the bit is right without any work. A float or a large integer can also be
overwritten in place by one of the same size, but only where such a value stood before, so the row did not have the
bit. Every other change builds a new row, and the bit is determined anew from all of its values.

The last case is an `ets:insert/2` over an existing row of the same size, which can rewrite the row in place while
other schedulers look it up. If one of the new values is a pointer, the bit is cleared in the same store that ends the
change.

## The search in an `ordered_set`

An `ordered_set` is an *AVL tree*, a binary search tree that is kept balanced. In a table of 1,000 rows a lookup
compares its key with about ten others on its way down. For rows as short as ours, this takes longer than the copy.

At each node OTP calls the general comparison of two terms. It first asks whether both are atoms, then whether both
are small integers, then whether both are floats, and so on. This is necessary, because the keys of a table may be of
any type. But one of the two terms is the same at every node.

Arinsal looks at the type of the searched key once, before it starts. For a small integer it goes down in a loop that
compares whole words, since the order of two small integers is the order of their words. For an atom there is a loop
that compares atoms. In both loops the general comparison is called only at a node whose key is of another type. All
other keys are searched as in OTP. The order is the same in every case, and so is the path through the tree.

The second saving is one atomic instruction. The tree remembers the path of the last `ets:next/2`, so that the next
step need not begin at the root. Only one process at a time can use this memory, so a lookup in OTP claims it with an
atomic exchange and gives it back at the end. The exchange is a write to memory that all readers share. But a program
that only looks up never leaves a path there. Arinsal reads the word first, and when there is no path, the exchange
has nothing to protect and is not made.

## Where it does not help

A row with one string, tuple, float or binary in it is copied as in OTP. It costs one test more, and the calls that
are saved at the insert are saved for its immediate values only. A `compressed` row never has the bit. An insert or an
update in an `ordered_set` searches with the general comparison, because only lookups use the special loops. And a
table with `write_concurrency` is split into many trees that have no remembered path, so there is no exchange to save.

## What a program can notice

Nothing but the time. Results, the memory in `ets:info/2`, the size of the copy on the heap, garbage collection,
compressed tables and the order of an `ordered_set` are those of OTP 29.1.1.

## Measurements

AMD Ryzen 7 9700X (x86-64), the [library benchmark](../benchmarks/README.md) with one scheduler, tables of 1,000 rows
of two small values, random keys. The numbers are instructions per call. "Without" is Arinsal without both techniques
of this page.

| Call | Table | OTP | Without | With |
|---|---|---:|---:|---:|
| `ets:lookup/2` | `set` | 436 | 385 | 321 |
| `ets:lookup/2` | `ordered_set` | 549 | 534 | 371 |
| `ets:insert/2` | `set` | 555 | 513 | 424 |
| `ets:insert/2` | `ordered_set` | 737 | 785 | 683 |

The 78 instructions of the general copy are about 20 % of a lookup in a `set`. The largest gain is that of a lookup in
an `ordered_set`, where the simpler search is added to the simpler copy. The [present
results](../benchmarks/results.md#ets) contain later improvements as well: a lookup takes 14.94 ns in a `set` (OTP:
20.67) and 38.22 ns in an `ordered_set` (OTP: 44.41).

## Summary

- A copy of a row must look at each word, because a word can be a pointer or a counted reference.
- Whether a row contains such words is known when it is stored. Arinsal keeps the answer in one free bit of the row
  and copies simple rows as one block.
- Every operation that changes a row in place keeps the bit true. All others determine it again.
- In the tree of an `ordered_set`, the type of the searched key is found out once instead of at every node, and the
  shared word for the last path is not written when it is not in use.

## For those who change this code: when the bit may be set

The bit may be set only on an uncompressed row whose elements are all immediate. `{}` and `#{}` are not immediate:
they are pointers to a literal, and a row that contains one is copied word by word. A row with the bit has an empty
list of things outside the row, so nothing has to be released when it is freed.

The bit is only used when a whole row is copied out. A single value, as for `ets:lookup_element/3`, is judged by its
own tag.

A lookup without the table lock copies with atomic loads in either case, in vector registers from three words on,
because a writer may change the row at any time. The bit and the version are in one word and are loaded together, so a
bit that was read always belongs to the state of the row that the version check confirms.
