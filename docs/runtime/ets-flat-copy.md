# Short ETS rows: flat copies and the search around them

Uncompressed ETS rows whose tuple fields are all immediates (small integers, atoms, `[]`, local
pids, local ports) carry a one-bit flag (`FLAT_IMMED_BIT`, bit 62 of `StoredTerm.meta`) set when
the row is stored or resized. On lookup and copy-out, Arinsal copies such a row as one block of
words instead of walking it with the generic `copy_shallow_x`. A lookup that reads the table
[without its lock](ets-lock-free-reads.md) does the same with atomic loads and stores, in vector registers from
three words on.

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

1. **Header bit.** `StoredTerm.meta` packs the row's word count in its low 40 bits alongside
   OTP's `COMPRESSED_BIT` (bit 63), `FLAT_IMMED_BIT` (bit 62) and the version that
   [lookups without the table lock](ets-lock-free-reads.md) check. The two flags are mutually
   exclusive: compressed rows never set `FLAT_IMMED_BIT`.
2. **Insert and replace (`store_term`).** During the element sizing loop, Arinsal tracks whether
   every tuple field is an immediate (`element.is_immed()`). When all fields are immediates, the
   row is copied as one block of words, `first_oh` is set to `0`, and `FLAT_IMMED_BIT`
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

## The search around the copy

For rows this short the search weighs as much as the copy.

An `ordered_set` is a balanced tree. OTP compares the key with the key of each node on the way down
through a function that finds out the types of both each time. Arinsal looks at the type of the searched key once.
For a small integer it goes down in a loop that compares words and calls the general function only at nodes
whose key is no small integer. The tree also has a stack that remembers the path of the last traversal, guarded by an
atomic exchange. A lookup reads first whether there is such a path, and does without the exchange when there is none.

## Observable differences

None at the Erlang semantic level. Every returned tuple, `ets:info/2` memory count, heap
allocation size, `copy_shallow_x` output for non-flat rows, compressed table behavior, and GC
behavior matches OTP 29.1.1. Only the CPU instruction count and latency of storing and copying
all-immediate ETS rows decrease.

## Measured effect

x86-64 (AMD Ryzen 7 9700X), library benchmark (`docs/benchmarks/results.md`, one scheduler, 1000-row tables,
random keys), instructions per call. Both changes
on this page together.

| Call | OTP 29.1.1 | Arinsal before | Arinsal now |
|---|---:|---:|---:|
| `ets:lookup/2`, set | 436 | 385 | 321 |
| `ets:lookup/2`, ordered_set | 549 | 534 | 371 |
| `ets:insert/2`, set | 555 | 513 | 424 |
| `ets:insert/2`, ordered_set | 737 | 785 | 683 |
