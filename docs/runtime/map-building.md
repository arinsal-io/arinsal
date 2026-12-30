# Building a large map

Make a map from a list of 1,000 pairs with `maps:from_list/1`. On OTP 29.1.1 this takes 375 processor cycles for each
pair, and for each pair the processor guesses wrong 4.8 times about what comes next. On Arinsal it takes 72 cycles and
0.9 wrong guesses. The two maps are the same, word for word.

Nearly all of the difference is in one step, which a program never sees: before the map can be built, its pairs are
sorted. This page explains why they need not be, or at least not in the usual way.

## What was replaced

A map with more than 32 keys is a *hash array mapped trie* (HAMT), a tree whose shape and order follow from the hashes
of the keys. Its layout, the hash and the way its nodes are made are those of OTP. What differs is how the pairs are
put in the order of the tree.

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Sort by hash, pairs in no order | three-way quicksort with random pivots | counting sort by the top bits of the hash, as in the first step of an MSD radix sort, then one insertion sort |
| Its work | about n × log₂ n comparisons | n records counted, n placed, and a comparison or two for each |
| Pairs that come from another map | the same quicksort | found in order by one pass, not sorted |
| A few different keys, many times each | the same quicksort, about n × log₂ k comparisons for k keys | the same quicksort |
| Keys chosen to have similar hashes | the same quicksort | a large bucket is divided again by the next bits, a middling one goes to the quicksort |
| Search for equal keys | always | only if two hashes were equal |
| Memory while building, for each pair | 32 bytes | 32 bytes, and at most 8 for the counters |
| `maps:from_list/1`, 1,000 pairs: cycles for each | 375 | 72 |
| Wrong guesses for each pair | 4.8 | 0.9 |
| Cost | | two more algorithms, and a look at 16 pairs to choose between them |

This is the way of `maps:from_list/1`, `maps:from_keys/2`, `maps:map/2`, `maps:filter/2`, `maps:filtermap/2`, map
comprehensions, `binary_to_term/1`, and of a small map that grows past 32 keys. `maps:merge/2` of a small map and a
large one builds a tree of the small map in the same way.

## Why the pairs are sorted at all

One could start with an empty map and add the pairs one after the other. Each step would then copy the nodes on the
way from the root to the new key, only to copy them again for the next one. If the pairs are in the order of the tree,
each node can instead be made once, from left to right, when all its children are known. So OTP computes the hash of
each key, writes a record with the hash and the pair into an array, sorts the array by the hash, and then builds the
tree in one pass.

