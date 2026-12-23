# Large integers to decimal text

`integer_to_binary/1,2`, `integer_to_list/1,2` and printing convert an integer that does not fit
in a machine word by repeated division. OTP divides by a power of the base that fits in a word,
10^18 for base 10, and splits each remainder into digits by one division each. Then it copies the
text to its place.

For base 10 Arinsal

- divides by 10^19, and by multiplication with a precomputed reciprocal instead of a 128-bit
  division, for which arm64 has no instruction;
- splits a remainder into groups of eight digits and turns a group into text with a few
  multiplications on a 64-bit word that holds all eight;
- writes backwards from the end of the buffer, so nothing is moved afterwards.

Integers beyond the size where OTP divides and conquers are split as in OTP, and these steps
convert the parts. Other bases use the general digit loop.

`integer_to_binary/1,2` collects the text of up to 128 bytes on the stack instead of in allocated
memory.

`integer_to_binary/2` and `integer_to_list/2` with base 10 use the digit loop of the functions
without a base for integers that fit in a word. Its divisor is a constant, so a digit takes a
multiplication. The base given at run time took a division for each digit.

## What stays identical

The text, errors, reductions and the switch to a dirty scheduler for very large integers.

## Measured effect

x86-64, one scheduler, user cycles (instructions) per call, medians of rotated runs. "Before" is
the same runtime with OTP's loop.

| Workload | erts | before | now |
|---|---:|---:|---:|
| `integer_to_binary/1`, 200 bits | 1,982 (3,576) | 2,035 (3,750) | 863 (1,458) |
| `integer_to_binary/1`, small | 81 (378) | 58 (317) | 58 (317) |
| `integer_to_binary/2`, small, base 10 | 86 (390) | 86 (357) | 69 (327) |

Tests: `crates/arith/src/big/decimal.rs` and
`crates/vm/tests/bifs/integer_to_binary_differential.rs`, which compares values at the edges of
the chunks, of the words and of the divided sizes with OTP 29.1.1.
