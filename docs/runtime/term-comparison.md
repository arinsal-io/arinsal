# Term comparison

`=:=` gives one answer for two terms wherever it is evaluated: in a comparison, in a pattern with a bound variable, in the key lookup of a map or a table, in the patterns of a `receive`. Terms can be nested to any depth. OTP implements the relation in one function, `eq`, an iterative traversal of both terms with an explicit work stack. Most calls are decided before anything has to be pushed. Arinsal decides those without a stack frame and continues with OTP's traversal for the rest.

## What OTP does

Generated code calls `eq` when two terms are not the same word and at least one of them is not an immediate term (an atom, a small integer, `[]`, a local pid or port). `eq` then:

1. Sets up the work stack and saves the callee-saved registers it uses.
2. Dispatches on the tag of both terms. Two numbers, two bitstrings or two references are decided there.
3. For tuples, lists, maps, records and funs, scans the elements until two of them are not the same word.
4. Pushes the remaining elements and continues with these two.
5. Pops the next elements when a subterm is equal. The terms are equal when the stack is empty.

The stack is needed only when two elements are boxed terms or lists that could be equal and other elements follow them. Compilers, Dialyzer and servers mostly compare terms such as `{b_var, 17}`, `{x, 3}` or a reference: they differ in their first or last element, or have no elements.

`<`, `==`, `lists:sort/1` and `ordered_set` tables need the order of two terms. `erts_cmp_compound` computes it with a traversal of the same form.

## Deciding without a stack frame

`eq` starts as a leaf function: no stack frame, no work stack, no saved registers. It scans for the first two elements that are not the same word:

| The two elements | Continuation |
|---|---|
| one is immediate | the terms are different |
| they are the last elements | they replace the two terms, and the scan continues in them |
| other elements follow | tail call into the traversal with the work stack |

Numbers, bitstrings, references, and pids and ports of other nodes have no elements and are decided where they are met. Nothing is compared twice, because the traversal starts with the two elements that were found.

In the traversal the remaining elements of the current pair of arrays stay in registers. They are pushed only if the two subterms under comparison have unequal element words of their own.

## Linear search of a small map: a loop for each shape of key

A map of up to 32 keys (a flatmap) is searched linearly. OTP calls `eq` for each key. The keys of one map usually have the same shape, so the key that is looked up determines which words of the others have to be compared. `key_position` in `crates/term/src/eq.rs` reads these words of the key once and compares them with the same words of each candidate, in a loop of its own for each shape:

| Key | Words that are compared |
|---|---|
| tuple | the header (arity) and the leading immediate elements, up to three |
| list | the head, and the tail if both are immediate |
| float, bignum | the header (sign and number of digits) and the value, or up to three digits |
| bitstring on the heap | the size in bits and the first 128 bits |
| reference | the header and its reference numbers |
| fun | the header (kind, arity, size of the environment) and the fun entry or export entry |
| pid or port of another node | the header, the node entry and the identifier |

If these words differ, the keys differ. If they are equal and the key consists of nothing else, as `{x, 3}` or a binary of up to 16 bytes does, the key is found. In all other cases `eq` decides. It also decides when different words prove nothing:

- an equal bitstring can be a sub-binary or a reference-counted binary, which has another header;
- a magic reference (an ETS table identifier, a NIF resource, `atomics`, `counters`) has the same header as an ordinary one and stores its numbers in its magic binary.

A map with one key calls `eq` directly, and so does a tuple or a list whose first element is not immediate.

The header of a bitstring on the heap is not compared. A binary that a BIF builds and then cuts to the bytes it has written (`unicode:characters_to_binary/1` before an invalid code point, `term_to_binary/2` with `compressed`) keeps the header of the longer object, in OTP and here. Only the size tells where its bits end, and two equal binaries can have different headers.

This applies to `map_get/2`, `maps:get/2,3`, `maps:find/2`, `is_map_key/2`, map patterns, `maps:take/2`, `maps:remove/2` and the updates of a flatmap (`maps:put/3`, `maps:update/3`, `M#{K => V}`, `M#{K := V}`).

## The order of terms

`erts_cmp_compound` has the same form as `eq`, for lists as well as tuples. The first pair of different elements determines the order. If both are small integers, or both are atoms, the result is returned at once. Floats, bitstrings and terms of different kinds are decided without the work stack; tuples and lists are scanned in turn. The traversal with the work stack starts when elements remain at two levels, or in maps, records and funs. Two small maps that have the same keys are compared by their values only; for `==` and `/=` the order of atom keys is not computed.

## What stays the same

- The result for every pair of terms: `1 =:= 1.0` is false and `1 == 1.0` is true, `0.0 =:= -0.0` is false.
- Funs are identical if they have the same fun entry (module, index, arity and MD5 of the module) and identical environments. References with fewer numbers are identical to longer ones that end in zeros.
- The hashes: identical terms have equal hashes wherever they have in OTP. OTP 29.1.1 hashes all numbers of a reference of another node, so two such references that differ only in trailing zeros are identical and have different hashes; a container that hashes its keys (a map of more than 32 keys, a `set` table, `persistent_term`) treats them as it does in OTP.
- The order of terms, of the keys of a flatmap, of sorted lists and of `ordered_set` tables. As in OTP, two funs of different builds of a module with the same index and old unique number are equal in the term order and not identical.
- Reductions: a comparison is charged none, as in OTP.

