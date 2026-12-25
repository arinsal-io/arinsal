# Short ETS rows

A row is copied into the table when it is stored and copied out when it is looked up, so that tables and
processes share nothing that can change or be collected. A copy usually has to walk the row: pointers must lead to the new
place, and references to large binaries must be counted. OTP 29.1.1 does this walk (`copy_shallow_x`) for every row that is not
compressed.

Many rows consist of values that fit in a word: small integers, atoms, `[]`, local pids and local ports.
Such a row has no pointers, and its words are the complete copy. Arinsal notes this in one bit of the row
when the row is stored, and copies the row as one block of words. Every other row is copied as in OTP. A lookup that
[does not take the table lock](ets-lock-free-reads.md) does the same with atomic loads and stores, in vector
registers from three words on.

## What stays the same

Results, the memory in `ets:info/2`, the size of the copy on the heap, garbage collection, compressed tables
and the order of an `ordered_set` are those of OTP 29.1.1.

## Why

In `ets:lookup/2` on a `set` table with rows such as `{Key, Val}` (3 words), the walk takes about 78
instructions per lookup on x86-64, roughly 20 % of the total. When a row is stored, the test that a field
fits in a word also saves the call that would determine its size.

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
atomic exchange. A lookup reads first whether there is such a path. When there is none, the exchange has nothing to protect and is not made.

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
