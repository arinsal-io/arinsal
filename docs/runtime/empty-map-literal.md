# One empty map for everybody

Decode a message of 3,000 small records that each have an empty map for their options. The empty maps contain nothing,
and they are all equal. On OTP 29.1.1 they still take 9,000 words on the heap, are copied when the message is sent on,
and are moved by garbage collections for as long as they live.

A term of Erlang never changes, so equal terms can be one and the same object. This page is about the smallest use of
this fact: a single empty map for the whole node.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Empty map returned by a function | a new one each time, 3 words on the heap of the process | a pointer to one shared map (*flyweight*, or *interning* of a single value) |
| `#{}` written in a module | a literal of the module | the shared map |
| Empty map in a message | copied, unless it is a literal | the pointer is copied |
| Empty map in an ETS table | 3 words | the same |
| Memory | 3 words for each empty map | 24 bytes for the node |
| `maps:from_list([])` | 6.72 ns | 2.80 ns |
| Cost | | none in time; `erts_debug` can see that two empty maps are one |

## Why there are so many empty maps

An empty map consists of three words: a header, the number of keys, and a pointer to the tuple of its keys. The last
one is the empty tuple, and of this OTP already keeps only one for the whole node. It lies in the *global literal
area*, a piece of memory that is written when the node starts and never afterwards.

A `#{}` in the source of a module is cheap in OTP too. The compiler puts it among the literals of the module, and
every use of it is just a pointer. But most empty maps in a running system do not come from the source. They come from
`maps:from_list([])`, from `maps:remove/2` when the last key has gone, from `binary_to_term/1`. These functions build
their result like any other map, whether it has turned out empty or not.

Asking is cheap, because each of them knows the number of keys before it allocates. So in Arinsal the empty map lies
beside the empty tuple in the global literal area, and all of these functions return it. Nothing has to be allocated,
and no lock is needed to read it. A garbage collection leaves pointers to literals alone.

A more ambitious runtime could share other equal terms as well, which is called *hash consing*. But then each new term
has to be looked up in a table that all schedulers share. For the empty map the question "do we have this one
already?" is answered by its size.

## Nobody may write to it

Sharing is safe only as long as nobody changes the shared object. For Erlang programs this is given. But Arinsal has
an [in-place update of maps](maps-in-place-update.md), which writes into a map when nobody else can hold it. It can
never write here. A map outside the heap of the process is refused, and the empty map has no place for a value anyway.
The first key that is put into an empty map creates a new map on the heap of the process.

## Where three words are still needed

A pointer to the shared map does not work everywhere. ETS tables and `persistent_term` keep each term as one block
that they can copy and free as a whole, so they store the three words of an empty map. An empty map read from a table
therefore takes three words on the heap, as in OTP.

A `compressed` table needs special care. It stores a row in a form close to the external term format and builds the
row again when it is read. `ets:select/2`, `ets:match/2` and `ets:tab2list/1` build it as one block and then copy this
block word by word, so the three words have to be in it. If the decoder put its usual pointer there, it would lead out
of the block. The compressed row marks an empty map with a tag of its own, and the decoder writes the map out where it
finds this tag. The tag is as long as the ordinary one, so the table takes the same memory as on OTP. It exists only
inside compressed tables: `binary_to_term/1` does not accept it, and has nothing more to check.

## What a program can notice

Equality, the order of terms, `erlang:phash2/1`, the bytes of `term_to_binary/1`, the reductions of `binary_to_term/1`
and `erts_debug:flat_size/1`, which stays 3 for an empty map, are those of OTP. Three things differ.

- **Reductions of a send.** A send is charged for the words that it copies. A message with 3,000 empty maps copies
  9,000 words less, so it can take fewer reductions, and a process that sends many of them may be scheduled out less
  often.
- **Identity.** `erts_debug:same/2` finds that two empty maps are the same object, even if they come from different
  calls. `erts_debug:size/1` counts the map once if a term contains it several times. A term with small, large and
  empty maps that was decoded twice has 1,292 words on Arinsal and 1,295 on OTP.
- **Memory.** `process_info/2` can show less memory, because the shared map takes no words on the heap.

## Measurements

x86-64, one scheduler, seven rotated runs of 30,000,000 calls each. Times come from the monotonic clock of the
runtime, instructions from `perf stat`. Every result went through `map_size/1`, and a loop that returned an existing
map was subtracted. The values are medians, with minimum and maximum in brackets. "New map" is Arinsal without the
shared map.

| Operation | Runtime | ns per operation | Instructions per operation |
|---|---|---:|---:|
| `maps:from_list([])` | OTP | 6.72 [6.66 to 6.83] | 260.53 [260.48 to 261.08] |
| | Arinsal, new map | 4.72 [4.60 to 6.56] | 205.67 [204.95 to 206.35] |
| | Arinsal, shared map | 2.80 [2.73 to 6.68] | 152.27 [152.13 to 152.32] |
| remove the last key | OTP | 4.01 [3.93 to 4.08] | 194.20 [193.71 to 194.24] |
| | Arinsal, new map | 4.00 [3.86 to 4.62] | 200.74 [200.05 to 201.28] |
| | Arinsal, shared map | 1.58 [1.56 to 3.53] | 118.27 [118.22 to 118.30] |

## Summary

- All empty maps are equal and never change, so one object can stand for all of them.
- Functions that would build an empty map return this object. It takes 24 bytes for the whole node and nothing on the
  heap of a process.
- Tables still store and return the three words, because they copy their terms as blocks.
- A program can notice it only through reductions of large sends, through memory figures, and through `erts_debug`.

## For those who change this code: where the map may appear

The shared map is created together with the empty tuple, before any other code can ask for a term. An empty map among
the literals of a loaded module is this one too, and it stays when the module is purged.

Code that copies a block of words, or fills a block that must be complete in itself, may not contain a pointer to it.
The general copy routines keep only a pointer to the empty *tuple* as it is, so an empty map in such a block has to
consist of its three words, whose last one is that pointer.

`crates/vm/tests/gc/empty_map_literal.rs` compares results, sizes and identity with OTP for maps of several sizes.
`crates/vm/tests/ets/ets_shared_literals.rs` reads rows with shared terms from compressed tables in every way.
