# Term comparison

Take a map with eight keys of the form `{b_var, 1}`, `{b_var, 2}` and so on, as the Erlang compiler uses them for its
variables, and ask it for a key that is not there. A map of this size is searched from one end to the other, so the
key is compared with all eight. OTP 29.1.1 executes 811 instructions for this search, about 100 for each key. Yet each
of the eight comparisons is decided by a single word, the number in the tuple.

The same comparison stands behind `=:=`, behind a pattern with a bound variable, behind `lists:member/2` and behind
every `receive` that waits for a certain reference. This page explains what these 100 instructions are for, when they
can be saved, and why a search for one key among several can save even more.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Equality `=:=` | iterative depth-first traversal of both terms with an explicit work stack | the same traversal; the stack is set up only when elements are left at two levels at once |
| Term order `<`, `==` | the same with another function | the same, with the same change |
| Remaining elements of a level | pushed on the stack: 2 or 3 words | kept in three registers for one level |
| Key in a small map, n ≤ 32 | linear search, O(n), a call of the equality function for each key | linear search, O(n), a comparison of 1 to 4 words for each key, the function only for a candidate |
| Work stack | 16 words in the frame, then allocated memory | the same |
| Key not found among 8 keys `{b_var, N}`, instructions | 811 | 229 |
| `{x, 3} < {x, 4}`, instructions | 223 | 139 |
| Cost | | 2 to 4 instructions more to update a small map under an atom or a small integer |

## A comparison is a walk

Two terms that are the same word are the same term, and generated code asks this first. If the words differ and both
are *immediate* (atoms, small integers, `[]`, local pids and ports), the terms are different, because such a value has
only one representation. In all other cases the runtime has to look into memory.

The terms may be nested to any depth, so a recursive function would be a danger: a term nested 100,000 deep would need
100,000 frames on the stack of the operating system. OTP therefore uses a loop and keeps a *work stack* of its own.
Consider the comparison

```
 {1, {a, 3}, z}  =:=  {1, {a, 4}, z}
```

The loop runs over the elements of both tuples until two words differ, here at the second element. It pushes what
follows, the two `z`, on the work stack, and continues with `{a, 3}` and `{a, 4}`. There it finds `3` and `4`, which
decides. Had the inner tuples been equal, it would have taken the rest from the stack and gone on.

This is a sound algorithm for every term. Its cost is not in the loop but around it. The function must reserve the
work stack, save the registers that it is going to use, and give everything back on each of its exits. All this comes
before the first element is looked at, and it comes in every call. But the terms that programs compare are mostly
small. They differ in their first or last element, or they are references, which have no elements at all.

## Begin without a stack

When is the work stack needed? It remembers where to go on when a nested pair turns out to be equal. So long as we are
at one level, there is nothing to remember. And if the two elements that differ are the *last* ones of their tuples,
nothing follows them, so they simply take the place of the terms we have compared so far.

Even a single unfinished level can do without memory. The rest of two arrays of equal length is described by three
numbers:

```
 {1, {a, 3}, z}        1   {a,3}   z  │ end of the left array
 {1, {a, 4}, z}        1   {a,4}   z  │ end of the right array
                             ▲
                      index, counted from the end: -2
```

The index is negative and counts up to zero, so that one register serves both arrays and the end of the loop. Three
registers are available without saving anything.

Arinsal's comparison therefore begins as a *leaf function*, a function that calls no other and has no stack frame. It
scans for the first two elements that are not the same word. If one of them is immediate, the terms are different. If
elements follow, it keeps the rest in the three registers and looks into the two. Only when it finds unfinished
elements at a second level does it need a place for the first one, and only then it jumps to a second function with
the work stack of OTP. That function starts at the position that was reached, so nothing is compared twice. It has the
three registers as well, and pushes a level only when another one is opened below it.

Our example never gets there. While `3` is compared with `4`, the `z` waits in registers, and the inner tuples have
nothing left behind these numbers.

