# Copying a message in one pass

Processes share nothing, so a message has to be copied from the heap of the sender to the heap of the receiver. One
would expect the cost of this to be the cost of the copy. But a runtime also has to know where the copy goes and how
much room it needs, and to find out the size of an Erlang term one has to walk through all of it. OTP 29.1.1
therefore walks through each message twice: once to measure it and once to copy it.

Let a process send a list of 100 integers to another one, which sends it back. In Arinsal this round trip took 4,865
cycles as long as each message was measured first, and it takes 3,769 without the measuring. This page explains when
a message can be copied without knowing its size, and what happens when that goes wrong.

## What was replaced

The rules for where a message goes are the same in both runtimes. What differs is the copy to the heap of a receiver
that is not running.

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Algorithm | two passes: add up the size, then a copy that works like Cheney's collector | one depth-first pass with an explicit stack, which counts the words on the way |
| Work for a message of *n* words | two walks, O(*n*) each | one walk, O(*n*) |
| Order in memory | tuples and maps from the front of the block, cells with a small head from its end | the order of the walk; the cells of a list lie one after the other |
| Extra memory | none | a stack of 64 words, on the stack of the thread |
| Room for the copy | reserved before the copy, because the size is known | taken after the copy, by moving the top of the heap |
| Messages it can copy | all | up to 256 words, without binaries, funs and a few other kinds of terms; all others are copied as in OTP |
| Round trip of a list of 100 integers | | 4,865 cycles with two passes, 3,769 with one |
| Cost | | a message that turns out to be unsuitable is walked through three times: up to 7 % longer for a round trip |

## Why a message is measured

A term is a small graph in memory. The message `{From, [1, 2, 3]}` consists of a tuple of three words, one of which
points to a list cell, which points to the next cell, and so on. Nowhere does it say how many words this makes. The
sum is only known after every pointer has been followed.

OTP needs the sum for two reasons. The first is the place. A receiver that is running uses its heap itself, so the
message has to go into a block of its own, a *heap fragment*, and a block can only be allocated with a size. The
second is the way OTP copies. It fills the block from both ends: a tuple goes to the front, and a list cell whose
head is a small value, such as an integer or an atom, goes to the end.

```
the message {From, [1, 2, 3]} in OTP: 9 words, cells from the end

 | arity 2 | From | •list | 3 | [] | 2 | •3 | 1 | •2 |
 front →                                       ← end
```

This is a clever trick. The copy works like the garbage collector of *Cheney*: instead of a stack it uses the copied
data itself as its list of things to do, and reads through it once more to find the pointers that still lead to the
old heap. Cells at the end of the block contain no such pointers, so this second look can leave them out. But
without the size there is no end to begin from.

Measuring is a fair price in general. It works for a message of any kind and any size, and for any receiver.

## The room is already there

There is one common case in which the first reason disappears. When the receiver is waiting, nobody uses its heap. A
sender that gets the [main lock](process-locks.md) of the receiver may write into the free part of that heap, and
OTP does this as well. The free memory begins at the top of the heap, and it ends at a known place. We do not need
to know how much of it the message takes, as long as we notice in time that it does not fit.

So Arinsal copies first and counts on the way. It writes the message to the top of the heap, word after word, and
compares with the end of the free part before each object. When the whole message is there, it moves the top of the
heap behind it. Until that moment the copy lies in free memory, where nobody looks. That is the idea that makes the
rest easy: an attempt that has to be given up leaves nothing to clean up.

## Copying without an end to begin from

The second reason, the order of copying, needs another algorithm. Arinsal goes *depth first*. It copies an object,
and each word in it that is a pointer goes on a small stack. Then it takes the last pointer from the stack, copies
what is there, and so on until the stack is empty. Lists are followed directly from cell to cell, so a long list of
integers never uses the stack at all.

```
the same message in Arinsal, in the order of the walk

 | arity 2 | From | •list | 1 | •2 | 2 | •3 | 3 | [] |
 old top →                                    → new top
```

Every word is looked at once. A word that is an integer or an atom is finished when it is copied, and only pointers
are kept for later. The cells of a list lie next to each other in the order in which a program reads them.

The price of a stack is that it can overflow, where Cheney's method needs no extra memory at all. The stack of
Arinsal has 64 places. A tuple with 100 lists in it does not fit, and is measured and copied as in OTP.

## When the pass has to stop

