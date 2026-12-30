# The hash and the comparison of a table key

A program keeps the settings of its tenants in `persistent_term` and reads them with keys such as
`{<<"tenant_abc">>, <<"user">>, 5432}`. Nothing is copied: the call returns a pointer to a term that already exists.
Even so, OTP 29.1.1 executes 799 instructions for each read. They are spent on the key. The runtime has to turn it
into a number, find the place in the table to which the number leads, and make sure that the key found there is the
right one.

Large maps, ETS tables of type `set` and `bag`, and `persistent_term` all work in this way. This page explains why the
number itself must not be changed, what makes it slow to compute, and what can be saved around it.

## What was replaced

The hash function is the same in both runtimes, and so is every value it returns, except for references of another
node that end in zero numbers ([term comparison](term-comparison.md#a-key-that-otp-does-not-find) explains why). What
differs is how it is computed.

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Hash function | the structure and constants of MurmurHash3 (x64, 128 bits), reduced to 64 bits | the same function |
| Parts of the key that wait | a stack that can grow; its end is read from memory and written back whenever a part is put aside or taken up | an array of 64 words with its end in a register; a growing stack only for keys that need it |
| Tuple of one-word elements | the general loop | a small function that needs no stack |
| End of a binary, up to 15 bytes | loaded byte by byte | one to three loads for each word |
| Constant of a mixing step | added behind the multiplication | added before it, while the other operand is still on its way |
| Collisions in `persistent_term` | open addressing with linear probing; the key of every bucket passed is compared | the same, with a 16-bit *fingerprint* of the hash in each bucket |
| Memory | | the same; the fingerprint uses free bits of the pointer |
| `persistent_term:get/2` with the key above, cycles | 128.5 | 115.1 |
| Cost | | lookups with tuples of two or three numbers or atoms take 10 to 20 instructions more than without this change |

## Why the hash cannot be replaced by a faster one

There are hash functions today that are much faster than MurmurHash3 on short keys. A runtime that is free to choose
would take one of them. We are not free, because the values can be seen.

A map with more than 32 keys is a tree that is ordered by the hash of its keys. So the order of `maps:keys/1`,
`maps:to_list/1` and of every map iterator follows directly from the hash. It is not a documented order, but programs
come to depend on it all the same, in the expected output of tests for example. With another function each large map
would come out in another order than on OTP.

The function therefore stays, bit for bit. It works like this. The state consists of two halves of 64 bits, *alpha*
and *beta*, and a counter. A number that fits in a word, an atom or a local pid needs none of this and is mixed
directly, with a few multiplications. Any other key is walked from its outside to its inside. For each part the walk
mixes first a mark for the type into one half, so that `{1}` and `[1]` differ, and then the words of its value into
the other. At the end the two halves are mixed together.

## What makes it slow

A processor executes several instructions at once if they do not depend on each other. A hash is the opposite of that
by design: each step needs the result of the one before. It is one long chain, and the time for a key is the length of
this chain. An instruction on the chain costs time, while one beside it is almost free.

**Memory on the chain.** The function has to serve lists, tuples and maps of any depth. While it works on one element,
the others have to wait on a stack, and the stack must be able to grow, because nobody knows how deep a key is. In OTP
the end of this stack lies in memory, where the function that enlarges it can change it. So whenever a part is put
aside or taken up, the end is loaded, changed and stored, and the next such step waits for this store.

But keys are small. Arinsal lets the parts wait in an array of 64 words, which never grows, so the compiler can keep
its end in a register, just as alpha and beta. Lists, tuples, small maps, binaries, floats and most other keys are
hashed in this way. If more than 64 words have to wait, or the key contains something that is rarely a key, such as a
large map, the state and the waiting parts are handed to a second copy of the same loop that has a growing stack. It
goes on from there, and no part is hashed twice.

The most usual compound key is a tuple of numbers and atoms, such as `{user, 17}`. It has nothing that waits. A small
function of its own hashes it and hands over to the loop if it meets another element.

**A constant on the chain.** A step ends with the calculation `(a + b) * 5 + c`, where `c` is a constant and `b` is
the value that arrives last. Computed in this order, the addition, the multiplication and the second addition all wait
for `b`. Arithmetic with 64-bit words is arithmetic modulo 2^64, and there the number 5 has an inverse. So there is a
constant `c / 5` with

```
 (a + b) * 5 + c   =   ((a + c/5) + b) * 5       (modulo 2^64)
```

The first addition no longer needs `b` and can be done while it is on its way. This shortens each step of the chain a
little, which makes 5 to 12 cycles for a whole key.

## The bytes of a binary

Take the key `<<"tenant_abcdef">>`, 13 bytes. The hash consumes blocks of 16 bytes, two words at a time, so this key
is only an end: one full word and one of five bytes. The obvious way to read an end of unknown length without reading
beyond it is byte by byte, and this is what OTP does: 13 loads, each shifted to its place.

A small binary on the heap of a process always fills whole words. We may read its last word completely and cut off
what does not belong to it with two shifts, which makes two loads for our key.

A binary that lies elsewhere, for example a part of a larger one, has no such space behind it. Its last bytes are read
with loads that overlap, two of them for four to seven bytes:

```
 bytes 8 to 12 of the key    b  c  d  e  f
 first load, 4 bytes         b  c  d  e
 second load, 4 bytes           c  d  e  f
```

The second one is shifted so that the common bytes fall onto each other. Another common way, copying the bytes into a
word filled with zeros and loading that word, would be a trap: a load that covers several smaller stores must wait
until they have left the store buffer, about 30 cycles here.

A bitstring that does not begin at a byte is first copied to a place where it does, as in OTP.

## Finding out that it is the right key

Two different keys can lead to the same place, so the key in the table is always compared with the one we look for. At
this point the two are almost always equal, which means that the comparison cannot stop early. Two binaries on the
heap are compared word by word without a function call, and bitstrings that do not lie on byte boundaries are compared
56 bits at a time instead of byte by byte. How tuples, lists and maps are compared is a topic of its own, see [Term
comparison](term-comparison.md).

More can be saved with the keys that are not the right one. The table of `persistent_term` uses *open addressing*: if
the place for a key is taken, the key goes to the next free one. A lookup walks from its place on until it finds the
key or an empty bucket. The table is kept at most half full, so the walk is short, but for each bucket on the way OTP
follows the pointer to the entry, reads its key and compares it.

The hash already knows more than the place. Only its lowest bits choose the bucket, and the others are forgotten. An
address on today's processors needs 48 bits, so there is room for 16 of them in the word of the bucket:

```
 63 …                                     16 | 15 …          0
 address of the entry {Key, Value}, 48 bits  | highest bits of the hash
```

A bucket whose 16 bits differ from ours holds another key, and we go on without touching its entry. Only one of 65,536
other keys gets past this test by chance, and then the comparison decides as before. The same idea is known as a
*fingerprint* or *tag* from hash tables such as SwissTable, which keeps 7 bits for each entry in an array of its own.
Here a separate array is not worth its cache line, since the walks are so short. ETS needs none of this: it has always
kept the hash of the key with each row, in OTP too, and compares it first.

## Where it does not pay

The key `{7, 8}` has nothing that waits and no bytes. For such tuples the original function is already good, and the
division of the work into several functions costs 10 to 20 instructions. In `persistent_term` the time is the same
with and without, but in a map of 41 keys these keys take 3 to 9 cycles more than without the change, and 2 cycles
more than in OTP. A float and a fun such as `fun erlang:self/0` have little to hash as well. They gain a few cycles
and are still slightly behind OTP in some of the tables below, and so is a large integer. The gain grows with the
number of parts and bytes in the key.

## What a program can notice

Only the time, and that a reference of another node with zero numbers at its end is found by the shorter form of it.
Every other hash is that of OTP, and with it the order of large maps. `=:=` gives the same answer for every
pair of terms: `1` and `1.0` stay different keys, and so do `0.0` and `-0.0`. `ordered_set` tables compare with `==`
and do not use a hash. Exceptions and reductions are not affected. All parts work in the same way on x86-64 and arm64.

## Measurements

AMD Ryzen 7 9700X (Zen 5), one core, release builds with a profile. The numbers are user-space cycles and instructions
per call, with the calling loop: medians of five rotated runs, and of three for `ets:member/2` and `map_get/2`. Every
lookup finds its key. "Without" is Arinsal before the changes of this page.

`persistent_term:get/2`:

| Key | Cycles, OTP | Without | With | Instructions, OTP | Without | With |
|---|---:|---:|---:|---:|---:|---:|
| `{7, 8}` | 62.5 | 58.1 | 57.6 | 361 | 327 | 342 |
| `{Module, Name}`, next to another key | 78.6 | 73.6 | 63.3 | 450 | 416 | 353 |
| three atoms in a tuple | 71.7 | 63.3 | 63.9 | 389 | 360 | 379 |
| `{7, {8, 1}, 9}` | 98.5 | 103.6 | 95.0 | 557 | 644 | 572 |
| `<<"tenant_abcdef">>` | 69.1 | 76.5 | 59.5 | 421 | 447 | 379 |
| a binary of 40 bytes | 115.2 | 94.9 | 77.5 | 683 | 500 | 454 |
| `{<<"tenant_abc">>, <<"user">>, 5432}` | 128.5 | 152.7 | 115.1 | 799 | 986 | 742 |
| list of three atoms | 84.7 | 88.0 | 69.9 | 501 | 533 | 435 |
| map of 6 tags with 3 binaries | 226.2 | 276.1 | 197.0 | 1,377 | 1,724 | 1,271 |
| `"hello world"` | 142.9 | 124.1 | 116.7 | 644 | 653 | 579 |
| `1.5` | 48.3 | 53.1 | 49.6 | 287 | 324 | 300 |
| integer of 71 bits | 59.7 | 66.3 | 63.1 | 354 | 379 | 359 |
| `fun erlang:self/0` | 69.7 | 64.4 | 60.4 | 439 | 375 | 361 |

`{Module, Name}` "next to another key" is the case in which another entry occupies the first bucket. Here the
fingerprint saves the look at that entry.

`ets:member/2`:

| Key | Cycles, OTP | Without | With | Instructions, OTP | Without | With |
|---|---:|---:|---:|---:|---:|---:|
| `{7, 8}` | 80.6 | 70.4 | 72.7 | 459 | 427 | 434 |
| three atoms in a tuple | 86.2 | 76.2 | 77.8 | 487 | 460 | 471 |
| `<<"tenant_abcdef">>` | 89.4 | 90.6 | 71.9 | 519 | 547 | 469 |
| `{<<"tenant_abc">>, <<"user">>, 5432}` | 149.5 | 168.7 | 130.4 | 897 | 1,086 | 834 |
| list of three atoms | 90.4 | 92.7 | 81.9 | 543 | 577 | 514 |
| map of 6 tags with 3 binaries | 252.1 | 289.6 | 214.7 | 1,475 | 1,824 | 1,360 |
| `1.5` | 65.9 | 67.9 | 60.6 | 385 | 424 | 390 |
| `fun erlang:self/0` | 64.9 | 76.6 | 70.6 | 399 | 474 | 440 |

`map_get/2` in a map of 41 keys:

| Key | Cycles, OTP | Without | With | Instructions, OTP | Without | With |
|---|---:|---:|---:|---:|---:|---:|
| `{7, 8}` | 93.0 | 86.6 | 95.4 | 430 | 376 | 387 |
| three atoms in a tuple | 100.4 | 98.4 | 102.4 | 458 | 409 | 424 |
| `<<"tenant_abcdef">>` | 105.8 | 117.0 | 95.7 | 489 | 496 | 424 |
| `{<<"tenant_abc">>, <<"user">>, 5432}` | 174.4 | 198.6 | 157.7 | 867 | 1,036 | 787 |
| list of three atoms | 102.1 | 108.5 | 99.2 | 513 | 527 | 467 |
| map of 6 tags with 3 binaries | 283.9 | 320.4 | 245.9 | 1,446 | 1,773 | 1,316 |
| `1.5` | 55.7 | 65.7 | 57.9 | 311 | 333 | 305 |
| `fun erlang:self/0` | 55.1 | 63.0 | 59.9 | 291 | 315 | 284 |

Two builds of the same source differ by up to 3 cycles in the rows of small tuples, so smaller differences there mean
nothing.

How far is this from other languages? One lookup of a key of the same shape on the same machine, in nanoseconds:

| Key | Go `map` under `RWMutex` | Go `map` alone | Java `ConcurrentHashMap`, warm |
|---|---:|---:|---:|
| `{7, 49}` | 11.3 | 6.1 | 3.9 |
| `{7, {8, 1}, 9}` | 12.3 | 7.4 | 5.2 |
| `{"tenant_007", "user", 5432}` | 18.0 | 14.7 | 7.5 |
| `"tenant_abc007"` | 10.8 | 6.0 | 4.3, or 16.6 with a new string each time |

A cycle is about 0.18 ns, so our 57.6 cycles for `{7, 8}` are 10.4 ns, and the 115.1 cycles for the key with two
binaries are 20.7 ns. A Java string remembers its hash after the first use, so three of its four values do not contain
the work for the bytes.

## Summary

- The hash of OTP decides the order of large maps, so its values must stay. Only the way to compute them can change.
- A hash is one long chain of dependent steps. What helps is to take work off this chain: no memory for the waiting
  parts, and a constant that is added earlier.
- The last bytes of a binary are read with one to three loads for each word instead of one for each byte.
- `persistent_term` keeps 16 bits of the hash beside each pointer and passes over other keys without reading them.
- Keys with binaries, lists or nested terms take 6 to 29 % fewer cycles in `persistent_term:get/2` than without these
  changes. Small tuples of numbers and atoms gain nothing.

## For those who change this code: kinds of keys, and tests

The first loop has room for 64 waiting words and code for bitstrings, tuples, lists, maps of up to 32 keys, references
of the own node, floats, large integers, pids and ports of other nodes, and external funs. Large maps, local funs,
references of other nodes and native records continue in the copy with the growing stack. Their code would push the
state out of the registers of the first loop.

The values are equal to those of OTP as far as they are defined by the term, except that zero numbers at the end of a
reference of another node are left out. The hash of an atom contains its index in
the atom table, and the hashes of external funs and of pids, ports and references of other nodes contain an address or
an index of the running node. In OTP, too, these differ from one start to the next, and they never leave the node.

A bucket of `persistent_term` and its fingerprint are one word, so a reader without a lock always gets both from one
state.

`crates/vm/tests/bifs/internal_hash_differential.rs` compares the hash with OTP: binaries of 0 to 100 bytes at byte
and bit offsets, tuples of 0 to 9 and of 20 elements with 13 kinds of compound terms at every position, compound terms
inside each kind of parent, more than 64 waiting parts, and the order of large maps with such keys. It also compares
`=:=`, `==` and lookups in tables for 4,000 random terms with their copies, and with copies that differ in one place.