Numbers, bitstrings, references, and pids and ports of other nodes contain no other terms, and are decided where they
are met. For two binaries on the heap the comparison begins with the last word, because strings of the same length
often begin alike.

## The order of terms

`<`, `==`, `lists:sort/1` and `ordered_set` tables need more than equal or different. The function behind them has the
same form, in OTP and here, so the same change applies. The first pair of elements that differ determines the order,
and if both are small integers or both are atoms, the result is returned at once.

Maps, records and funs always go to the version with the work stack, because their order depends on more than one list
of elements. For two small maps with the same keys only the values are compared. And when the question is just `==`,
it does not matter which of two different keys is the smaller one, so the order of atom keys is not computed.

## A loop for each shape of key

Now back to the search in the map. Without the stack each of the eight comparisons is cheaper, but the search still
begins from zero for each key: read the tag, read the header, find out that it is a tuple, load the arity, scan.

A search, however, has one side that never changes. The same key is compared with one candidate after the other, so
everything about the key can be found out once, before the loop. And the keys of one map usually look alike, as ours
do. The key we look for then already tells which words of the others matter. For `{b_var, 17}` these are three: the
header that says "tuple of two elements", the atom and the number. If the three words of a candidate are the same, the
key is found, and otherwise it is another one.

There is one such loop for each shape of key:

| Key | Words that are compared | Equal words prove an equal key |
|---|---|---|
| tuple | the header with the arity, and up to three immediate elements at the beginning | if there are no other elements |
| list | the head, and the tail if both are immediate | if both are immediate |
| float | the header and the value | yes |
| large integer | the header with sign and length, and up to three digits | up to two digits |
| bitstring on the heap | the size in bits and the first 128 bits | up to 128 bits |
| reference of this node | the header and the numbers | yes |
| fun | the header with arity and size of the environment, and the entry of the fun | if the environment is empty |
| pid or port of another node | the header, the node and the identifier | yes |

The header is compared first, and the other words from the last to the first, because keys of one shape begin alike:
with `{b_var, N}` the number decides, not the atom. When the words are equal but do not cover the whole key, as with
`{b_var, {a, N}}`, the general function decides about this candidate.

Different words do not always prove that keys are different, and this is where such a search could easily become
wrong. The same bytes can be a small binary on the heap, a part of a larger binary, or a reference to a binary outside
the heap, and the three have different headers. A reference that stands for a resource, such as an ETS table
identifier, keeps its numbers in another place than an ordinary one. In these cases, too, the general function is
asked.

A map with a single key is not searched at all, since the general function is called directly. The same happens for
tuples and lists that do not begin with an immediate element, because there is no word to look for.

The search serves every operation that looks for a key in a small map: `map_get/2`, `maps:get/2,3`, `maps:find/2`,
`is_map_key/2`, `maps:take/2`, `maps:remove/2`, map patterns, and the updates `maps:put/3`, `maps:update/3`,
`M#{K => V}` and `M#{K := V}`. Keys that are immediate do not need it. They are compared as words, see [Finding a key
in a map](map-lookup.md).

## What it costs

The search for the other keys moved out of the function that updates a small map, and with this the compiler
distributes the registers of that function differently. An update under an atom or a small integer therefore executes
2 to 4 instructions more:

| Operation, map of 8 keys | OTP | Without | With |
|---|---:|---:|---:|
| `maps:put/3`, an integer key that is present | 312 | 262 | 264 |
| `M#{K := V}`, an atom key | 993 | 809 | 813 |
| `M#{K => V}`, a new atom key | 1,741 | 1,582 | 1,586 |

Some comparisons in which no tuple or list decides became faster and are still above OTP:

| `<` of two | OTP | Without | With |
|---|---:|---:|---:|
| small maps whose values are pairs | 736 | 1,193 | 1,040 |
| small maps with binary keys | 655 | 1,002 | 794 |
| small maps that differ in a key | 444 | 786 | 637 |
| funs with an environment | 249 | 383 | 372 |
| external funs | 280 | 415 | 390 |
| references of another node | 203 | 698 | 363 |
| pids of another node | 202 | 453 | 228 |

