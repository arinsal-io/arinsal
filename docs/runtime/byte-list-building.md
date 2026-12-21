# Building binaries from byte lists and iodata

`list_to_binary/1`, `iolist_to_binary/1` and `binary:list_to_bin/1` validate and size their
argument, allocate the result once, and fill it. OTP 29.1.1 always walks the argument twice:
`generic_iolist_size` validates and counts, then `generic_iolist_copy` rewinds to the start and
copies every byte and leaf. Arinsal keeps both passes, their reduction charges and their trap
points, and in the common case lets the first pass also supply the bytes.

## What differs from OTP

1. **Staged bytes during sizing.** A fresh unit-8 conversion (the first call of the BIF, not a
   continuation, not `list_to_bitstring/1`) passes a call-local 4 KiB uninitialized byte array
   to the sizing walk. While collection is active, the array holds exactly the output of the
   visited prefix: each byte head is stored, and each whole-byte leaf shorter than 32 bytes
   (one copy quantum, `ERTS_IOLIST_COPY_BITS_PER_YIELD_COUNT`) is copied into it. A longer leaf,
   a full array or a suspension ends collection for that conversion; the walk then only counts.
   An error discards the array before anything is allocated, so a late `badarg` never costs more
   than 4 KiB of wasted copying.
2. **One publication.** When sizing succeeds with the whole output staged, the result is
   allocated exactly as in OTP (heap binary up to 64 bytes, otherwise a refc binary). Let `V` be
   the visits of the sizing walk and `R` the reductions left after its charge. If `R > 0` and
   `V < 8R`, OTP's copy pass would revisit the same `V` nodes with `8R` yield counts, never stop
   early and never yield (staged leaves add no copy ticks). The staged bytes are then copied into
   the result once and the copy pass's own charge `ceil(V / 8)` is applied. Otherwise (equality,
   exhaustion, spill, large leaves) the ordinary validated copy pass runs from the original
   argument, including its out-of-credit yield.
3. **Byte runs.** In the staged sizing walk and in the copy pass, after a byte head whose next
   cell also has a byte head, the following byte-headed cells are consumed in a tight loop bounded
   once by the remaining visit credit (and, when sizing, the size overflow bound and the stage
   room). The cell that would exhaust the credit, overflow or fill the stage is left to the
   ordinary per-cell code, so every such boundary is taken exactly where OTP takes it.
   `iolist_size/1` and `iolist_to_iovec/1` keep the per-cell OTP loop.
4. **Short leaf copies.** Byte-aligned leaves shorter than 32 bytes are copied with at most two
   overlapping loads and stores per width instead of a variable-length `memcpy` call.

## What stays identical

Results (bytes, heap versus refc representation, the singleton-bitstring and binary-argument
identities), the first error and its class, reason, original MFA, arguments and `error_info`,
reductions charged for each pass, the points where the BIF yields, the trap continuation and its
magic-binary state, GC disabling across traps, `list_to_bitstring/1` bit packing and
`iolist_to_iovec/1` segmentation. The stage holds no terms, is never parked in a continuation
and never outlives the call; no pointer into it survives a return.

## Measured effect

x86-64, one scheduler, user instructions per output byte (per byte counted for `iolist_size`),
median of three rotated runs, identical result digest on every runtime. Go and Rust are the
native references for the same shapes (`bytes.Buffer`/`append`, `Vec<u8>::extend`).

| Workload | erts | Arinsal before | Arinsal | Go | Rust |
|---|---:|---:|---:|---:|---:|
| `list_to_binary/1`, flat 1 KiB | 39.75 | 37.37 | 16.46 | 8.82 | 9.13 |
| `iolist_to_binary/1`, nested 1 KiB | 73.77 | 68.84 | 40.68 | 47.16 | 30.44 |
| `iolist_size/1`, nested 1 KiB | 34.23 | 29.70 | 29.70 | 22.35 | 14.72 |
| `Enum.join/2`, 100 strings (692 B) | 63.37 | 60.35 | 48.89 | 11.91 | 6.12 |

smolquery `pg_wire` (Elixir SQL splitting), instructions per operation, three rotated runs:

| Case | erts | Arinsal before | Arinsal |
|---|---:|---:|---:|
| split big single statement | 677,418 | 608,791 | 536,197 |
| split multi-statement Query (3 stmts) | 31,685 | 30,360 | 28,453 |

Tests: `crates/vm/tests/bifs/iolist_byte_stage.rs` compares every case against OTP 29.1.1:
stage edges (0–4097 bytes, empty lists, singleton views, unaligned sub-binaries), spill and bulk
leaves (31–65 bytes and 3 MiB, as heads and improper tails, literal, writable and shared
sub-binaries), the first error after progress, the publication boundary `V` around `8R`
(reductions per call), traps with GC and process exit.