## What a user can notice

Only the time. A comparison generates no trace event, in OTP or here, and calls no Erlang code. The update of a small map under an atom or a small integer executes 2 to 4 more instructions than before, see [below](#what-costs-more).

## Internals

- `eq`, its traversal and the search of a small map are in `crates/term/src/eq.rs`. The term order is in `crates/term/src/cmp.rs`, with maps, records and funs in `cmp/stack.rs` and numbers in `cmp/number.rs`. The x86-64 and arm64 code generators call them at the same places as BeamAsm calls `eq` and `erts_cmp_compound`.
- `eq` tail-calls the traversal with the two elements, the end pointers of both arrays and one index in registers. The index is negative and counts up to zero, so three registers describe the rest of two arrays. The order keeps its two flags (exact, equality only) in the lower bits of that index.
- The work stack has 16 words in the stack frame and grows in memory from the allocator, as `DECLARE_WSTACK` does in OTP; it is freed on every return. Terms nested 100,000 deep are compared like others.
- The header of a boxed term is read before any other word of it, and only words that this header guarantees are read. Of a bitstring on the heap only the words that its size guarantees are read.
- Two local funs are compared by the address of their fun entry, two external funs by the address of their export entry, as in OTP.
- The keys of two maps are compared exactly (`1` and `1.0` are different keys), whatever the comparison around them. In OTP, two small maps inside a value that differ in a key leave the exact comparison switched on for what follows. Results depend on it, so it is kept.

## Measured effect

Ryzen 7 9700X (Zen 5), one scheduler, release build without profile-guided optimization. The numbers are user-mode instructions per operation, without the loop around it, medians of three starts. "Before" is the runtime without this change. The two terms of a comparison share no heap object.

Single comparisons:

| Operation | OTP 29.1.1 | Before | After |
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

| Operation | OTP 29.1.1 | Before | After |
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
| 8 binaries of 14 bytes, unlike in the last | 831 | 827 | 253 |
| 30 binaries of 6 bytes, the 25th | 3,263 | 2,907 | 575 |
| 8 strings of 4 characters | 759 | 856 | 666 |
| 8 atoms | 59 | 58 | 58 |
| `M#{K => V}`, 8 keys `{b_var, N}` | 1,569 | 1,366 | 1,021 |

The last row builds a map, and such rows vary by a few percent from one start to the next.

### What costs more

The update of a small map under an atom or a small integer executes 2 to 4 more instructions per call:

| Operation, map of 8 keys | OTP 29.1.1 | Before | After |
|---|---:|---:|---:|
| `maps:put/3`, an integer key that is present | 312 | 262 | 264 |
| `M#{K := V}`, an atom key | 993 | 809 | 813 |
| `M#{K => V}`, a new atom key | 1,741 | 1,582 | 1,586 |

Such a key is one word and is compared without `eq`, before and after. The search for the other keys moved out of the function that updates the map, and the compiler assigns the registers of that function differently.

Faster than before and still above OTP is the order of terms in which no tuple or list decides: `<` of two small maps whose values are pairs, 1,040 instructions (before: 1,193, OTP: 736); of two small maps with binary keys, 794 (1,002, 655); of two small maps that differ in a key, 637 (786, 444); of two funs with an environment, 372 (383, 249); of two external funs, 390 (415, 280); of two references of another node, 363 (698, 203); of two pids of another node, 228 (453, 202).

## Tests

- `crates/vm/tests/misc/term_relation_matrix_differential.rs`: every ordered pair of a catalogue of 583 terms of every kind, the same term present as several separate heap objects, among them binaries cut in place; the pair itself and the pair inside 20 containers, through every user of the relation (operators, guards, patterns, BIFs, literal operands, flatmaps and hashmaps on every lookup and update path, tables, match specifications, `persistent_term`, lists, `receive`), with the relations returned as bit rows and compared with OTP.
- `crates/vm/tests/misc/term_identity_random_differential.rs`: pairs of terms that are equal and share nothing, or differ in one known place, asked in 24 ways, against OTP.
- `crates/vm/tests/misc/term_equality_random_differential.rs`: random terms and maps with keys of 26 shapes, against OTP.
- `crates/vm/tests/misc/term_order_random_differential.rs`: the order of random maps, records of several definitions, funs of several modules and builds, references and identifiers of other nodes, against OTP.
- `crates/vm/tests/misc/map_form_limit_differential.rs`: maps of 29 to 36 keys made in 20 ways are small up to 32 keys and large above, and are ordered as in OTP.
- `crates/vm/tests/misc/selective_receive_random_differential.rs`: random selective receives, against OTP.
- `crates/maps/tests/objects_at_page_edge.rs`: terms of every kind that end at the boundary of an unmapped page, among them bitstrings whose header is that of a longer object.
- `crates/vm/tests/term/magic_ref_identity.rs`: an ordinary and a magic reference with the same numbers.
