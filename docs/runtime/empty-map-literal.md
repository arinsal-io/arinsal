# The empty map literal

Arinsal builds one empty flatmap during node initialization. Runtime constructors for zero-entry maps reuse it. Examples include `maps:from_list([])`, removing the last key, and decoding an empty map from the external term format.

OTP 29.1.1 shares the empty key tuple and builds a three-word flatmap for each of those operations. Arinsal follows the global empty tuple's initialization sequence for the map. It reserves three words, writes the flatmap header, zero entries, and the empty key tuple, then registers the boxed term in the global literal area. This adds 24 bytes of literal data per node. Constructors read the published term without taking a lock or allocating heap space.

The map uses the ordinary flatmap layout, so `erts_debug:flat_size(#{})` stays 3 and `term_to_binary/1` emits the same bytes. Message copying can keep the literal pointer. ETS and `persistent_term` use the ordinary three-word copy. The external term decoder also supplies the global reference when it reads a module's literals, so that reference stays valid after the module is purged.

The literal lives outside every process heap and holds no value slot, so an [in-place map update](maps-in-place-update.md) never writes it. Inserting the first entry into an empty map allocates a new flatmap on the process heap.

## Observable differences

- **Send and copy reductions.** Literal-aware copies reuse the empty map pointer. Local sends charge for the words they copy, so sends containing empty maps can take fewer reductions and show fewer schedule-ins in running traces. The ETF trap fixture copies 9,000 fewer words on the ordinary reply with 3,000 empty maps. Its ordinary, local and safe decode cases show 1, 2 and 1 schedule-ins on Arinsal and 2, 2 and 2 on OTP. Decode reductions agree for each case.
- **Physical identity and size.** `erts_debug:same/2` sees one empty map across independent ETF decodes. `erts_debug:size/1` counts the map once when it measures a term containing both results. For example, the fixture with empty maps, flatmaps and HAMTs reports 1,292 words on Arinsal and 1,295 on OTP for two independently decoded groups. Both report a flat size of 5,951 words.
- **Memory.** The node reserves three words once. Each runtime constructor can reuse those words and each literal-aware copy leaves them in place. Storage paths that copy literal contents, including ETS and `persistent_term`, retain their ordinary copy behavior.

Map values and ordinary BIF results follow OTP, including equality, term order, `phash2`, ETF encoding and decoding, and `erts_debug:flat_size/1`.

## Measured effect

The x86 benchmark used seven rotated runs of 30,000,000 iterations per operation, with `+S 1 +sbt db`. It consumed each result through `map_size/1` and subtracted a loop that returned an existing map. The timers used `monotonic_time(nanosecond)` and the instruction totals came from `perf stat -e instructions:u`. Values are medians with minimum and maximum in brackets.

| Operation | Runtime | ns per operation | Instructions per operation |
|---|---|---:|---:|
| `maps:from_list([])` | erts 29.1.1 | 6.72 [6.66-6.83] | 260.53 [260.48-261.08] |
| | Arinsal, a new map each time | 4.72 [4.60-6.56] | 205.67 [204.95-206.35] |
| | Arinsal, empty map literal | 2.80 [2.73-6.68] | 152.27 [152.13-152.32] |
| Remove the last entry | erts 29.1.1 | 4.01 [3.93-4.08] | 194.20 [193.71-194.24] |
| | Arinsal, a new map each time | 4.00 [3.86-4.62] | 200.74 [200.05-201.28] |
| | Arinsal, empty map literal | 1.58 [1.56-3.53] | 118.27 [118.22-118.30] |
