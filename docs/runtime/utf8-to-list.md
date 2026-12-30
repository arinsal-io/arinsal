# UTF-8 binaries to lists

`unicode:characters_to_list(<<"héllo"/utf8>>)` gets six bytes and returns five characters. How many characters there
are depends on what the bytes are, and before we know the number, we do not know how much memory the list needs. OTP
29.1.1 therefore reads the bytes twice. For 100 characters Arinsal reads them once and executes 4,210 instructions
instead of 6,257.

The page is about `unicode:characters_to_list/1,2` when its argument is a UTF-8 binary.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Algorithm | two walks: validate and count, then build the list backwards | one walk that validates and builds, after a count of the possible characters |
| Memory for the list | exactly the cells it needs | an upper bound; the unused cells are given back at once |
| Order in memory | the last character has the lowest address | the first character has the lowest address |
| Work for n bytes | n steps, twice | n / 8 steps to count, then n steps, with eight ASCII bytes checked at once |
| 100 characters | 1,035 cycles | 821 cycles |
| Cost | the second walk | invalid input can reserve more cells than it needs, for a moment |

## Two walks, and what the second one is for

The first walk of OTP goes over the bytes from the start, checks that each character is encoded correctly, and counts.
Then the list gets exactly as many cells as there are characters, and the second walk builds it from the last
character to the first. This is simple and wastes no memory. If the binary is broken in the middle, OTP knows where
before it has built anything.

But the second walk decodes every character again, although the first one has just looked at the same bytes. We could
build the list in the first walk, if we only knew how many cells to reserve.

## A count that may be too high

We do not need the exact number. It is enough to know that there cannot be more characters than we reserve, because
cells at the end that were not used can be given back.

Such a bound is easy to get from UTF-8. Every byte that continues a character begins with the bits `10`, and every
other byte starts one. So the number of characters is at most the number of bytes that do not begin with `10`:

```
bytes     68   c3   a9   6c   6c   6f
          h    é ------  l    l    o
starts    1    1    -    1    1    1        5 cells
```

This can be counted without asking whether the text is valid, eight bytes at a time in one 64-bit word (the technique
is called *SWAR*, SIMD within a register). In valid text the bound is exact. In broken text it can only be too high,
because no correct part of it has more characters than starting bytes.

Then Arinsal reserves that many cells and goes over the bytes once. It checks a character, writes its cell, and goes
on. Where eight bytes in a row are ASCII, one comparison checks all of them. At the end, or at the first error, the
cells that were not used are given back to the heap.

## Long binaries

A long binary cannot be converted in one time slice, and the count itself does not yield. So the single walk is used
only if the process has enough reductions left for both walks of OTP. With a full slice that is up to 20,000
characters. A longer binary is converted in two walks as in OTP, which can stop and go on in both of them.

## What a program can notice

Results are the same, also the `incomplete` and `error` tuples with the accepted part and the rest. The reductions are
the same too: the single walk counts as two.

## Measurements

x86-64, one scheduler, processor cycles in user mode for each call, instructions in brackets, medians of rotated runs.
The middle column is Arinsal with two walks.

| Workload | OTP 29.1.1 | Two walks | Arinsal |
|---|---:|---:|---:|
| `characters_to_list/1`, 100 characters | 1,035 (6,257) | 1,114 (6,223) | 821 (4,210) |

## Summary

- OTP reads the bytes twice because the size of the list is not known before.
- The number of bytes that start a character is an upper bound for the size, and it is cheap to count.
- With this bound, one walk can check and build. Unused cells are given back.
- Binaries that may need more than one time slice are converted as in OTP.

## For those who change this code

The count must never be lower than the number of characters the walk accepts, since the cells are written without a
further check. A byte that is invalid, such as `ff`, counts as a start, which keeps the bound safe.

Tests: `crates/vm/tests/bifs/unicode_to_list_differential.rs` compares every kind of valid, incomplete and invalid
sequence at every offset around a block with OTP 29.1.1, and sizes on both sides of the limit.
