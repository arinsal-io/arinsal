# The empty map literal

All empty maps are the same value, and a term never changes. So one empty map in memory can serve everybody. Arinsal builds it when the node starts, and functions that return an empty map return this one, for example `maps:from_list([])`, removing the last key, and decoding an empty map from the external term format.

OTP 29.1.1 does this for the empty tuple. An empty map it builds anew each time: three words on the heap, of which the key tuple is shared. In Arinsal the shared map lies in the global literal area, where OTP keeps the empty tuple. This adds 24 bytes of literal data per node. It is read without a lock and takes no space on the heap of a process.

The map uses the ordinary flatmap layout, so `erts_debug:flat_size(#{})` stays 3 and `term_to_binary/1` emits the same bytes. Message copying can keep the literal pointer. ETS and `persistent_term` store a copy of the three words. An empty map among the literals of a module is this one too, and it stays when the module is purged.

The shared map can never be written: it lies outside every process heap and has no place for a value, so an [in-place map update](maps-in-place-update.md) leaves it alone. Inserting the first entry into an empty map allocates a new flatmap on the process heap.

## Observable differences

- **Send and copy reductions.** A message with an empty map holds a pointer to the shared one. A send is charged for the words it copies, so a message with many empty maps can take fewer reductions, and a process that sends it may be scheduled out less often. A message with 3,000 empty maps copies 9,000 words less. The reductions of `binary_to_term/1` are the same.
- **Physical identity and size.** `erts_debug:same/2` finds that two empty maps are one term, also when they come from different calls. `erts_debug:size/1` counts the map once when it measures a term containing both results. For example, a term with small, large and empty maps that was decoded twice has 1,292 words on Arinsal and 1,295 on OTP. Its flat size is 5,951 words on both.
- **Memory.** An empty map takes no words on the heap of a process, so `process_info/2` can show less memory.

Everything else is as in OTP: equality, term order, `phash2`, ETF encoding and decoding, and `erts_debug:flat_size/1`.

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