## A key that OTP does not find

A container that hashes its keys relies on a condition: two identical terms must have the same hash. Otherwise the
search begins at a wrong place, and the key is not found although it is there.

References break this condition in OTP 29.1.1. A reference of another node carries up to five numbers, and `=:=`
regards missing numbers as zeros, so the reference with the numbers `7, 8` and the one with `7, 8, 0` are the same
term. The function behind `erlang:phash2/1` respects this. The internal hash of the containers does not: it mixes in
all numbers that are there, and their count. If the first reference is a key of an ETS table of type `set`, of
`persistent_term` or of a map with more than 32 keys, a search with the second one fails. A small map and an
`ordered_set` table use no hash and find it.

Arinsal leaves the zeros at the end out of the internal hash, so both forms lead to the same place. This hash never
leaves the node. `erlang:phash/2`, `erlang:phash2/1,2` and the external format are those of OTP.

## What a program can notice

Apart from the keys of the last section only the time. The result is the same for every pair of terms: `1 =:= 1.0` is false and `1 == 1.0` is true, and
`0.0 =:= -0.0` is false. The order of terms, of the keys of a small map, of sorted lists and of `ordered_set` tables
is that of OTP. A comparison is charged no reductions, calls no Erlang code and produces no trace event, in OTP or
here.

## Measurements

AMD Ryzen 7 9700X (Zen 5), one scheduler, release build without profile-guided optimization. The numbers are user-mode
instructions per operation, without the loop around it, medians of three starts. "Without" is Arinsal before this
change. The two terms of a comparison share no object on the heap.

| Comparison | OTP | Without | With |
|---|---:|---:|---:|
| `{x, 3} =:= {x, 3}` | 133 | 140 | 114 |
| `{x, 3} =:= {x, 4}` | 131 | 143 | 120 |
| two equal references | 148 | 143 | 122 |
| two equal funs with an environment | 184 | 207 | 156 |
| two equal pids of another node | 122 | 140 | 120 |
| two equal strings of 50 characters | 793 | 699 | 626 |
| two equal lists of 20 pairs | 1,610 | 2,162 | 1,493 |
| two equal small maps with two pairs as values | 340 | 294 | 254 |
| two equal maps of 100 keys | 8,014 | 11,118 | 6,442 |
| `{x, 3} < {x, 4}` | 223 | 247 | 139 |
| `{1, {a, 3}, z} < {1, {a, 4}, z}` | 311 | 358 | 192 |
| `[1, 2, 3, 4, 5] < [1, 2, 3, 4, 6]` | 260 | 366 | 167 |
| `lists:member/2`, 20 pairs, the 18th | 1,660 | 2,296 | 1,497 |
| `lists:sort/1`, 100 pairs | 128,165 | 141,431 | 73,898 |

The search for a key in a small map:

| Keys of the map | OTP | Without | With |
|---|---:|---:|---:|
| one key `{x, 1}` | 158 | 197 | 147 |
| 8 keys `{b_var, N}`, the sixth | 613 | 687 | 205 |
| 8 keys `{b_var, N}`, not found | 811 | 890 | 229 |
| 8 keys `{b_var, {a, N}}` | 895 | 1,202 | 843 |
| 8 references | 648 | 631 | 252 |
| 6 funs `fun lists:F/A` | 375 | 504 | 173 |
| 8 floats | 500 | 550 | 189 |
| 8 integers of 71 bits | 605 | 679 | 205 |
| 8 binaries of 4 bytes | 831 | 779 | 252 |
| 8 binaries of 14 bytes that differ in the last | 831 | 827 | 253 |
| 30 binaries of 6 bytes, the 25th | 3,263 | 2,907 | 575 |
| 8 strings of 4 characters | 759 | 856 | 666 |
| 8 atoms | 59 | 58 | 58 |
| an update `M#{K => V}`, 8 keys `{b_var, N}` | 1,569 | 1,366 | 1,021 |

