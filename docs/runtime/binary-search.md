# Searching a binary for a short pattern

`binary:match/2,3`, `matches/2,3`, `split/2,3` and `replace/3,4` search for a single pattern with
`memchr` and Boyer-Moore in OTP. Boyer-Moore moves by at most the length of the pattern, and has to
read a byte and two tables before it knows how far. For a short pattern that is a chain of
dependent loads every few bytes.

For a pattern of 2 to 32 bytes Arinsal also starts with `memchr` for the last byte of the pattern,
which decides quickly when that byte is rare or missing. From the first place it finds, Arinsal
compares 32 positions at once with the first and the last byte of the pattern, and looks at the
bytes between only where both are equal. A block without such a position costs a few vector
instructions. The last block ends at the last possible position and
may overlap the one before; a subject with fewer than 32 positions uses blocks of 8, and with fewer
than 8 single positions. After a match the search goes on behind it in the same block.

The search is chosen when the call starts, next to those for longer patterns (Boyer-Moore), one
byte (`memchr`) and several patterns (Aho-Corasick), which are as in OTP. The compiled pattern has
the size it has in OTP. The place for its shift tables stays empty, since this search does not use them.

The code is portable: it compares eight bytes in a 64-bit word, and the compiler makes SSE2 or NEON
instructions of the loop over the words of a block.

## What stays identical

Results, errors, `error_info` and the size of a compiled pattern. A search can be charged fewer reductions, see [Reductions](#reductions).

## Several patterns

For a list of patterns both runtimes build a tree: one node for each byte that patterns do not share, with a table of 256 edges. After that every node gets the node to continue from when the next byte does not fit. OTP finds the children of a node by reading its 256 edges. Nearly all nodes have one child or none. The eleven patterns of the table below make 15 nodes and 3,840 such reads.

Arinsal notes the children of a node in a list while it adds the patterns, and follows the lists. The finished tree, its size and the search are the same. A pattern list that is not compiled in advance is compiled in every call, so this counts most for short subjects. `string:trim/1,2,3`, `string:lexemes/2`, `string:take/3` and others compile their characters in every call as well.

| Workload | erts | before | now |
|---|---:|---:|---:|
| `binary:compile_pattern/1`, 2 patterns of one byte | 1,704 (6,657) | 1,585 (6,242) | 553 (1,820) |
| `binary:compile_pattern/1`, 11 patterns, 20 bytes | 7,216 (26,383) | 7,146 (26,091) | 1,863 (3,522) |
| `binary:compile_pattern/1`, 50 patterns of 6 bytes | 115,783 (396,172) | 118,938 (396,073) | 24,311 (26,209) |
| `binary:split/3`, 2 patterns, 21 bytes | 2,274 (9,002) | 2,075 (8,276) | 770 (3,334) |
| `string:lexemes/2`, 108 bytes | 13,328 (55,941) | 13,241 (56,975) | 11,730 (51,154) |
| `string:trim/1`, 100 characters | 18,539 (71,426) | 19,540 (74,926) | 13,940 (52,314) |

User cycles (instructions) per call, packaged build, medians of rotated runs.

## Reductions

`memchr` is charged as in OTP, and a block costs a tenth of a reduction. Boyer-Moore pays that for
every step of at most the length of the pattern, so a call needs fewer reductions than in OTP and yields
at most as often. In both runtimes `process_info(Pid, reductions)` counts only the first and
last slice of a search that yields several times, so for such a call it can show a higher number
than OTP although less was used.

## Measured effect

x86-64, one scheduler, user cycles (instructions) per call, medians of rotated runs over 1 KB of
text. "Before" is the same runtime with Boyer-Moore.

| Workload | erts | before | now |
|---|---:|---:|---:|
| `binary:matches/2` | 9,116 (18,478) | 9,161 (14,248) | 1,144 (6,094) |
| `binary:replace/4`, global | 10,075 (21,874) | 9,910 (17,309) | 1,941 (9,288) |
| `binary:split/3`, global, a match every few bytes | 7,473 (33,704) | 6,513 (28,593) | 5,000 (24,328) |
| `binary:split/2` | 868 (4,186) | 588 (2,838) | 450 (2,137) |
| `binary:match/2`, no match | 901 (3,988) | 614 (2,763) | 405 (1,917) |

Tests: `crates/vm/src/natives/erl_bif_binary/short_needle.rs` against a plain search, and
`binary_search_differential.rs` and `binary_find_differential.rs` in `crates/vm/tests/bifs`
against OTP 29.1.1: sizes around the blocks and around 32 bytes, scopes, bit offsets, overlapping
matches, yields and reductions, and sets of up to 12 patterns with common beginnings and patterns
inside others.
