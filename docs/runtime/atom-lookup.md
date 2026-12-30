# Finding an atom by its name

`binary_to_existing_atom(<<"user_id">>, utf8)` asks a simple question: is there an atom with this name, and which one?
Programs ask it for each key of a JSON object, and the runtime itself asks it for each atom in `binary_to_term/1` and
when it loads a module. The answer almost never changes, because atoms are never removed. Still OTP 29.1.1 needs 687
instructions for one call in our measurement, and takes a lock that all schedulers share. Arinsal needs 317 and takes
no lock.

The page is about every place that finds an atom by its name, so also about `binary_to_atom/1,2` and `list_to_atom/1`.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Structure searched | hash table with chaining, grown a little at a time | a second index beside it: open addressing with linear probing, at most half full |
| Hash of the name | PJW, one byte after the other | folded multiplication, 16 bytes at a time |
| Protection of a reader | read lock of the atom table | none; the index is replaced as a whole and freed after thread progress (RCU) |
| Memory touched by a typical lookup | the lock, the bucket, one or more entries of the chain, their names | one slot of 8 bytes, one entry and its name |
| Creating an atom | write lock, insert | the same, and one more store into the index |
| `binary_to_existing_atom/2` | 141 cycles | 85 cycles |
| Cost | two atomic operations on a shared lock for each lookup | 16 to 32 bytes for each atom, at least 256 KiB; two structures to keep equal |

The table of OTP is still there and unchanged. It decides which atoms exist, and it gives them their numbers.

## Where a lookup spends its time

OTP hashes the name, goes to a bucket, and follows a chain of entries, comparing names. It does this under the read
lock of the table, because another process may create an atom in this moment, and then the table may grow and move its
buckets. The lock is of a kind made for many readers, so schedulers rarely wait. But taking and releasing it are two
atomic operations in each lookup.

The hash function reads one byte per step. It is an old and simple function, and it cannot be exchanged, since its
values are visible: `erlang:phash2/1` of an atom is computed from it, and programs may have stored such values.

So there are three costs: the lock, the hash, and the chain. All three come from the table being what it is. Arinsal
leaves it alone and puts a second index beside it, which nobody but the lookup can see. So we are free to choose its
hash function and its shape.

## An index made for one question

The index is one array of 64-bit slots. A slot holds two numbers: 32 bits of the hash of the name, and the number of
the atom. An empty slot is zero.

Let us look up `user_id`:

1. Read the name as two words, its first and its last bytes. For 7 bytes these are two loads of four bytes that
   overlap. Multiply once, and fold the 128-bit product into 32 bits, say `9f3a07c1`.
2. The low bits of the hash give the slot. The slot holds `9f3a07c1` and the number 5120.
3. The hash agrees, so this is almost certainly the atom. Read entry 5120 and compare the name. It is `user_id`, and
   we are done.

If the hash in the slot differs, it is another atom, and we go to the next slot without reading any name. If the slot
is empty, there is no such atom. Because at least half of the slots are empty, a search ends soon. This is an
*open-addressing hash table with linear probing* that stores the hash beside the value.

Names of up to 16 bytes are hashed with one multiplication and compared as two words. Longer names are hashed 16 bytes
at a time.

## Reading while somebody writes

Now the harder question. What if an atom is created while we search, and we hold no lock?

Atoms are never removed and a slot never changes once it is filled. So there are only two things that can happen.

The first is a new slot. The writer first makes the atom complete in the table of OTP, and only then stores the slot,
in one piece. A reader therefore sees either an empty slot or a complete atom, and never something in between.

The second is growth. When the array would become more than half full, the writer makes one of twice the size, copies
all slots into it, and then changes the one pointer that leads to the array. A reader that fetched the pointer earlier
goes on in the old array. There it finds every atom that existed when it began, and can only miss one that is created
at the same time. For such an atom, "not there yet" is a correct answer.

```mermaid
sequenceDiagram
    participant R as Reader
    participant W as Writer (holds the write lock)
    R->>R: fetch pointer: old array
    W->>W: fill new array, twice the size
    W->>W: change pointer to new array
    R->>R: search old array, still allocated
    Note over W: old array waits
    R->>R: next thread progress point
    W->>W: free old array when a later atom is added
```

But when may the old array be freed? A reader leaves no trace, so nobody can count the readers. The answer is the one
the runtime already uses for old code: wait until every scheduler has passed a point at which it holds no such
pointers. This is *read-copy-update*, and the points are described in [thread progress](thread-progress.md).

Threads that do not take part in thread progress cannot be waited for in this way. They take the read lock, which
keeps the writer from changing the array.

## When the atom does not exist

`binary_to_atom/1,2` creates an atom that is missing. If the index has no such name, the ordinary way of OTP follows:
it takes the write lock and looks into the table of atoms again, because another process may have been faster. So two
processes that create the same atom at the same time get the same atom.

## What a program can notice

Results, errors, the numbers of the atoms and their order, the order of terms, `atom_count`, the atom limit and the
reductions are the same. So are `phash2/1` and the hash values in a crash dump, since they come from the table of OTP.

The price is memory. The index takes 256 KiB for up to 16,384 atoms and doubles whenever it is half full. It is
allocated as memory of the atom table, but `erlang:memory(atom)` and `erlang:system_info(allocated_areas)` do not
include it, because both are computed from the table itself.

## Measurements

x86-64, one scheduler, processor cycles in user mode for each call, instructions in brackets, medians of rotated runs.
The middle column is Arinsal without the index.

| Workload | OTP 29.1.1 | Without the index | Arinsal |
|---|---:|---:|---:|
| `binary_to_existing_atom/2` | 141 (687) | 153 (680) | 85 (317) |
| `binary_to_term/1`, small term with atoms | 383 (1,916) | 393 (1,910) | 319 (1,906) |

These numbers are for one scheduler, where nobody else touches the lock. We have not measured many schedulers here.

## Summary

- The atom table of OTP stays as it is, because its numbers and hash values are visible.
- Beside it lies an index that only lookups use. It keeps a part of the hash in each slot, so a lookup normally reads
  one slot and one name.
- Readers take no lock. A slot is stored after its atom is complete, and an array that was replaced is freed only when
  no thread can still be reading it.
- The price is 256 KiB or more of memory, and a second store for each new atom.

## For those who change this code

- **Order.** The slot is stored with release and read with acquire; the same holds for the pointer to the array. All
  writes happen under the write lock of the atom table.
- **Growing** moves slots by the hash they hold and reads no names.
- **Replaced arrays** are freed by the next thread that adds an atom after thread progress was made, so one may stay
  allocated for a while.
- **The hash** of the index must not leave it. Everything a program can see uses the hash of OTP.

Tests:

- `crates/term/src/atom/lookup.rs`: every byte of a name changes the hash, and names of equal length differ in the two
  words.
- `crates/vm/tests/term/atom_random.rs`: atoms made and looked up on several threads while the index grows three times
  and the replaced arrays are freed.
- `crates/vm/tests/bifs/atom_table_differential.rs`: names of every length, and lookups on four schedulers while the
  index grows, compared with OTP 29.1.1.
