# Slot pair moves in the x86 JIT

On x86-64 the JIT keeps X and Y registers in memory slots. Many instructions move two of them at once: `[H | T]` reads two slots, matching a cell or a tuple writes two, and argument shuffles before a call move neighbours together. OTP 29.1.1 moves two adjacent words with one 16-byte load (`vmovups`, or `vpermilpd` when they swap places) and one 16-byte store, which is half the instructions. Arinsal moves each word with its own 8-byte load and store, which is quicker when the words were written a moment ago.

## Why

A load that follows a store to the same address takes its value from the store queue, before the store reaches the cache. This works when one store covers the whole load. Two slots that were just written by two 8-byte stores do not satisfy a 16-byte load: the load waits until both stores have left the queue, which costs more than ten cycles.

BEAM code meets this case all the time, because a value is usually written to its slot a few instructions before it is moved, stored in a term or passed on. In a loop that collects 64-byte tokens with `[C | Acc]`, the wait was about 40 % of all cycles.

The wait also occurs when a term is matched right after it was built, as in `{A, B} = f(X)` or an accumulator `{Sum, Count}`, and when a fun is called right after it was created. Its fields were written one at a time.

## Observable differences

None in results, exceptions, reductions, heap use or trace events. Native code grows by about 1.5 %, so the machine-code offsets that a crash dump prints after a function name (`erl_eval:do_apply/7 + 604`) are not the ones OTP prints.

## Which moves

| Instructions | OTP 29.1.1 | Arinsal |
|---|---|---|
| Two moves between adjacent slots, `swap` | 16-byte load and store | both words are read, then both are written |
| List cells, tuples, small maps, fun environments | 16-byte load and store for each adjacent pair | one word at a time |
| `get_list`, two adjacent tuple elements | 16-byte load and store when the destinations are adjacent | two loads, then two stores |
| Entering a fun with captured values | 16- to 64-byte copies | one word at a time |
| Copying a tuple for a record update | 16- to 64-byte copies | unchanged |

Word moves also work with the JIT's register cache, which remembers the slots whose values are still in a machine register. A 16-byte move cannot use it. After a word move both values stay available to the next instruction, and a slot that is already in a register is stored from it without a load or a copy. The [tier-2 JIT](tier2-jit.md) uses word moves for the values it leaves in slots.

Record updates keep the wide copy. Word copies of 6 and 12 element tuples made no measurable difference there and added instructions.

On arm64 the moves are those of OTP. It keeps X0 to X5 in machine registers and loads neighbouring slots with `ldp`, which reads two 8-byte words.

## Measured effect

Ryzen 7 9700X (Zen 5), one core, medians of five rotated runs, user-space cycles. Before and after differ only in this change.

| Benchmark, per element | erts 29.1.1 | Before | After | Instructions before | Instructions after |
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

| Library function | Unit | erts 29.1.1 | Before | After |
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

`ls_bad_status2.stli_other` counts loads that had to wait for an older store. Per element, start-up of the node included:

| Benchmark | erts 29.1.1 | Before | After |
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