A term does not tell us in advance what is in it. The list may have 100 integers and then a binary, and a binary
is not just words to copy: large ones are shared between processes and have a reference count, which must not
be increased for an attempt that may still be given up. The pass therefore stops when it meets something it does not
copy. The message is then measured and copied in OTP's way, to the same place if it fits there.

To keep a failed attempt cheap, a pass copies at most 256 words. That bounds what we can lose. The worst message is
one that is almost good, such as a list of 100 integers that ends in a binary: a round trip with it takes up to 7 %
longer than without this change.

The one pass is used when all of this is true:

- The receiver is not running and not exiting, keeps its messages on its heap, and its main lock is free. This is the
  same test as in OTP.
- The message consists of tuples, lists, maps with up to 32 keys, numbers, atoms, local pids and ports, and ordinary
  references. Binaries, funs, native records, larger maps, pids, ports and references of other nodes, and references
  to resources such as ETS tables are left to the two passes.
- It fits into the free part of the heap, takes at most 256 words, and needs at most 64 places on the stack.
- The message carries no sequential trace token.

Messages to a running process are therefore copied as in OTP, into a fragment. A message that a process sends to
itself is normally not copied at all, in both runtimes.

## Counting the waiting messages once

There is a second place where OTP walks through the same data twice. `process_info(Pid, garbage_collection_info)` and
the trace events of garbage collections report `mbuf_size`, the memory in fragments. For a process with its messages
on the heap this includes the messages that still wait in blocks of their own, so the whole queue has to be read. OTP
builds the answer with one function that it calls twice, first for the size of the answer and then for the answer.
That is a common pattern in OTP and normally cheap, but here each call reads the queue.

The caller holds the main lock of the process, and nothing is added to this part of the queue in between. The sum is
the same both times, so Arinsal adds it up once and uses it for both.

## What a program can notice

Nothing but the time. The received term is the same, and so are the order of messages, garbage collections and trace
messages. Literals, the constants in the code of a module, are shared and not copied, as in OTP. A send costs the
same reductions: one for each 64 words of a message that is larger than that, and the pass has counted the words. The
parts of a message lie in another order on the heap, which no function shows.

## Measurements

AMD Ryzen 7 9700X (x86-64), one scheduler, medians of interleaved runs, cycles per round trip. "Two passes" is
Arinsal without this change. The machine was not idle, so small differences between cycles mean little.

| Message and answer | Two passes | One pass |
|---|---:|---:|
| a list of 100 integers | 4,865 | 3,769 |
| `gen_server:call/2` | 2,677 | 2,486 |
| a small tuple | 1,458 | 1,416 |

The gain grows with the message, as one would expect: a small tuple is measured quickly.

`process_info(Pid, garbage_collection_info)` for another process, per call, in user mode:

| Messages in the queue | Instructions: OTP | Arinsal | Cycles: OTP | Arinsal |
|---:|---:|---:|---:|---:|
| 0 | 5,924 | 2,134 | 1,217 | 369 |
| 10 | 6,144 | 2,268 | 1,254 | 385 |
| 10,000 | 405,002 | 261,476 | 120,347 | 61,217 |

## Summary

- The size of a term is only known after a walk through all of it, so OTP walks through each message twice.
- When the receiver waits, the room for the message is already there: the free part of its heap. The size is not
  needed to find a place, only to notice that the message does not fit.
- Arinsal copies depth first with a small stack and counts on the way. The top of the heap moves at the end, so an
  attempt can be given up at any time.
- The attempt ends after 256 words at the latest, which keeps a wasted one cheap.

## For those who change this code: limits and tests

The pass writes only between the top of the heap and its limit, and leaves one word free, as a reservation in OTP
does. It must not change anything else before it has succeeded: no reference count, no list of off-heap objects, no
header in the source. Every kind of term that would need such a change has to be refused. The words it counts must
be those that the measuring walk counts, because the reductions of the sender depend on them. The empty tuple is one
global literal and takes no words. A literal is kept as a pointer unless its module is being purged; then it is
copied like any other term.

The tests compare with OTP 29.1.1. For the copy: `copies`, `copies_off_heap`, `copies_large_heap`,
`copies_small_heap`, `copies_to_self`, `random_terms`, `reductions`, `hibernated` and `traced` in
`crates/vm/tests/process/process_hop_differential.rs`. For the sizes of a process with waiting messages:
`crates/vm/tests/gc/gc_info_msgq_differential.rs`.
