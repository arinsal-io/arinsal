# Finding a key in a map

Look up a random key in a map with 1,000 keys. On OTP 29.1.1, `map_get/2` executes 109 instructions for this and takes
59.6 processor cycles. Arinsal executes 107 instructions, practically the same number, and takes 23.7 cycles. The maps
are the same, word for word, and they fit in the cache of the processor.

So the difference is not the amount of work. It is the number of times the processor guesses wrong about what comes
next. This page explains where a lookup makes it guess, and how to ask fewer questions whose answers cannot be known
in advance.

## What was replaced

A map of up to 32 keys is a sorted tuple of keys beside its values. A larger map is a *hash array mapped trie* (HAMT).
In Arinsal both have the layout, the hash and the order of OTP. What differs is the way in which they are searched and
rebuilt.

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Small map, key of one word | linear search, O(n), one compare instruction in a loop | the same search with four compare instructions a turn, outside generated code |
| Large map | HAMT with 16 children a node, O(log₁₆ n) levels | the same tree |
| Questions at each node | full? child present? leaf or node? | only those whose answer is nearly certain from the number of keys in the map |
| Last levels of the walk | one level at a time, a branch on "leaf or node" | two levels at a time, and a conditional move chooses |
| Insert, path to the root | a stack of entries of several kinds; nodes copied word by word | an array with one entry for each level; nodes copied in blocks |
| Memory of a map | | the same |
| `is_map_key/2` | inline only if the argument is known to be a map | inline always |
| `map_get/2`, 1,000 keys, random order: cycles | 59.6 | 23.7 |
| Wrong guesses for each such lookup | 0.78, measured with this walk in Arinsal | 0.04 |
| Cost | | 2 to 5 cycles more when the same key is looked up again and again |

## What a question costs

A modern processor works on hundreds of instructions at once. When it meets a branch, it cannot wait until the
condition is known, so it *predicts* the outcome from the address of the branch and from what happened before, and
goes on. If the prediction was right, the branch was almost free. If it was wrong, everything that was done since must
be thrown away.

In this measurement a wrong prediction costs about 45 cycles. That is more than the time needed to start over, because
lookups that follow each other overlap: while one waits for a node, the processor already computes the hash for the
next. That work is lost too.

A question whose answer follows a pattern is therefore cheap, and one whose answer looks like a coin toss is
expensive. The way through a HAMT is chosen by the hash of the key, and a good hash looks like chance.

## The tree

The hash of a key has 64 bits, read as 16 digits of four bits. Each digit chooses one of 16 children on its level. As
most nodes near the leaves have only a few children, a node does not have 16 places. It stores the children it has,
one after the other, and its header has a *bitmap* which tells which ones these are:

```
 header with the bitmap      children
 0000 0000 1001 0010         child of digit 1 │ child of digit 4 │ child of digit 7
           ▲  ▲   ▲
           7  4   1

 digit 4: one bit is set below it, so its child is the second one
```

A child is either another node or a *leaf*, a `[Key | Value]` cell. Counting the bits below a digit is one instruction
on today's processors, so this compact form costs little time. In a map of 1,000 keys the walk takes three or four
levels.

At every node OTP asks up to three questions. Are all 16 children there? Then the digit is the position and nothing
must be counted. If not, is there a child for this digit? And is that child a leaf or a node? Each of them is
sensible: the first saves work, the second finds out at once that a key is missing, and the third is needed to know
when to stop. But near the leaves the answers depend on the hash alone. In our map of 1,000 keys, a lookup guessed
wrong 0.8 times.

## Knowing the answer from the size of the map

The hash spreads the keys evenly. So without having seen a node we know roughly what it looks like: in a map of `n`
keys there are about `n / 16^d` keys below a node at depth `d`. The number of keys is in the root. With 1,000 keys
there are 62 below each node of the second level, and about 4 below one of the third.

This estimate tells which questions are worth asking:

1. **128 keys or more below the node.** With so many keys, 99.5 % of the nodes have all 16 children. The digit is the
   position. The bitmap and the kind of the child are still checked, but the next node is already being loaded
   meanwhile, and the answers are almost never a surprise.