For the sort it takes a quicksort, as nearly everybody would. It is robust, needs no second array, and with random
pivots nobody can choose keys that make it slow. But a sort by comparisons must ask about log₂ n questions for each
record, which are ten for 1,000 pairs. And these questions are of the worst kind. "Is this hash above the pivot?" is
a coin toss, because a good hash looks like chance and the pivot lies near the middle. The processor, which works on
hundreds of instructions at once, has to guess the answer before it knows it, and every second guess is wrong. Then
the work done meanwhile is thrown away, see [Finding a key in a map](map-lookup.md#what-a-question-costs).

A general sort knows nothing about the values it sorts. Here we know two things about them.

## The hash says where a record goes

A good hash spreads the keys evenly over all numbers. So the hash of a key does not only tell which of two records
comes first. It tells nearly exactly where the record will stand at the end: with 1,000 records, one whose hash is a
quarter of the way up belongs near place 250. We can put it there without comparing it to any other.

Take eight pairs, with the first four bits of their hashes. With the top two bits we divide them into four *buckets*:

```
 in the list     ann   bob   cas   dan   eva   fay   gil   hal
 hash            1101  0110  0100  1000  0111  1111  0001  1100

 1. count        bucket 00: 1     01: 3              10: 1   11: 3
    so it starts at place 0       1                  4       5

 2. place        gil │ bob   cas   eva │ dan │ ann   fay   hal

 3. finish       gil │ cas   bob   eva │ dan │ hal   ann   fay
```

1. **Count.** One pass over the records counts how many go to each bucket. Added up from the left, the counts tell
   where each bucket begins.
2. **Place.** A second pass copies each record to the next free place of its bucket.
3. **Finish.** Within a bucket the records are still in the order of the list. One *insertion sort* over the whole
   array corrects this. A record moves only past others of its own bucket.

The first two steps are a *counting sort*, and to divide by the top bits of a key first is how an *MSD radix sort*
begins. They contain no branch that depends on a hash, so there is nothing to guess wrong. There are at least half as
many buckets as records, so that a bucket holds one or two on average and the third step has little to do. This is
where the remaining wrong guess for each pair comes from.

A radix sort would now go on with the next bits, and one that starts with the lowest bits would need several passes
over all 64 of them. We can stop after the first digit, because an even hash leaves nothing for the others.

With more than 65,536 records there would be so many buckets that the places to write to no longer fit in the cache of
a core. Such an array is divided in steps, the first into at most 2,048 parts, and each part then on its own.

## Pairs that are in order already

Programs often make a map from another one: `maps:map/2`, a comprehension, a list from `maps:to_list/1` with a few
values changed, or a map read with `binary_to_term/1`. The other map gave its pairs in the order of its tree, and that
is the order we need. OTP sorts them again, and that takes two thirds of the time of a list without order.

So the first thing we do is to compare each hash with the next one. If they all go up, or all go down as in a list
that was built from its end, nothing is sorted, and at most the array is turned round. If the list has no order, the
comparison fails at the first or second pair, whatever the length of the list. The question costs almost nothing when
its answer is no.

It is all or nothing, however. A list in which only the last two pairs are exchanged is looked at to its end and then
placed like any other.

## Many pairs, few keys

The counting sort relies on hashes that are spread evenly. There is a harmless kind of list for which they are not:
one with the same few keys again and again, as when 1,000 log lines are turned into a map from their level to the last
line. All records of a key have the same hash. They fall into one bucket, and counting and placing them has achieved
nothing.

The quicksort of OTP is at its best here. It divides into three parts, *below*, *equal to* and *above* the pivot, and
what is equal is finished. With two different keys it is done after two rounds.

We therefore have to know which kind of list we have before we begin. Counting the different keys would be as much
work as the sort. But we do not need their number, only whether it is small, and a small sample tells that. We look at
the hashes of 16 records that are spread over the array and count how many of them differ. If there are 10 or fewer,
the array goes to the quicksort.

How sure is this? A list without repeated keys shows 16 different hashes. The look compares only seven bits of each,
so now and then two seem to be equal. That there are six too few happens once in 30,000 lists, and such a list is then
sorted as in OTP. In the other direction the border is less sharp, and it need not be. Of the lists with 32 keys that
come equally often, about one in nine still goes to the quicksort, and of those with 100 keys one in 400. Both ways
are right for such lists, only one of them is faster.

The positions of the sample are not evenly spaced. A list often repeats its keys in rounds, *error, warning, info,
error, warning, info*, and equal steps through it could meet the same key each time. The positions are multiples of
the golden ratio, wrapped round at the end of the array. They keep away from each other and from every period.

The same look is taken at each bucket that has turned out to be large. A list can have a thousand keys and one that
makes up half of the pairs.

An array of up to 16 records needs no look. It is as small as a bucket that is left to the insertion sort, so it goes
there at once. Only `maps:merge/2` has such arrays, when the smaller map has so few keys.

## Keys chosen to have similar hashes

The hash of a map has no secret, so somebody can search for keys whose hashes begin with the same bits and send them to
a server. The counting sort alone would put all of them into one bucket, and an insertion sort of this bucket takes
quadratic time.

A bucket with more than 16 records is therefore not left to the insertion sort. Up to 64 records go to the quicksort.
A larger bucket is divided again by the next bits, and bits that all its hashes have in common are skipped. Every step
uses up at least one bit, and a hash has 64, so there is a limit to what a chosen list can cost. Records whose whole
hashes are equal end in the quicksort, which passes them once.

Here is `maps:from_list/1` with 1,000,000 small integers that were chosen by their hashes, in milliseconds. "Without"
is Arinsal with the quicksort of OTP.

| Hashes | OTP | Without | With |
|---|---:|---:|---:|
| not chosen | 145.0 | 127.0 | 41.2 |
| the first 36 bits are the same | 147.8 | 127.9 | 45.7 |
| each step separates one key from the rest | 148.6 | 127.9 | 49.4 |
| buckets of 80, just too large for the quicksort | 158.4 | 136.5 | 75.6 |
| buckets of 16 in the reverse order, just small enough for the insertion sort | 122.8 | 101.7 | 49.9 |
| the last seven bits are the same, so that the look takes them for one key | 151.6 | 128.9 | 102.2 |

## Memory

A sort that copies needs a second array. It is here without asking for more memory, because the record of OTP has 32
bytes: the hash, the pair, the position in the list, and a count for equal hashes. The position decides which of two
pairs with the same key wins, and the count is used when the tree is made. Arinsal keeps only the hash and the pair, in
16 bytes. The pairs lie on the heap in the order of the list, so that the address of a pair tells its position.

```
 OTP       │ hash, pair, position, count │ hash, pair, position, count │ ...

 Arinsal   │ hash, pair │ hash, pair │ ...   second half, to place into │ counters │
```

What is left of the 32 bytes is the second half of the block. The counters come on top: 256 KB beside 32 MB for
1,000,000 pairs, and at most a quarter more for maps with a few dozen keys. For pairs in order the second half is never
touched, so the operating system does not even have to provide the memory.

## Where it costs more

- A list whose order breaks at its last pair pays for the first pass in vain. With 1,000 pairs this takes 75 cycles a
  pair instead of 72.
- With one to ten different keys there is less to gain, since the algorithm is that of OTP: 16 to 18 % of the cycles
  for 1,000 pairs.
- The look can be deceived. If a list has 1,000,000 pairs with one key, and 16 other keys are placed exactly where the
  look will find them, the records are counted and placed for nothing. This costs 17 % more reductions than in OTP and
  still 22 % less time.
- The reductions of a build are fewer, so a process does more of it before it lets others run. The next section has
  the numbers.

Not everything that makes a map goes this way. Maps of up to 32 keys have no tree. `maps:put/3` changes one path,
`maps:merge/2` of two large maps [walks both trees](map-merge.md), and a message or an ETS row copies the tree as it
is.

## What a program can notice

The map is that of OTP: its shape, its order, its size on the heap, and which of two pairs with the same key wins. So
are exceptions and trace events.

The number of reductions differs. OTP counts one for every 40 steps of a build, and most steps are comparisons of the
quicksort. The work of OTP that is done costs here what it costs there, and what is not done costs nothing. To place a
record, or to put it in order among its neighbours, is one step, as a comparison is. Eight records that are only
compared with the next, counted or copied are one step.

| `maps:from_list/1`, reductions | OTP | Arinsal |
|---|---:|---:|
| 33 pairs, all keys different | 16 | 9 |
| 1,000 pairs, all keys different | 629 to 689 | 264 |
| 1,000 pairs, two keys | 264 | 264 |
| 100,000 pairs, all keys different | 85,832 to 91,329 | 30,057 to 30,068 |
| 100,000 pairs, two keys | 26,261 | 26,261 |

The numbers of OTP vary because the pivots are random. Where Arinsal uses the quicksort, its numbers vary in the same
way.

A long build is suspended when the time slice of its process is used up, as in OTP, and it can be killed at each of
these points. With 10,000,000 pairs in no order, the time slice in the middle was 0.22 ms long, and 0.57 ms in OTP.
The longest ones were about as long as those of OTP: 0.7 to 1.8 ms against 1.4 to 1.8 ms, and for pairs in the order
of a map 1.3 to 1.5 ms against 1.0 to 1.4 ms.

## Measurements

AMD Ryzen 7 9700X (Zen 5), one core, user-space cycles and instructions for each pair, medians of rotated runs.
"Without" and "With" were each linked in two orders, so that the place of the code in memory does not decide. Except
for 1,000,000 pairs, each round builds many different maps, so that the processor cannot learn one of them by heart.
Keys are small integers unless the table says otherwise.

| Pairs | Number | Cycles, OTP | Without | With | Instructions, OTP | Without | With |
|---|---:|---:|---:|---:|---:|---:|---:|
| `maps:from_list/1`, no order | 32 | 43 | 34 | 34 | 239 | 202 | 202 |
| | 33 | 152 | 117 | 62 | 596 | 501 | 324 |
| | 1,000 | 375 | 340 | 72 | 774 | 641 | 244 |
| | 32,508 | 509 | 441 | 75 | 1,051 | 838 | 239 |
| | 1,000,000 | 663 | 573 | 101 | 1,342 | 1,040 | 269 |
| `maps:from_list/1`, order of a map | 33 | 148 | 118 | 50 | 608 | 514 | 265 |
| | 1,000 | 244 | 202 | 52 | 773 | 640 | 207 |
| | 32,508 | 321 | 250 | 50 | 1,051 | 840 | 203 |
| | 1,000,000 | 408 | 317 | 58 | 1,334 | 1,035 | 203 |
| the same, last two pairs exchanged | 1,000 | 248 | 199 | 75 | 772 | 640 | 260 |
| `maps:from_list/1`, binaries, no order | 1,000 | 422 | 383 | 97 | 946 | 779 | 371 |
| `maps:from_list/1`, tuples, no order | 1,000 | 411 | 370 | 97 | 918 | 762 | 356 |
| `maps:from_keys/2`, no order | 1,000 | 362 | 321 | 72 | 772 | 638 | 241 |
| `binary_to_term/1`, order of a map | 1,000 | 255 | 209 | 96 | 745 | 660 | 308 |
| `binary_to_term/1`, order of the keys | 1,000 | 340 | 286 | 92 | 747 | 660 | 347 |
| 33rd key added to a small map | 33 | 111 | 122 | 87 | 462 | 444 | 317 |

And 1,000 pairs with repeated keys, which come equally often and in no order:

| Different keys | Cycles, OTP | Without | With | Instructions, OTP | Without | With |
|---|---:|---:|---:|---:|---:|---:|
| 1 | 49 | 44 | 36 | 223 | 219 | 202 |
| 2 | 77 | 71 | 59 | 259 | 240 | 221 |
| 5 | 112 | 96 | 81 | 328 | 281 | 256 |
| 10 | 142 | 118 | 99 | 400 | 324 | 293 |
| 32 | 207 | 171 | 87 | 564 | 425 | 329 |
| 100 | 298 | 262 | 75 | 869 | 707 | 437 |
| 500 | 381 | 331 | 85 | 955 | 761 | 429 |

A map of up to 32 keys does not use this code. Its row shows how far apart two builds are without a reason.

## Summary

- A large map is built from pairs in the order of their hashes. OTP sorts them with a quicksort, whose comparisons
  are coin tosses for the processor.
- The hash tells where a record belongs. A counting sort by its top bits brings each record next to its place without
  a comparison, and an insertion sort does the rest.
- Pairs that come from another map are in order already. One pass finds this out, and in a list without order it ends
  at once.
- If 16 sampled records show few different hashes, the list has few keys, and the quicksort is the better algorithm.
- Large buckets are divided again or go to the quicksort, so chosen keys cannot make a build quadratic.
- Memory is that of OTP and the counters. Reductions are fewer.

## For those who change this code: limits, charges and tests

The sort is in `crates/term/src/hamt_sort.rs`, the quicksort and the passes for equal keys are in `hamt_yield.rs`, and
the array is in `raw/erl_map.rs`. The array is sorted with the highest hash first, as in OTP, so the pairs of a walk
have to be turned round. For up to 65,536 records there are 2^(⌈log₂ n⌉ − 1) buckets. A step for more takes
⌈log₂ n⌉ − 8 bits and at most 11.

The look takes the last seven bits of a hash, because the records of a bucket have the first bits in common. It is a
constant amount of work, is not charged, and cannot be suspended. All other passes can, after any record. After the
quicksort of the whole array everything is as in OTP: the pass for equal hashes always follows, with its charges.

The quicksort keeps its state in registers while it divides, and there is a copy of it for each kind of comparison.
With the state in memory, the loop that divides takes 27 instructions for a record instead of 8, and lists with few
keys become slower than they are without this page.

The unit tests of the crate `arinsal_vm` in `tests/term/hamt.rs` build trees from 2 to 65,537 records whose hashes are
chosen: random, all equal, two values, five values with rare others, five values within a bucket, the last bits the
same, buckets of 16, 17, 64 and 65 records, one record left over at every bit, and the first 4 to 63 bits the same.
They come in both orders, with and without duplicate keys, and with several limits for a time slice, and are compared
with a simple oracle.

`tests/bifs/map_build_differential.rs` compares the functions that build maps with OTP: integers, atoms, binaries and
tuples, one pair out of place at each place of a list, duplicate and colliding keys, faulty lists, tracing and
collections. It kills processes while they build, and the memory of the node may then not grow by even one part of an
array. For lists with few keys it compares the reductions: with one key they must be equal, with more they may differ
by the luck of the pivots, and lists without repeats must cost at most two thirds of those of OTP.
