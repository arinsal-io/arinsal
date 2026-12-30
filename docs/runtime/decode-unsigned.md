# Short binaries to integers

`binary:decode_unsigned(<<1,2,3,4,5,6,7>>)` reads a number from seven bytes. The obvious way is a loop: begin with
zero, and for each byte shift the number up and add the byte. OTP 29.1.1 does this for up to eight bytes, so seven
bytes take seven turns. Arinsal reads the same seven bytes with two loads and no loop.

The page is about `binary:decode_unsigned/1,2`.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Algorithm, up to 8 bytes | shift in one byte after the other | two loads that overlap |
| Work | one step for each byte | the same for every size |
| 7 bytes, packaged build | 160 instructions, 24.5 cycles | 149 instructions, 24.2 cycles |
| Cost | none | three cases by size; bits that do not begin at a byte boundary still need the loop |

The gain is small: it brings the function to the level of OTP, and mostly saves instructions.

## Two loads for every size

A processor can load four bytes at once, and turn them into a number in the right byte order. For exactly four or
eight bytes this is all we need. But what about seven? A load of eight bytes would read one byte that does not belong
to the binary, and that byte may be in memory we must not touch.

So we take the first four bytes and the last four. Together they cover all seven, and the byte in the middle is read
twice:

```
bytes        1  2  3  4  5  6  7
first load   1  2  3  4
last load             4  5  6  7

first load, shifted up by 3 bytes   01 02 03 04 00 00 00
last load                                    04 05 06 07
combined with "or"                  01 02 03 04 05 06 07
```

The byte in the middle does no harm: it lands on the same place in both, and `04 or 04` is `04`. The same two loads
work for every size from 4 to 8, and only the shift differs. Two loads of two bytes do the same for the sizes 2 and 3.
Nothing outside the binary is read.

Leading zero bytes are skipped before, as in OTP, so the size here is that of the number and not of the binary.

A binary that does not begin at a byte boundary, as `Bin` in `<<_:3, Bin:7/binary, _/bits>>`, is read byte by byte as
in OTP, and so are numbers of more than eight bytes.

## What a program can notice

Nothing. Results, exceptions and reductions are the same. The function works in the same way on x86-64 and arm64.

## Measurements

Ryzen 7 9700X (Zen 5), one core, processor cycles in user mode for each call of `binary:decode_unsigned/1` with seven
bytes, instructions in brackets, medians of five rotated runs. The middle column is Arinsal with the loop.

| Build | OTP 29.1.1 | Loop | Arinsal |
|---|---:|---:|---:|
| packaged | 24.5 (160) | 30.4 (189) | 24.2 (149) |
| plain release | 26.4 (160) | 30.2 (176) | 26.8 (149) |

The packaged build also gained from [the change of its profile](cold-paths.md).

## For those who change this code

Tests: `crates/vm/tests/bifs/binary_bif_edges_differential.rs` compares with OTP 29.1.1: every size from 1 to 9 bytes
with distinct bytes and with all bits set, both byte orders, leading and trailing zeros, binaries inside others,
binaries that begin in the middle of a byte, and the edge between small and large integers.