2. **48 keys or more.** Some children may be missing, so the bits are counted. For the key we look for, the child is a
   node in 95 % of the cases. One branch asks, and it is right to guess "node".
3. **Fewer.** Now the child may as well be a leaf as a node, and no prediction can be good. So the walk does not ask.

How can one walk on without knowing whether there is anything to walk to? By computing both. The walk takes the child
for the digit, treats it as a node, and computes the place of the next child in it. If the first child was a leaf,
this second place is nonsense, but it is only an address so far. A *conditional move*, an instruction that picks one
of two values without a prediction, then selects either the second place or the first one. In effect the walk takes
two levels at once. What may still be left after that, deeper levels and nodes for keys with equal hashes, is done in
an ordinary loop.

The estimate only selects the cheaper way. Every step works for every tree, whatever the hashes of its keys are, so an
unlucky map is slower but never wrong.

## Not asking whether the key is there

One question remains: is there a child for this digit at all? For keys that are looked up and not found, this is a
coin toss as well.

It need not be asked, since the answer can be had at the end for free. If the bit of our digit is not set, counting
still gives a number, and it leads to the child before the place where ours would be. If there is none before it
either, the walk takes the first child. Every node has at least one, so there is always something to walk to. The walk
then arrives at a leaf with another key, and the comparison of the keys, which has to be made anyway, says "not
found".

This is what generated code does for keys of one word, where the comparison is one instruction. For a binary or a
tuple it is a function call and can be long. The walk for such keys, which is also the one of `maps:find/2` and other
functions outside generated code, therefore notes whether a bit was missing, and returns before it compares.

Known alternatives go further and change the tree. The layout called CHAMP, for example, keeps leaves and nodes of a
node apart, with a bitmap for each, so that a bitmap answers "leaf or node" too. Its iteration order would be another
one, and so would the size of a map. Both can be seen by programs, so for us only the walk could change.

## Small maps

In a small map one branch does the harm: the one that ends the search. OTP has one loop with one compare instruction
for all positions, in generated code as well as in the function behind `maps:find/2` and the map patterns of match
specifications. Whether the key is at the third or the fifth position, the processor sees the same branch and must
learn from the history alone when the loop ends.

In the functions outside generated code, Arinsal compares four keys in one turn of the loop, each with a branch of its
own. As a prediction is made for the address of a branch, the processor now learns at which position a key was found
the last time. There is also one check for the end of the map for four keys instead of four. The search for keys of
one word is separate from that for other keys. It calls no function and so saves no registers.