The last row builds a map, and such rows vary by a few percent from one start to the next. The row with the 8 atoms
shows a search that was already a comparison of words before. The strings and the keys `{b_var, {a, N}}` gain least,
because their first words do not decide.

## Summary

- Comparing two terms is a walk that needs a work stack for nested terms. Most comparisons end before anything has to
  be put on it.
- Arinsal begins without the stack and keeps the unfinished elements of one level in three registers. The stack is set
  up when a second level is unfinished.
- A search in a small map compares one key with many. What must be known about the key is found out once, and most
  candidates are then ruled out by one to four words.
- Equal words prove an equal key only for some shapes, and different words prove a different key only within one
  representation. In all other cases the general function decides.
- Updates of small maps under atoms and small integers take 2 to 4 instructions more.

## For those who change this code: rules of equality, memory, tests

The equality of terms and the search of a small map are in `crates/term/src/eq.rs`. The order is in
`crates/term/src/cmp.rs`, with maps, records and funs in `cmp/stack.rs` and numbers in `cmp/number.rs`. Generated code
for x86-64 and arm64 calls them at the places where that of OTP calls `eq` and `erts_cmp_compound`.

These rules of OTP are easy to break:

- **Funs** are identical if they have the same entry (module, index, arity and MD5 of the module) and identical
  environments. Two local funs are compared by the address of this entry, two external funs by that of their export
  entry. In the term order, two funs of different builds of a module with the same index and old unique number are
  equal, although they are not identical.
- **References** with fewer numbers are identical to longer ones that end in zeros. Every hash of a
  reference has to leave these zeros out. The references of the own node need no care, because they are shortened
  when they are decoded.
- **Keys of maps** are compared exactly, so `1` and `1.0` are different keys, whatever the comparison around them. In
  OTP, two small maps inside a term that differ in a key leave the exact comparison switched on for what follows.
  Results depend on it, so it is kept.
- **The header of a binary on the heap is not compared**, only its size. A BIF that builds a binary and then cuts it
  to the bytes it has written keeps the header of the longer object, in OTP and here. Examples are
  `unicode:characters_to_binary/1` before an invalid code point and `term_to_binary/2` with `compressed`.

The header of an object is read before any other word of it, and only words that this header guarantees are read. Of a
bitstring only the words that its size guarantees are read. The order keeps its two flags, exact and equality only, in
the lower bits of the negative index, so that no further register is needed. The work stack grows in memory from the
allocator as in OTP and is freed on every return.

Tests, all of them against OTP except the last one:

- `crates/vm/tests/misc/term_relation_matrix_differential.rs`: every ordered pair of a catalogue of terms of every
  kind, each present as several separate objects, among them binaries cut in place. The pairs are compared by
  themselves and inside containers, through every user of the relation: operators, guards, patterns, BIFs, small and
  large maps, tables, match specifications, `persistent_term`, lists and `receive`.
- `term_identity_random_differential.rs`, beside it: pairs of terms that are equal and share nothing, or differ in one
  known place.
- `term_equality_random_differential.rs`: random terms, and maps with keys of many shapes.
- `term_order_random_differential.rs`: the order of random maps, records of several definitions, funs of several
  modules and builds, and references and identifiers of other nodes.
- `map_form_limit_differential.rs`: maps of 29 to 36 keys, made in different ways, are small up to 32 keys and large
  above, and have the order of OTP.
- `selective_receive_random_differential.rs`: random selective receives.
- `crates/maps/tests/objects_at_page_edge.rs`: terms of every kind that end at the boundary of an unmapped page, among
  them bitstrings whose header is that of a longer object.
- `crates/vm/tests/term/magic_ref_identity.rs`: an ordinary reference and one that stands for a resource, with the
  same numbers.
