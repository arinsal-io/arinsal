# The hash and the comparison of a table key

Maps with more than 32 keys, `persistent_term` and ETS find an entry by a 64-bit hash of the key and then compare the key with the one in the table. A number or an atom is hashed in place. Any other key goes through a function that walks over the term and mixes two 64-bit halves, `alpha` and `beta`, once for each tag and each word it meets. Parts that are terms themselves wait on a stack.

The order of the keys in a large map follows from this hash, so its value is the same in Arinsal as in OTP, for every term. What differs is where the state is kept on the way. The comparison that follows is described here as well: the terms are then almost always equal.

## What stays the same

The hash of every term, and with it the order of `maps:keys/1`, `maps:to_list/1` and of iterators. `=:=` gives the same answer for every pair of terms: `1` and `1.0`, and `0.0` and `-0.0`, stay different keys. `ordered_set` tables compare with `==`, which is a different function that has not changed. Exceptions and reductions are not affected. All parts work in the same way on x86-64 and arm64.

## One loop, the state in registers

The hash is a chain: each step needs the result of the one before. The function in OTP 29.1.1 serves terms of every kind and any depth, with a stack that grows. This leaves too few registers for the state, so it is stored to memory and read back between two steps.

Arinsal hashes a key in a loop that keeps the whole state in registers. It handles bitstrings, tuples, lists, maps of up to 32 keys, references, floats, large integers, external pids and ports, and external funs. A tuple of numbers and atoms, the most usual key, has nothing that waits and is hashed in a small function of its own, which hands its state over at the first other element. Parts that must wait lie in an array of 64 words that does not grow. If a key needs more, or contains a large map, a local fun, an external reference or a record, the state and the waiting parts go to a second copy of the same loop, compiled for a stack that grows, which goes on from there. No part is hashed twice.

A step ends with `(a + b) * 5 + c`, and `b` is the value that arrives last. A compiler adds `c` at the end, behind the multiplication. Arinsal adds `c / 5` (modulo 2^64) to `a` before `b` arrives, so that two short instructions remain on the way from `b` to the result. This takes 5 to 12 cycles off a key.

## The bytes of a binary

A binary on the heap fills whole words, so its bytes are hashed by words, and the last word is cut to size with two shifts. A binary elsewhere is hashed in blocks of 16 bytes; its last bytes are combined in registers from two loads that overlap. Copying them into a zeroed word and loading that word would wait about 30 cycles for the stores.

## The comparison

Two binaries on the heap are compared by words in place, without a call. A binary, or a tuple whose elements are the same words, that is an element of a compared tuple, map or fun environment is settled where it is met. Only other compound parts go on the stack, as in OTP. Bitstrings at bit offsets are compared 56 bits at a time.

## Hash bits in the `persistent_term` table

The table resolves collisions by going to the next bucket. OTP reads the tuple of each bucket on the way and compares its key. A user space address needs 48 bits, so Arinsal keeps 16 bits of the key's hash in the bucket's word. A bucket with other bits is passed over without reading its tuple. ETS keeps the whole hash with each object and has always checked it first.

## Measured effect

Ryzen 7 9700X (Zen 5), one core, release build with a profile, user-space cycles (instructions) per call including the calling loop, medians of five rotated runs (three for `ets:member/2` and `map_get/2`). "Before" is the build with [ETS lookups that do not take the table lock](ets-lock-free-reads.md). Every lookup finds its key.

