# Flat copy-out for immediate-only ETS rows

Uncompressed ETS rows whose tuple fields are all immediates (small integers, atoms, `[]`, local
pids, local ports) carry a one-bit flag (`FLAT_IMMED_BIT`, bit 62 of `StoredTerm.meta`) set when
the row is stored or resized. On lookup and copy-out, Arinsal copies such a row with a single
contiguous word copy (`copy_nonoverlapping`) instead of calling the generic `copy_shallow_x`
relocation walker.

OTP 29.1.1 does not maintain this flag and calls `copy_shallow_x` for every uncompressed
`DbTerm` row on `ets:lookup/2` and other row copy-out paths.

## Why

In `ets:lookup/2` on a `set` table holding small flat tuples such as `{Key, Val}` (3 words),
profiling on x86-64 shows that `copy_shallow_x` accounts for roughly 20% of total instructions
(`~78` instructions per lookup). Because a flat-immediate tuple contains no boxed pointers, cons
cells, or off-heap binary references, every word in `DbTerm.tpl[0..arity]` is already
self-contained and needs no pointer relocation or off-heap list linking on either insert or
copy-out.

Similarly, during `ets:insert/2` (`store_term`), testing `element.is_immed()` before calling
`size_object` avoids generic term-sizing calls for immediate fields, and an all-immediate tuple
can be copied into the `DbTerm` block with a single word copy.

## How it works

1. **Header bit.** `StoredTerm.meta` packs the row's word count in its low 62 bits alongside
   OTP's `COMPRESSED_BIT` (bit 63) and `FLAT_IMMED_BIT` (bit 62). The two flags are mutually
   exclusive: compressed rows never set `FLAT_IMMED_BIT`.
2. **Insert and replace (`store_term`).** During the element sizing loop, Arinsal tracks whether
   every tuple field is an immediate (`element.is_immed()`). When all fields are immediates, the
   row is copied with one `copy_nonoverlapping`, `first_oh` is set to `0`, and `FLAT_IMMED_BIT`
   is set in `meta`. Otherwise `FLAT_IMMED_BIT` is clear and the standard `copy_ets_element_into`
   path runs.
3. **In-place updates (`update_element` / `update_counter` / `finalize_resize`).**
   - In-place immediate-over-immediate updates keep all fields immediate, so `FLAT_IMMED_BIT`
     remains valid.
   - Replacing an immediate with a non-immediate (or any resizing change) allocates a new row in
     `finalize_resize`, which sets `FLAT_IMMED_BIT` only if every field of the new row is
     immediate.
   - Self-contained non-immediate overwrites (floats, equal-size bignums) only apply when the
     existing field is non-immediate, so the row never had `FLAT_IMMED_BIT` set.
4. **Copy-out (`db_copy_object_from_ets`).** One routine selects by `is_flat_immed()`:
   - When set, copy `term_size_words()` words directly to `*hpp`, advance `*hpp`, and tag the
     copied tuple header.
   - Otherwise, decode compressed rows with `copy_from_comp` or copy uncompressed rows with
     `copy_shallow_x`, exactly as OTP 29.1.1.

## Observable differences

None at the Erlang semantic level. Every returned tuple, `ets:info/2` memory count, heap
allocation size, `copy_shallow_x` output for non-flat rows, compressed table behavior, and GC
behavior matches OTP 29.1.1. Only the CPU instruction count and latency of storing and copying
all-immediate ETS rows decrease.

## Measured effect

Measured on x86-64 (AMD Ryzen 7 9700X, `+S 1:1` pinned for `libbench`, `+S 8 +sbt db` for
`parity.erl` A/B; combined with the ordered-set key-class hoisting and `db_get` direct `Term`
return changes):

| Benchmark | ERTS 29.1.1 | Main | Patch | Patch / Main |
|---|---:|---:|---:|---:|
| `libbench ets_lookup_set_1000` (p50 ns / instr) | 20.76 ns / 439.4 | 18.26 ns / 384.8 | 17.23 ns / 314.2 | 0.944x ns / 0.817x instr |
| `libbench ets_lookup_oset_1000` (p50 ns / instr) | 40.97 ns / 545.6 | 41.45 ns / 537.2 | 40.03 ns / 377.6 | 0.966x ns / 0.703x instr |
| `parity ets_lookup_set` (median ns / instr) | 19.9 ns / 508.5 | 16.7 ns / 428.2 | 14.3 ns / 337.0 | 0.853x ns / 0.787x instr |
| `parity ets_lookup_oset` (median ns / instr) | 24.9 ns / 618.9 | 23.2 ns / 582.9 | 15.7 ns / 403.3 | 0.677x ns / 0.692x instr |
| `parity ets_lookup_named` (median ns / instr) | 19.5 ns / 511.4 | 16.6 ns / 436.9 | 14.0 ns / 345.6 | 0.843x ns / 0.791x instr |
| `parity ets_insert_set` (median ns / instr) | 23.4 ns / 655.5 | 19.5 ns / 554.3 | 16.8 ns / 414.2 | 0.858x ns / 0.747x instr |
