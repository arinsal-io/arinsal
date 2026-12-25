# UTF-8 binaries to lists

`unicode:characters_to_list/1,2` of a UTF-8 binary goes over the bytes twice in OTP: the first walk
checks them and counts the characters, so that the list gets exactly the memory it needs, and the second
builds the list from the last character to the first.

Arinsal does both in one forward walk when the reductions left suffice for both of OTP's (up to
about 20,000 characters with a full slice). It first counts the bytes that start a character, eight
at a time and without looking at validity. No valid prefix has more characters than that, so it
reserves this many list cells, writes cell after cell while it checks the bytes, and gives back the
cells it did not use. ASCII is taken eight bytes at a time.

A longer binary may have to yield on the way. It is converted in two walks as in OTP, and so is the rest
after a yield.

## What stays identical

Results including the `incomplete` and `error` tuples with their accepted part and rest, and
reductions: the walk is charged twice. The cells of the list lie at ascending addresses, as OTP
builds them.

## Measured effect

x86-64, one scheduler, user cycles (instructions) per call, medians of rotated runs. "Before" is
the same runtime with two walks.

| Workload | erts | before | now |
|---|---:|---:|---:|
| `characters_to_list/1`, 100 characters | 1,035 (6,257) | 1,114 (6,223) | 821 (4,210) |

Tests: `crates/vm/tests/bifs/unicode_to_list_differential.rs` compares every kind of valid,
incomplete and invalid sequence at every offset around a block with OTP 29.1.1, and sizes on both
sides of the limit.