| Key | `persistent_term:get/2`: erts 29.1.1 | Before | After | `ets:member/2`: erts 29.1.1 | Before | After |
|---|---:|---:|---:|---:|---:|---:|
| `{7, 8}` | 62.5 (361) | 58.1 (327) | 57.6 (342) | 80.6 (459) | 70.4 (427) | 72.7 (434) |
| `{Module, Name}`, next to another key | 78.6 (450) | 73.6 (416) | 63.3 (353) |  |  |  |
| three atoms in a tuple | 71.7 (389) | 63.3 (360) | 63.9 (379) | 86.2 (487) | 76.2 (460) | 77.8 (471) |
| `{7, {8, 1}, 9}` | 98.5 (557) | 103.6 (644) | 95.0 (572) |  |  |  |
| `<<"tenant_abcdef">>` | 69.1 (421) | 76.5 (447) | 59.5 (379) | 89.4 (519) | 90.6 (547) | 71.9 (469) |
| 40 bytes | 115.2 (683) | 94.9 (500) | 77.5 (454) |  |  |  |
| `{<<"tenant_abc">>, <<"user">>, 5432}` | 128.5 (799) | 152.7 (986) | 115.1 (742) | 149.5 (897) | 168.7 (1,086) | 130.4 (834) |
| list of three atoms | 84.7 (501) | 88.0 (533) | 69.9 (435) | 90.4 (543) | 92.7 (577) | 81.9 (514) |
| map of 6 tags with 3 binaries | 226.2 (1,377) | 276.1 (1,724) | 197.0 (1,271) | 252.1 (1,475) | 289.6 (1,824) | 214.7 (1,360) |
| `"hello world"` | 142.9 (644) | 124.1 (653) | 116.7 (579) |  |  |  |
| `1.5` | 48.3 (287) | 53.1 (324) | 49.6 (300) | 65.9 (385) | 67.9 (424) | 60.6 (390) |
| integer of 71 bits | 59.7 (354) | 66.3 (379) | 63.1 (359) |  |  |  |
| `fun erlang:self/0` | 69.7 (439) | 64.4 (375) | 60.4 (361) | 64.9 (399) | 76.6 (474) | 70.6 (440) |

The same for `map_get/2` in a map of 41 keys:

| Key | erts 29.1.1 | Before | After |
|---|---:|---:|---:|
| `{7, 8}` | 93.0 (430) | 86.6 (376) | 95.4 (387) |
| three atoms in a tuple | 100.4 (458) | 98.4 (409) | 102.4 (424) |
| `<<"tenant_abcdef">>` | 105.8 (489) | 117.0 (496) | 95.7 (424) |
| `{<<"tenant_abc">>, <<"user">>, 5432}` | 174.4 (867) | 198.6 (1,036) | 157.7 (787) |
| list of three atoms | 102.1 (513) | 108.5 (527) | 99.2 (467) |
| map of 6 tags with 3 binaries | 283.9 (1,446) | 320.4 (1,773) | 245.9 (1,316) |
| `1.5` | 55.7 (311) | 65.7 (333) | 57.9 (305) |
| `fun erlang:self/0` | 55.1 (291) | 63.0 (315) | 59.9 (284) |

A tuple of two or three numbers or atoms pays 10 to 20 instructions more than before. Two builds of one source differ by up to 3 cycles in such a row; in a large map these keys are 3 to 9 cycles slower than before.

For comparison, one lookup of a key of the same shape on the same machine, in nanoseconds (a cycle is about 0.18 ns):

| Key | Go `map` under `RWMutex` | Go `map` alone | Java `ConcurrentHashMap`, warm |
|---|---:|---:|---:|
| `{7, 49}` | 11.3 | 6.1 | 3.9 |
| `{7, {8, 1}, 9}` | 12.3 | 7.4 | 5.2 |
| `{"tenant_007", "user", 5432}` | 18.0 | 14.7 | 7.5 |
| `"tenant_abc007"` | 10.8 | 6.0 | 4.3; 16.6 with a new string each time |

A Java string remembers its hash after the first use, so its rows do not hash the bytes again.

In a whole application the effect is small: a connection pooler (Supavisor, six rounds) runs the same number of transactions per second as before with 16 clients and in transaction mode with 64, and 1.5 % more in session mode with 64.

Tests: `crates/vm/tests/bifs/internal_hash_differential.rs` compares the hash with OTP 29.1.1 for binaries of 0 to 100 bytes at byte and bit offsets, for tuples of 0 to 20 elements with 13 kinds of compound terms at every position, for compound terms inside each kind of parent, with more than 64 waiting parts, and the order of large maps with such keys. It also compares `=:=`, `==` and table lookups for 4,000 random terms with their copies and with copies that differ in one place.
