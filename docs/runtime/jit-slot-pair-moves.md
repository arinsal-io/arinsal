# Slot pair moves in the x86 JIT

A function returns `{ok, A, B}` and its caller matches the tuple at once. In a loop that does only this, one turn
takes 126 instructions and 63 CPU cycles. With two instructions *more* it takes 27 cycles. The additional
instructions replace wide moves, which copy two values at a time, by moves that copy each value alone.

This page explains why the processor waits in such code, and when a wide move is the wrong choice.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Copying two neighbouring values | one load and one store of 16 bytes | two loads and two stores of 8 bytes |
| Instructions for a pair | 2 | up to 4, fewer if a value is still in a register |
| If the values were just written one by one | the load waits for both stores, more than ten cycles | each load gets its value from the store (*store-to-load forwarding*) |
| Memory | | native code about 1.5 % larger |
| Return `{ok, A, B}` and match it | 61.8 cycles | 26.6 cycles |
| Cost | | more instructions, and no gain where the values are old |

## Slots

Erlang functions work with X and Y registers. On x86-64 there are not enough machine registers for them, so the JIT
keeps them in memory, in *slots* of 8 bytes that lie next to each other. Very many instructions move two values at
once. Building a list cell `[H | T]` or a tuple reads neighbouring slots, matching one writes them, and before a
call the arguments are put in order.

OTP's JIT uses the vector instructions of the processor for this. One load takes 16 bytes, one store puts them down
again, and a special form exchanges the two halves on the way. That is half the instructions and shorter code. For
values that have been in memory for a while it is a good solution.

## Why a wide load has to wait

A store does not go to the cache at once. The processor puts it into a queue, the *store queue*, and goes on. If a
later load wants the same address, the cache still has the old value. So the load looks into the queue, and takes
the value from there if it can. This is *store-to-load forwarding*, and it is nearly as fast as a read from the
cache.

It works when a single store in the queue covers everything that the load wants. Look at the tuple of our example:

```text
the callee builds the tuple          store A  ->  [ 8 bytes ]
                                     store B  ->              [ 8 bytes ]

the caller matches it, OTP           load     ->  [        16 bytes     ]    two stores: wait

the caller matches it, Arinsal       load A   ->  [ 8 bytes ]                one store: forwarded
                                     load B   ->              [ 8 bytes ]    one store: forwarded
```

No single store contains what the wide load wants. It has to wait until both have left the queue and are in the
cache, and that costs more than ten cycles.

In compiled Erlang code this is the normal case. Values are computed one at a time and written one at a time, and a
few instructions later they are moved, stored in a term, or passed on. It also happens to an accumulator such as
`{Sum, Count}`, and to a fun that is called right after it was created. In a loop that collects tokens of 64 bytes
with `[C | Acc]`, about 40 % of all cycles were spent waiting in this way.

## Two narrow moves

Arinsal reads both words and then writes both. Reading first is important, because source and destination may
overlap, as when two slots exchange their values.

