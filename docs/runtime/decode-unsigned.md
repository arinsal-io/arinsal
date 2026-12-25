# Short binaries to integers

`binary:decode_unsigned/1,2` turns the bytes of a binary into an integer. For up to eight bytes OTP 29.1.1 starts with zero and shifts in one byte after the other, so a seven-byte value takes seven turns of a loop.

Arinsal reads such a value with two loads that overlap in the middle. For seven bytes these are bytes 1 to 4 and bytes 4 to 7: the first load is shifted to its place, and the overlapping byte is the same in both. Two loads of four bytes cover the sizes 4 to 8, two loads of two bytes the sizes 2 and 3. Nothing outside the binary is read.

A binary that does not start at a byte boundary, as in `<<_:3, Bin:7/binary, _/bits>>`, goes byte by byte as in OTP, and so do values longer than eight bytes.

Results, exceptions and reductions are the same. The function works in the same way on x86-64 and arm64.

## Measured effect

Ryzen 7 9700X (Zen 5), one core, user-space cycles (instructions) per call of `binary:decode_unsigned/1` with seven bytes, medians of five rotated runs.

| Build | erts 29.1.1 | Before | After |
|---|---:|---:|---:|
| packaged | 24.5 (160) | 30.4 (189) | 24.2 (149) |
| plain release | 26.4 (160) | 30.2 (176) | 26.8 (149) |

The packaged build also gained from [the change of its profile](cold-paths.md).
