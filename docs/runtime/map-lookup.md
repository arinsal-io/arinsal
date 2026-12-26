# Finding a key in a map

A map of up to 32 keys is a sorted tuple of keys beside a tuple of values. A larger map is a tree: each node has up to 16 children, the next four bits of the key's hash choose one, and a bitmap in the node's header tells which of the 16 are there. The leaves are `[Key | Value]` cells. In Arinsal both have the layout, the hash and the order of OTP 29.1.1.

A search through either asks many small questions: is this the key, is there a child, is it a leaf. A processor guesses the answers to go on working, and throws the work away when it guessed wrongly. Arinsal asks fewer questions whose answers cannot be guessed. It finds the same entries.

## What stays the same

Results, the hash and the shape of the tree, the order of keys in `maps:to_list/1`, iterators and printing, exceptions with their `error_info`, the words that a new map takes on the heap, reductions, and trace events.

## Contents

- [Small maps](#small-maps)
- [Large maps](#large-maps)
- [Adding and replacing a key in a large map](#adding-and-replacing-a-key-in-a-large-map)
- [`is_map_key/2`](#is_map_key2)
- [Tests](#tests)

## Small maps

`maps:is_key/2`, `maps:find/2` and the map patterns of match specifications look for a key in a small map by comparing it with one after the other. A small integer, an atom or another term that fits in a word is compared as a word, every other term with a comparison function.

In OTP 29.1.1 one loop serves both kinds, with one compare instruction for all positions. In Arinsal

- word-sized keys have a loop of their own, which needs no function calls and so no saved registers;
- this loop compares four keys per turn, each with a branch of its own. The processor predicts a branch by its address and what came before. With a single branch it often guesses wrong where the loop ends; with four it learns at which position a key was found last time. There is also one bound check for four keys instead of four.

The keys are compared in the order of OTP. Lookups that the JIT compiles inline do not use this loop.

Any other key is prepared once before the search. Its first and last elements, or its first bits, settle most comparisons without a call. This is told in [Term comparison](term-comparison.md#linear-search-of-a-small-map-precomputed-key-words).

Ryzen 7 9700X (Zen 5), one core, user-space cycles (instructions) per call, medians of five rotated runs of the plain release build, a map with eight keys.

| Function | erts 29.1.1 | Before | Out of line | Four keys per turn |
|---|---:|---:|---:|---:|
| `maps:is_key/2` | 42.3 (129) | 43.2 (133) | 35.7 (114) | 27.8 (110) |
| `maps:find/2` | 59.3 (197) | 52.6 | 44.6 (178) | 35.9 (175) |

## Large maps

`map_get/2`, `maps:get/2,3`, a map pattern, `maps:find/2`, `sets:is_element/2` and Elixir's `Map.get/2` all walk the tree. They compute the hash of the key and go down the tree, three or four levels in a map of 1,000 keys.

### What the time went to

OTP asks three questions at every node: are all 16 children there, is there a child for this digit, and is the child a leaf or a node. Each one is a branch. The answers depend on the hash, which looks like chance to the processor, so near the leaves it guesses wrong. In a map of 1,000 keys a lookup took 0.8 wrong guesses.

In this measurement a wrong guess costs about 45 cycles, more than the processor needs to start over. Lookups that follow each other overlap: while one waits for a node, the processor already computes the next hash. A wrong guess throws that work away. Cache misses play no part up to some 10,000 keys, where the tree fits in the second-level cache.

### The walk

The number of keys tells what a node looks like, since a good hash spreads them evenly: a node at depth `d` has about `size / 16^d` keys below it.

1. **128 keys or more below the node.** All 16 children are there in 99.5 % of the nodes. The digit is then the position of the child, and no bits are counted. The bitmap is still checked, but the next node is loaded without waiting for it.
2. **48 keys or more.** Some children may be missing. The position is the number of bitmap bits up to that of the digit. The child is a node in 95 % of the cases, and one branch asks.
3. **Fewer.** Whether the child is a leaf can no longer be predicted, so nothing asks. The walk takes two levels at once. The second step computes the place of a child in the node that the first one found, and a conditional move goes back to the first place if that was a leaf.
4. A loop takes the levels that are left, if any, and the nodes for keys with equal hashes.

The estimate only chooses the cheaper way. Every step works for every tree, whatever its hashes are.

No step asks whether there is a child for the digit. If there is none, the walk goes on to the child before it, or to the first child if there is none before it either. All leaves there have keys with another hash, so the comparison of the key at the end gives the right answer: not found. What a step reads is always a child: every node has at least one, and the word before the first child is never taken for one. In the root that word is the number of keys, which can look like a pointer. That comparison is one instruction for a key that fits in a word. For other keys, such as binaries, it is a function call, so the walk remembers whether a child was missing and returns before it.

The hash is multiplied with an instruction that has one result instead of two. On arm64 the bits are counted with the vector instruction `cnt`, as OTP does, and full nodes are read in a loop instead of four copies of the step.

The code of the walk exists once per node of the runtime. A lookup in a module's code is a call to it, as before, so modules do not grow.

### Measured effect

Ryzen 7 9700X (Zen 5), one core, user-space cycles (instructions) per operation, including the loop around it. Medians of five rotated runs. The keys are small integers unless the table says otherwise, looked up in a random order that does not repeat within 500,000 lookups.

| Operation | erts 29.1.1 | Before | After | Wrong guesses before | after |
|---|---:|---:|---:|---:|---:|
| `map_get/2`, 40 keys | 28.8 (96) | 28.6 (96) | 25.8 (90) | 0.23 | 0.16 |
| `map_get/2`, 1,000 keys | 59.6 (109) | 56.4 (109) | 23.7 (107) | 0.78 | 0.04 |
| `map_get/2`, 10,000 keys | 53.4 (120) | 53.2 (120) | 37.1 (111) | 0.52 | 0.15 |
| `map_get/2`, 1,000 atoms | 42.4 (108) | 42.5 (108) | 24.8 (107) | 0.47 | 0.04 |
| `map_get/2`, 1,000 binaries | 139.7 (494) | 129.3 (456) | 112.3 (455) | 0.54 | 0.04 |
| map pattern, key not among 1,000 | 57.5 (99) | 57.7 (99) | 26.6 (106) | 0.88 | 0.11 |
| map pattern, binary not among 1,000 | 111.2 (367) | 97.9 (329) | 90.2 (346) | 0.68 | 0.32 |
| `Map.get/2`, 1,000 keys | 78.8 (142) | 73.8 (147) | 36.1 (145) | 0.79 | 0.04 |
| `sets:is_element/2`, 1,000 elements | 72.6 (144) | 76.0 (149) | 37.0 (147) | 0.79 | 0.05 |
| `maps:find/2`, 1,000 keys | 90.5 (293) | 97.3 (276) | 50.2 (272) | 0.80 | 0.05 |
| `is_map_key/2`, 1,000 keys | 79.8 (231) | 75.7 (212) | 25.1 (110) | 0.78 | 0.04 |

In a map of 100,000 keys, where most of the time goes to waiting for memory, a lookup took between 61 and 74 cycles in different runs, and 74 to 75 before.

### What costs more

The walk depends on less guessing, so it also gains less where every guess is right:

- The same key again and again in a map of 1,000 keys takes two to five cycles more, on top of 16 to 18. The guesses about this key's way are all right after a few lookups, and OTP's walk then waits for nothing. `maps:find/2` takes 6 % more instructions in this case.
- If the key of a lookup is the value found by the one before, and the order repeats after 1,000 lookups, a lookup in 1,000 keys takes 61 cycles instead of 47, and 44 instead of 39.5 in 40 keys. The second of the two levels has to be computed before the walk knows that the first one was the end. With an order that does not repeat there is no difference.

### In programs

One scheduler, every lookup of the program counted. A large map has more than 32 keys:

| Program | Lookups in large maps | Share of all lookups | Same key as the lookup before | Maps of fewer than 128 keys | Wrong guesses, whole program | Instructions |
|---|---:|---:|---:|---:|---:|---:|
| Compiler, every fourth module of `stdlib` | 11.9 million | 21 % | 23 % | 63 % | −5 % | −0.9 % |
| Elixir compiler, `ecto` | 12.7 million | 34 % | 18 % | 69 % | −4 % | −0.9 % |
| Dialyzer, `stdlib` | 32.5 million | 32 % | 9 % | 39 % | not measured | not measured |

The case that costs more is the rare one. The programs spend most of their time elsewhere: the difference in their cycles is smaller than that between two runs of one binary, about 2 %.

## Adding and replacing a key in a large map

`M#{K => V}`, `M#{K := V}`, `maps:put/3`, `maps:update/3` and `sets:add_element/2` copy the nodes from the root to the leaf. OTP 29.1.1 goes down and pushes what it finds on a stack with entries of several kinds, allocates, and comes back up, where a branch asks for the kind of every entry and copies a node word by word.

Arinsal keeps the path in an array with one entry per level: the node, the place of the child and the number of children. What the walk found at its end is one value: nothing, the leaf of the key, the leaf of another key, or a node of keys with equal hashes. The size of all new nodes is known at this point, so there is one allocation of exactly that size.

- A node of the path is copied in two blocks of 1, 2, 4 or 8 words that may overlap. This takes one branch per node instead of a loop whose length differs from node to node.
- The node that gets one more child is copied in one loop that skips the place of the new child, instead of one loop before it and one after it. The length of one loop is easier to predict than the place of a key.
- If the way ends at the leaf of another key, the first bit in which the two hashes differ tells at once how many levels they share.

The new map has the nodes, the size and the order that it has in OTP, and it uses as much heap.

The keys are small integers and the times are taken as above, but include the garbage collections that the copies cause.

| Operation | erts 29.1.1 | Before | After |
|---|---:|---:|---:|
| `sets:add_element/2`, new element, 40 elements | 200.0 (791) | 185.3 (656) | 135.3 (492) |
| `sets:add_element/2`, new element, 1,000 elements | 384.3 (1327) | 391.1 (1210) | 299.2 (1021) |
| `M#{K => V}`, key present, 1,000 keys | 392.5 (1358) | 407.5 (1239) | 273.5 (962) |

## `is_map_key/2`

OTP compiles `is_map_key/2` inline where the compiler knows that the argument is a map, and calls the function otherwise. The type is unknown in most programs. Arinsal tests for a map in place, as it and OTP do for `map_get/2`, and then looks the key up. An argument that is not a map fails the guard, or calls the function, which raises the exception with its usual error information. This also makes `maps:is_key/2` faster.

In a map of eight keys a lookup takes 14.4 cycles (66 instructions) instead of 36.6 (107), and 42.3 (126) in OTP, when the order of the keys repeats after 10,000 lookups. If the order does not repeat, a wrong guess at the end of the search dominates: 45.9 cycles instead of 55.3.

Each use in a module's code takes 44 bytes more on average. The modules `maps`, `sets` and `lists` keep their size, and `erl_lint` grows by 0.2 %.

## Tests

The tests compare maps of 33 to 530,000 keys with OTP: small integers, atoms, binaries and other terms, keys that are there and keys that are not, chains of random updates, roots without children for the lowest digits, integers chosen so that up to 15 digits of their hashes are equal, and binaries and tuples chosen so that all 64 bits are.

Another test, `crates/maps/tests/walk_shapes.rs`, does not need the hashes of real keys. It builds small trees word by word, passes hashes of its choice to the generated code and to the lookup outside it, and compares the answers with the list that the tree was made from. It writes any number of keys into the root, so that every step meets every shape of tree. The nodes lie between words that fault when they are followed, and in turn each of them lies against a page that cannot be read. New maps are compared with a tree built in the same way, node by node, with the count of their words.