There is a second advantage. The JIT remembers which slots have their value in a machine register as well (a
*register cache*, which OTP's JIT has too). A value in a vector register is of no use to the next instruction, so a
wide move neither profits from this cache nor fills it. A narrow move does both. If the value is already in a
register, the load is not needed at all, and after the move both values are at hand. This is why the loops below
need only a few more instructions for each element, in most of them 2 to 6.

These instructions use narrow moves:

| Instructions | OTP 29.1.1 | Arinsal |
|---|---|---|
| Two moves between adjacent slots, exchange of two slots | 16-byte load and store | both words are read, then both are written |
| List cells, tuples, small maps, fun environments | 16-byte load and store for each adjacent pair | one word at a time |
| Matching a list cell, two adjacent tuple elements | 16-byte load and store when the destinations are adjacent | two loads, then two stores |
| Entering a fun with captured values | copies of 16 to 64 bytes | one word at a time |
| Copying a tuple for a record update | copies of 16 to 64 bytes | unchanged |

The [tier-2 JIT](tier2-jit.md) uses narrow moves as well, for the values that it leaves in slots.

## Where the wide move stays

The copy of a tuple for a record update is still done with wide moves. For tuples of 6 and 12 elements, narrow ones
made no measurable difference and only added instructions.

On arm64 nothing had to be changed. OTP's JIT keeps X0 to X5 in machine registers there, and it moves neighbouring
slots with an instruction that reads two separate words of 8 bytes.

## What a program can notice

Only the time. Results, exceptions, reductions, heap use and trace events are those of OTP. Native code is about 1.5
% larger, so the offsets that a crash dump prints after a function name (`erl_eval:do_apply/7 + 604`) are not those
of OTP.

## Measurements

AMD Ryzen 7 9700X (x86-64), one core, user-space cycles, medians of five rotated runs. "Before" is Arinsal with the
wide moves of OTP.

| Benchmark, per element | OTP 29.1.1 | Before | Now | Instructions before | Instructions now |
|---|---:|---:|---:|---:|---:|
| return `{ok, A, B}` and match it | 61.8 | 63.2 | 26.6 | 125.7 | 127.7 |
| match a tuple just built | 86.1 | 86.9 | 29.9 | 124.7 | 130.6 |
| match a list cell just built | 42.0 | 43.0 | 15.4 | 84.7 | 88.1 |
| `lists:foldl/3` with a tuple accumulator | 29.7 | 29.8 | 16.0 | 90.8 | 92.8 |
| arguments moved through Y registers | 59.1 | 59.0 | 20.9 | 103.5 | 105.5 |
| create a fun and call it | 53.8 | 55.2 | 26.4 | 122.6 | 125.2 |
| call a fun with four captured values | 29.7 | 30.1 | 13.5 | 73.7 | 81.7 |
| build and match a two-key map | 44.6 | 47.3 | 26.3 | 125.9 | 129.9 |
| `lists:zip/2` | 42.0 | 41.8 | 23.0 | 83.5 | 88.5 |
| split a binary into 16-byte tokens | 46.8 | 43.1 | 30.0 | 138.3 | 137.8 |
| split a binary into 64-byte tokens | 43.3 | 35.5 | 20.9 | 92.0 | 93.1 |
| scan a binary into a list | 31.4 | 15.6 | 14.7 | 67.6 | 67.6 |
| record update, 6 elements | 52.7 | 54.4 | 34.1 | 142.6 | 145.3 |

| Library function | Unit | OTP 29.1.1 | Before | Now |
|---|---|---:|---:|---:|
| `Enum.join/2`, 100 strings | byte | 15.2 | 11.7 | 9.8 |
| `lists:zip/2`, 100 elements | call | 4,909 | 4,844 | 3,000 |
| `lists:sort/1`, 10,000 elements | call | 3,116,359 | 3,154,152 | 3,013,349 |
| `json:encode/1`, 1 kB | call | 23,472 | 22,561 | 18,194 |
| `JSON.encode!/1`, 1 kB | call | 29,243 | 25,211 | 22,789 |
| `json:decode/1`, 1 kB | call | 35,138 | 32,420 | 32,080 |
| `Map.put/3`, 8 keys | call | 163.8 | 149.5 | 136.3 |
| `lists:map/2`, 100 elements | call | 2,600 | 2,585 | 2,697 |
| `lists:foldl/3`, 100 elements | call | 1,065 | 1,035 | 1,059 |

In library functions the gain is smaller than in the small loops, because they do other things too. `lists:map/2`
and `lists:foldl/3` came out 4 % and 2 % slower. They execute the same number of instructions as before, only at
other addresses.

The processor has a counter for loads that had to wait for an older store (`ls_bad_status2.stli_other`). It confirms
the explanation. The table shows its value per element, with the start of the node included:

| Benchmark | OTP 29.1.1 | Before | Now |
|---|---:|---:|---:|
| return `{ok, A, B}` and match it | 3.6 | 3.9 | 0.6 |
| match a tuple just built | 2.5 | 2.8 | 0.6 |
| match a list cell just built | 1.3 | 1.5 | 0.4 |
| `lists:foldl/3` with a tuple accumulator | 2.4 | 6.6 | 4.3 |
| arguments moved through Y registers | 3.5 | 3.5 | 0.1 |
| create a fun and call it | 1.3 | 1.9 | 0.7 |
| build and match a two-key map | 2.4 | 2.9 | 1.0 |
| `lists:zip/2` | 3.7 | 4.3 | 2.1 |
| split a binary into 16-byte tokens | 2.5 | 3.2 | 0.7 |
| split a binary into 64-byte tokens | 2.4 | 2.7 | 0.5 |
| scan a binary into a list | 2.5 | 0.9 | 0.7 |

The loop with a tuple accumulator still has 4.3 waiting loads for each element, more than in OTP. We do not know
where they come from.

## Summary

- A load can take its value from a store that has not reached the cache yet, but only from a single store that
  covers it.
- Compiled Erlang code writes values one by one and moves them soon after. A load of two values at once then has to
  wait for more than ten cycles.
- Arinsal moves each value alone. This takes a few more instructions and makes many small loops about twice as fast.
- For copies of older data the wide move is the better one, and it stays in record updates.

## For those who change this code: hints and tests

An instruction that takes two adjacent slots has to read both before it writes the first, for every relation of
sources and destinations: consecutive, reversed, overlapping, and the same slot twice.
`crates/vm/tests/beamasm/jit_slot_pairs.rs` compares all of them with OTP, with the values in the register cache and
with an empty cache.

The tests of the JIT that compare its code with that of OTP know the difference:
`crates/beamasm/src/x86/instr_common/tests.rs` for single instructions and
`crates/vm/tests/beamasm/x86_module_dump.rs` for whole modules.
