# Searching a binary for a short pattern

Finding all places of a short pattern in 1 KB of text with `binary:matches/2` takes 9,116 cycles in OTP 29.1.1, about
nine for each byte. That is slow for a search, and it is not because the algorithm is bad. OTP uses Boyer-Moore, which
is famous for *not* reading every byte. But it gets its speed from long patterns, and most patterns in programs are
short: a comma and a space, `\r\n`, a tag, a key. For a pattern of 2 to 32 bytes Arinsal searches in another way and
needs 1,144 cycles.

The page is about `binary:match/2,3`, `binary:matches/2,3`, `binary:split/2,3`, `binary:replace/3,4` and
`binary:compile_pattern/1`.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Pattern of one byte | `memchr` of the C library | the same |
| Pattern of 2 to 32 bytes | `memchr` for the last byte, then Boyer-Moore; `memchr` again after each match | `memchr` for the last byte, then a filter on the first and last byte for 32 positions at once |
| Longer pattern | Boyer-Moore | the same |
| Several patterns | Aho-Corasick automaton with a table of 256 edges in each node | the same |
| Building the automaton | reads all 256 edges of each node to find its children | keeps a list of the children of each node while it is built |
| Work for a text of n bytes, a pattern of m | between n / m and n steps, each waits for the one before | n / 32 blocks that do not wait for each other |
| `matches/2`, 1 KB of text | 9,116 cycles | 1,144 cycles |
| Cost | the shift tables are computed for every pattern | the space for the shift tables is reserved and not used; a call can count fewer reductions |

## How Boyer-Moore searches, and why it is slow here

Boyer-Moore puts the pattern against the text and compares from the end. If the last byte does not fit, it asks a
table: how far may the pattern move, given the byte that is there? If this byte does not occur in the pattern at all,
the pattern moves by its whole length. With a pattern of 100 bytes this skips 100 bytes of text at a time, and most of
the text is never read.

With a pattern of two bytes it skips at most two. And each step is expensive for a modern processor: it has to load a
byte of the text, then use this byte to load from one table and the position to load from the other, and only then it
knows where the next byte is. Each load waits for the one before. So a short pattern is a chain of waits, every one or
two bytes.

## Asking 32 positions at once

Skipping is not worth much if the skips are short. So let us give it up and look at every position, but at many of
them together.

Suppose we search for `\r\n\r\n`, the end of the headers in an HTTP request. A match must begin with `\r`, and three
bytes later there must be `\n`. For one position that is two comparisons. But a processor can compare 16 bytes with 16
other bytes in one instruction. So we take 32 bytes of the text, compare all of them with `\r`, take the 32 bytes that
begin three places further, compare all of them with `\n`, and combine the two results:

```
text                  o   s   t   :   a   \r  \n  A   :   b   \r  \n  \r  \n
first byte is \r                          x                   x       x
3 bytes on is \n                  x                   x       x
both                                                          x
```

Where both agree, there may be a match, and only there the bytes between the first and the last are compared. This is
known as the *first and last byte filter*, or generic SIMD search. Two bytes that must fit at a fixed distance are
rarely both there by chance, so most blocks need nothing but the filter, a few vector instructions.

Nothing in this loop waits. The place of the next block is known in advance, whatever this block contains.

### The edges

The last block ends at the last position where the pattern could begin, so it may overlap the block before it. If the
text has fewer than 32 positions, blocks of 8 are used, and with fewer than 8 positions they are looked at one by one.
After a match the search goes on behind it, still in the same block, so a text with many matches does not start anew
for each.

### Why `memchr` still comes first

Often the pattern is not in the text, and often its last byte is not either. For this question `memchr` of the C
library is the best tool, since it looks for one byte only. So Arinsal begins as OTP does, with `memchr` for the last
byte of the pattern. If it finds nothing, we are done. If it finds the byte, the blocks take over from there.

### Why only up to 32 bytes

A block always moves by 32 positions. Boyer-Moore moves by up to the length of the pattern. So when the pattern is
longer than a block, Boyer-Moore has the longer steps, and Arinsal uses it as OTP does.

## Several patterns

`binary:split(Text, [<<",">>, <<";">>])` searches for several patterns at once. Both runtimes use the algorithm of Aho
and Corasick. It builds a tree of all patterns, in which patterns with the same beginning share their first nodes.
Each node has a table with one place for each of the 256 values of the next byte, so the search does one step for each
byte of the text, however many patterns there are.