The order of the comparisons is that of OTP. Lookups that generated code makes in place keep OTP's loop, except on
arm64, where it takes [two keys a turn](arm-loops.md). A key that does not fit in a word is searched in another way,
by its first words, see [Term comparison](term-comparison.md#a-loop-for-each-shape-of-key).

A map with eight keys, cycles and instructions per call:

| Function | Cycles, OTP | Without | Own loop for words | Four keys a turn | Instructions, OTP | Without | Own loop for words | Four keys a turn |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `maps:is_key/2` as a function | 42.3 | 43.2 | 35.7 | 27.8 | 129 | 133 | 114 | 110 |
| `maps:find/2` | 59.3 | 52.6 | 44.6 | 35.9 | 197 | not noted | 178 | 175 |

## Adding a key to a large map

A map is never changed, so an update of a large map copies the nodes from the root to the leaf and shares all others
with the old map. `M#{K => V}`, `M#{K := V}`, `maps:put/3`, `maps:update/3` and `sets:add_element/2` work in this way.

OTP goes down first and puts what it finds on a stack, whose entries are of several kinds: the root, an inner node, a
leaf. The size of the new nodes is then known, so it reserves this many words at once, and comes back up. For each
entry it asks for the kind and copies the node word by word. The kinds and the lengths change from node to node, so
here again are questions that cannot be predicted.

Arinsal keeps the path in an array with one entry for each level: the node, the place of the child and the number of
children. All entries have the same form. What the walk has found at its end is a single value: nothing, the leaf of
the key, the leaf of another key, or a node of keys with equal hashes. The memory is reserved once, as in OTP. Three
things then avoid unpredictable branches:

- A node is copied in two blocks of 1, 2, 4 or 8 words that may overlap. Seven words, for example, are two blocks of
  four that share a word. This takes one branch for each node, and not a loop of varying length.
- The node that gets one more child is copied in one loop that leaves a gap for the new child, instead of one loop
  before the gap and one behind it. The length of the whole node is easier to predict than the place of a key in it.
- If the way ends at the leaf of another key, the two hashes agree in some more digits. The first bit in which they
  differ tells at once how many levels this makes.

The new map has the nodes, the size and the order that it has in OTP, and takes the same number of words on the heap.

## `is_map_key/2`

The guard `is_map_key(K, M)` is compiled by OTP into code in place when the compiler knows that `M` is a map, and into
a call otherwise. In most programs the type is unknown. For `map_get/2` both runtimes test in place whether the
argument is a map, and Arinsal does the same here before it looks up the key. Only the claim "a map" saves the test:
the types that the compiler writes can be wrong, and the function that OTP calls for every other type reads none. An
argument that is not a map fails the guard, or calls the function, which raises the exception with its usual error
information.

`maps:is_key/2` gains as well where it is called by name, because the compiler turns such a call into `is_map_key/2`.

In a map of eight keys, a test takes 14.4 cycles (66 instructions) instead of 36.6 (107), and 42.3 (126) in OTP, if
the order of the keys repeats after 10,000 lookups. If it does not repeat, the wrong guess at the end of the search
dominates again, with 45.9 cycles instead of 55.3. The price is code: each use takes 44 bytes more on average. The
modules `maps`, `sets` and `lists` keep their size, and `erl_lint` grows by 0.2 %.

## Where it costs more

The walk was made for keys that come in no particular order. It gains less, or loses a little, where every guess would
have been right:

- The same key again and again in a map of 1,000 keys takes 2 to 5 cycles more, on top of 16 to 18. After a few
  lookups the processor knows the way of this key by heart, and OTP's walk then waits for nothing. `maps:find/2`
  executes 6 % more instructions in this case.
- If each lookup needs the value that the lookup before has found, and the order repeats after 1,000 lookups, a lookup
  in 1,000 keys takes 61 cycles instead of 47, and one in 40 keys 44 instead of 39.5. The second of the two levels has
  to be computed before the walk knows that the first one was the end. With an order that does not repeat there is no
  difference.

How often does this happen? We counted every lookup of three programs on one scheduler:

| Program | Lookups in maps of more than 32 keys | Share of all lookups | The same key as before | In maps of fewer than 128 keys | Wrong guesses, whole program | Instructions, whole program |
|---|---:|---:|---:|---:|---:|---:|
| compiler, every fourth module of `stdlib` | 11.9 million | 21 % | 23 % | 63 % | −5 % | −0.9 % |
| Elixir compiler, `ecto` | 12.7 million | 34 % | 18 % | 69 % | −4 % | −0.9 % |
| Dialyzer, `stdlib` | 32.5 million | 32 % | 9 % | 39 % | not measured | not measured |

So the case that costs more is the rare one. But the table also shows that programs of this kind spend most of their
time elsewhere. The difference in their cycles is smaller than that between two runs of the same binary, about 2 %.

## What a program can notice

Nothing but the time. Results, the order of the keys in `maps:to_list/1`, in iterators and in printed maps, exceptions
with their `error_info`, the size of new maps on the heap, reductions and trace events are those of OTP 29.1.1.

## Measurements

AMD Ryzen 7 9700X (Zen 5), one core, user-space cycles and instructions per operation, with the loop around it,
medians of five rotated runs. The keys are small integers unless the table says otherwise. They are looked up in a
random order that does not repeat within 500,000 lookups. "Without" is Arinsal with the walk of OTP.

| Operation | Cycles, OTP | Without | With | Instructions, OTP | Without | With | Wrong guesses without | With |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `map_get/2`, 40 keys | 28.8 | 28.6 | 25.8 | 96 | 96 | 90 | 0.23 | 0.16 |
| `map_get/2`, 1,000 keys | 59.6 | 56.4 | 23.7 | 109 | 109 | 107 | 0.78 | 0.04 |
| `map_get/2`, 10,000 keys | 53.4 | 53.2 | 37.1 | 120 | 120 | 111 | 0.52 | 0.15 |
| `map_get/2`, 1,000 atoms | 42.4 | 42.5 | 24.8 | 108 | 108 | 107 | 0.47 | 0.04 |
| `map_get/2`, 1,000 binaries | 139.7 | 129.3 | 112.3 | 494 | 456 | 455 | 0.54 | 0.04 |
| map pattern, key not among 1,000 | 57.5 | 57.7 | 26.6 | 99 | 99 | 106 | 0.88 | 0.11 |
| map pattern, binary not among 1,000 | 111.2 | 97.9 | 90.2 | 367 | 329 | 346 | 0.68 | 0.32 |
| `Map.get/2`, 1,000 keys | 78.8 | 73.8 | 36.1 | 142 | 147 | 145 | 0.79 | 0.04 |
| `sets:is_element/2`, 1,000 elements | 72.6 | 76.0 | 37.0 | 144 | 149 | 147 | 0.79 | 0.05 |
| `maps:find/2`, 1,000 keys | 90.5 | 97.3 | 50.2 | 293 | 276 | 272 | 0.80 | 0.05 |
| `is_map_key/2`, 1,000 keys | 79.8 | 75.7 | 25.1 | 231 | 212 | 110 | 0.78 | 0.04 |

Up to some 10,000 keys the tree fits in the second-level cache. In a map of 100,000 keys most of the time goes to
waiting for memory: a lookup took between 61 and 74 cycles in different runs, and 74 to 75 without the change.

The updates are measured in the same way, but with the garbage collections that the copies cause:

| Operation | Cycles, OTP | Without | With | Instructions, OTP | Without | With |
|---|---:|---:|---:|---:|---:|---:|
| `sets:add_element/2`, new element, 40 elements | 200.0 | 185.3 | 135.3 | 791 | 656 | 492 |
| `sets:add_element/2`, new element, 1,000 elements | 384.3 | 391.1 | 299.2 | 1,327 | 1,210 | 1,021 |
| `M#{K => V}`, key present, 1,000 keys | 392.5 | 407.5 | 273.5 | 1,358 | 1,239 | 962 |

## Summary

- A lookup in a large map spends most of its time on branches that the processor predicts wrongly, since the hash
  decides about them.
- The number of keys in the map tells what a node at each depth looks like. Where the answer to a question is nearly
  certain, the walk asks. Where it is a coin toss, it computes both ways and selects one without a branch.
- Whether a key is missing is found out by the comparison at the end, so there is no question for it on the way.
- Updates keep the path in entries of one form and copy nodes in blocks, for the same reason.
- When the same key is looked up again and again, the walk of OTP is a few cycles faster.

## For those who change this code: safety of the walk, and tests

A step may only read what is a child, also when the bit of its digit is not set. The word before the first child is
never taken for one. In the root this word is the number of keys, which can look like a pointer.

The hash is multiplied with an instruction that has one result instead of two. On arm64 the bits are counted with the
vector instruction `cnt`, as in OTP, and full nodes are read in a loop. On x86-64 up to four full levels are written
out one after the other. A processor without the needed bit instructions uses the function outside generated code.

The code of the walk exists once for each running node. A lookup in the code of a module calls it, so modules do not
grow.

The tests compare maps of 33 to 530,000 keys with OTP: small integers, atoms, binaries and other terms, keys that are
there and keys that are not, chains of random updates, roots without children for the lowest digits, integers chosen
so that up to 15 digits of their hashes are equal, and binaries and tuples chosen so that all 64 bits are.

`crates/maps/tests/walk_shapes.rs` does not need the hashes of real keys. It builds small trees word by word, passes
hashes of its choice to the generated code and to the lookup outside it, and compares the answers with the list from
which the tree was made. It writes any number of keys into the root, so that every step meets every shape of tree. The
nodes lie between words that fault when they are followed, and in turn each of them lies against a page that cannot be
read. New maps are compared with a tree built in the same way, node by node, with the count of their words.
