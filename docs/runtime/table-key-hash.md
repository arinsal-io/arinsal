# The hash of a table key

Maps with more than 32 keys, `persistent_term` and ETS find an entry by a 64-bit hash of the key. A number or an atom is hashed in place. Any other key goes through a function that walks over the term and mixes two 64-bit halves, `alpha` and `beta`, once for each tag and each word it meets. Parts that are terms themselves wait on a stack.

The order of the keys in a large map follows from this hash, so its value cannot change. What can change is where the state is kept on the way.

## A tuple of numbers and atoms

`{Module, Name}` and `{Id, Counter}` are typical keys. Nothing in such a tuple has to wait, but in OTP 29.1.1, and in Arinsal before, it passes through the general walk. That function prepares its stack first, and because it knows every kind of term it runs out of registers: the state is stored to memory and read back between two steps, each of which needs the result of the one before.

Arinsal now hashes the elements of a tuple in a small loop that keeps the whole state in registers. If it meets an element that is a tuple, list, binary or another compound term, it gives the state and the position to the walk, which goes on from there. No element is hashed twice.

## The end of a binary

A binary is hashed in blocks of 16 bytes, and the rest is made into two numbers. Arinsal used to copy these last bytes into a zeroed word and to load the word. A processor can pass a stored value directly to a later load only if one store covers the load. Here several small stores did, so the load had to wait until they had reached the cache, about 30 cycles for each key. OTP combines the bytes in registers, and so does Arinsal now, with two loads of four bytes that overlap.

## What stays the same

The hash of every term, and with it the order of `maps:keys/1`, `maps:to_list/1` and of iterators. Exceptions and reductions are not affected. Both parts work in the same way on x86-64 and arm64.

## Measured effect

Ryzen 7 9700X (Zen 5), one core, packaged build, user-space cycles (instructions) per `persistent_term:get/1` including the calling loop, medians of five rotated runs.

| Key | erts 29.1.1 | Before | After |
|---|---:|---:|---:|
| `{7, 8, 1, 2, 3}` | 99.4 (582) | 108.6 (616) | 102.8 (557) |
| `<<"tenant_abcdef">>` | 70.9 (420) | 107.6 (456) | 76.9 (445) |
| `{<<"tenant_abc">>, <<"user">>, 5432}` | 126.9 (798) | 184.0 (1,004) | 150.6 (983) |
| `#{1 => 1, 2 => <<"xyz">>, 3 => 4}` | 132.4 (841) | 173.9 (1,022) | 165.0 (1,040) |
| `{7, {8, 1}, 9}` | 100.3 (556) | 105.2 (640) | 105.9 (640) |
| `[1000, 2000, 3000]` | 76.8 (444) | 73.7 (457) | 76.9 (475) |
| `"hello world"` | 142.0 (643) | 119.2 (632) | 123.4 (651) |
| `1.5` | 48.3 (286) | 50.8 (296) | 52.1 (322) |

Keys that are neither tuples nor binaries pay about 20 instructions for the additional function, one to four cycles. `persistent_term:get/1` with the key `{Module, Name}` in the library benchmark went from 64 to 59 cycles; OTP needs 63.

Tests: `crates/vm/tests/bifs/internal_hash_differential.rs` compares the hash with OTP 29.1.1 for binaries of 0 to 100 bytes at byte and bit offsets, for tuples of 0 to 20 elements with 13 kinds of compound terms at every position, and the order of large maps with such keys.