The search is good. The preparation is the expensive part, because a pattern list that was not compiled in advance is
compiled in every call. After the tree is built, each node gets the node to go on from when the next byte does not
fit. For this one has to visit the children of each node, and OTP finds them by reading all 256 places. But nearly all
nodes have one child or none. The eleven patterns in the table below make 15 nodes, and so 3,840 reads to find at most
15 children.

Arinsal notes the children of a node in a list when it adds them, and later follows the list. The finished tree, its
size and the search are those of OTP. This helps most when the text is short. It also helps `string:trim/1,2,3`,
`string:lexemes/2`, `string:take/3` and others, which compile their characters in every call.

## What a program can notice

Results, errors, `error_info` and the size of a compiled pattern are the same. The space for the shift tables of
Boyer-Moore stays in the compiled pattern although a short pattern does not use it, because
`process_info(Pid, binary)` shows the size.

A search can count fewer reductions. `memchr` counts as in OTP. A block counts a tenth of a reduction, and Boyer-Moore
counts the same for each of its steps, which are never longer than the pattern. So a call never counts more than in
OTP, and yields at most as often.

There is one surprise. If a search yields several times, `process_info(Pid, reductions)` shows only the first and the
last slice of it, in both runtimes. The slices end at other places here, so for such a call the number can be higher
than in OTP although less was used.

## Measurements

x86-64, one scheduler, processor cycles in user mode for each call, instructions in brackets, medians of rotated runs.

One pattern, over 1 KB of text. The middle column is Arinsal with Boyer-Moore for short patterns:

| Workload | OTP 29.1.1 | Boyer-Moore | Arinsal |
|---|---:|---:|---:|
| `binary:matches/2` | 9,116 (18,478) | 9,161 (14,248) | 1,144 (6,094) |
| `binary:replace/4`, global | 10,075 (21,874) | 9,910 (17,309) | 1,941 (9,288) |
| `binary:split/3`, global, a match every few bytes | 7,473 (33,704) | 6,513 (28,593) | 5,000 (24,328) |
| `binary:split/2` | 868 (4,186) | 588 (2,838) | 450 (2,137) |
| `binary:match/2`, no match | 901 (3,988) | 614 (2,763) | 405 (1,917) |

Several patterns, with the packaged build. The middle column is Arinsal reading all 256 edges:

| Workload | OTP 29.1.1 | All edges | Arinsal |
|---|---:|---:|---:|
| `binary:compile_pattern/1`, 2 patterns of one byte | 1,704 (6,657) | 1,585 (6,242) | 553 (1,820) |
| `binary:compile_pattern/1`, 11 patterns, 20 bytes | 7,216 (26,383) | 7,146 (26,091) | 1,863 (3,522) |
| `binary:compile_pattern/1`, 50 patterns of 6 bytes | 115,783 (396,172) | 118,938 (396,073) | 24,311 (26,209) |
| `binary:split/3`, 2 patterns, 21 bytes | 2,274 (9,002) | 2,075 (8,276) | 770 (3,334) |
| `string:lexemes/2`, 108 bytes | 13,328 (55,941) | 13,241 (56,975) | 11,730 (51,154) |
| `string:trim/1`, 100 characters | 18,539 (71,426) | 19,540 (74,926) | 13,940 (52,314) |

Where a match comes every few bytes, most of the time goes into building the result, so the search matters less there.

## Summary

- Boyer-Moore moves by at most the length of the pattern, so a short pattern makes many small steps, each waiting for
  the one before.
- For 2 to 32 bytes Arinsal compares 32 positions at once with the first and the last byte of the pattern, and looks
  closer only where both fit.
- `memchr` still comes first, and longer patterns and lists of patterns are searched as in OTP.
- The automaton for several patterns is built by following the children of a node and not by reading 256 edges.

## For those who change this code

- The filter is portable code. It compares eight bytes in a 64-bit word, and the compiler turns the loop over the four
  words of a block into SSE2 or NEON instructions. The comparison of the bytes in a word must not carry from one byte
  to the next.
- The search is chosen once, when a call begins, beside those for one byte, long patterns and several patterns.
- Each slice makes progress: at least one block is searched, and one unit of work is left for the result.

Tests: `crates/vm/src/natives/erl_bif_binary/short_needle.rs` compares with a plain search.
`binary_search_differential.rs` and `binary_find_differential.rs` in `crates/vm/tests/bifs` compare with OTP 29.1.1:
sizes around the blocks and around 32 bytes, scopes, bit offsets, overlapping matches, yields and reductions, and sets
of up to 12 patterns with common beginnings and patterns inside others.
