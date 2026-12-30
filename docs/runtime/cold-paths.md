# Rare branches out of the way

One message through a socket runs about 40,000 instructions of the runtime. They are spread over some 1,500 cache
lines of code, three times what the first instruction cache of a core can hold. Now the surprising part: half of
the bytes in these lines are never executed. They belong to branches for tracing, for closing a port, for a full
queue or a lost race, and they lie between the instructions that do run.

Each of these branches is needed. But the core has to fetch them along with the rest, because it reads memory in
lines of 64 bytes. This page explains how the code that nearly always runs is brought together, without changing
what it does. Three means are used: marks in the source, a different shape of two important loops, and a recorded
profile for the packaged build. The last sections are about faults of match specifications in OTP that are
corrected here, and about how far the position of a loop in memory can mislead a measurement.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Rare branches (*hot/cold splitting*) | a few marked with `ERTS_UNLIKELY` | marked on the paths of messages, monitors, ports, sockets and memory allocation |
| Loop that runs match specifications | an interpreter with 65 kinds of instructions | the same interpreter; what only trace patterns need is out of the way, and what is the same for all rows is looked up once |
| `ets:select/2`, 1,000 rows, 100 returned | 405,429 instructions | 235,111 instructions, 284,580 before |
| Loop that decodes terms | one for `binary_to_term/1` and for rows of compressed tables | the same code, compiled once for each of the two formats |
| Recorded profile (*profile-guided optimisation*) | build rules exist, switched off in 29.1.1 | used for the packaged build |
| Functions that the training does not call | | compiled as without a profile |
| Cost | | training runs when a package is built; one kind of match specification copies a variable twice |

## Marking what is rare

A compiler lays out the branches of a function more or less as they are written. It does not know that tracing is
nearly always off. Somebody has to tell it. Then it moves the rare branch to the end of the function, and the usual
case runs straight through.

OTP does this in some places. Arinsal does it in more, with `std::hint::cold_path()`. The harder question is which
branches deserve a mark. One could measure a program and mark what it does not use, but then the marks fit this
program and age with it. So a mark needs a reason in the *meaning* of the branch: an error, a lost race for a lock,
a switch that is off by default (tracing, profiling, microstate accounting), a priority alias, an exhausted time
slice, a port that is closed by force. A branch that is rare in one program and common in another, such as the type
of a term, has no mark as a rule.

Every test is still made. Results, the order of signals, reductions and trace events are the same.

The effect was measured with a TCP proxy (64 connections, 100 bytes) on an AMD Ryzen 7 9700X, per transaction, as
medians of three sessions with six windows of one second each. Two copies of one binary differed by up to 0.5 % in
cycles.

| | Schedulers | Before | After |
|---|---:|---:|---:|
| user cycles | 1 | 20,227 | 19,752 (−2.2 %) |
| user instructions | 1 | 39,453 | 39,162 (−0.7 %) |
| instruction cache lines loaded | 1 | 3,472 | 3,281 (−5.8 %) |
| user cycles | 4 | 28,099 | 27,536 (−2.0 %) |

Two percent is not much. How much is there to gain at all? A build whose blocks were ordered by a tool, from a
profile of the very programs that it was measured with, needed 10 to 16 % fewer cycles. So marks reach only a part
of it. We come back to the rest [below](#the-packaged-build).

## The loop of the match interpreter

In one place a few rare branches cost far more than their share. A match specification, as in `ets:select/2` or in
a trace pattern, is compiled to a small program, and a loop runs this program for each row of the table or each
traced call. The loop knows 65 kinds of instructions, in OTP as in Arinsal. Nearly all of them use the same three
pointers: to the program, to the term that is matched, and to the stack of the terms being built. The loop is fast
as long as these three stay in registers.

More than a quarter of the instructions occur only in trace patterns: `caller`, `return_trace`, `set_seq_token`,
`silent` and so on. A select never runs them. But they call into the tracing code, and a call needs registers. A
compiler that weighs all instructions alike then takes a register away from the loop. Depending on the build, one
of the three pointers was saved and loaded again around every guard, for the sake of code that did not run.

Four things are different from OTP:

- The 18 branches that belong to trace patterns are marked as rare.
- The pointer to the program moves once, at the end of an instruction. In OTP it moves with every word that is
  read, and the compiler then carried two copies of it.
- What is the same for all rows is looked up once for a scan: the program, the scheduler, and the process without a
  heap on which the program builds its terms. OTP looks them up for every row. This is done for `ets:select/2`,
  `ets:match/2`, `ets:match_object/2` and `ets:tab2list/1`, and for hash tables in `ets:select_count/2`.
- The number of an instruction is not checked. OTP stops the runtime with an error when it finds an unknown one.
  But a program comes only from the compiler inside the runtime, never from a user or a file, so the check cannot
  fail. Debug builds still make it.

User-space instructions per call on x86-64, release builds with a recorded profile. "Before" is the loop without
these four changes:

| | OTP 29.1.1 | Before | Now |
|---|---:|---:|---:|
| `ets:select/2`, 1,000 rows, 100 returned | 405,429 | 284,580 | 235,111 |
| the same, `ordered_set` | 468,735 | 444,213 | 395,182 |
| `ets:select/2`, 100 rows, 90 returned as new tuples | 70,746 | 62,193 | 45,641 |
| `ets:select_count/2`, 1,000 rows | 390,433 | 388,916 | 311,027 |
| `ets:match_object/2`, 1,000 rows, 10 returned | 280,524 | 162,588 | 129,385 |

The speed on arm64 was not measured. Results, errors, the order of rows, reductions, the words built on the heap
and all trace events are those of OTP, except in [four cases](#match-specifications-that-fail-in-otp) where OTP is
wrong.

## The loop of the term decoder

`binary_to_term/1` has the same problem on a smaller scale. A row of a `compressed` table is stored in a form close
to the external term format, but with some tags of its own. For example, an atom is its index in the atom table. OTP
decodes both formats with one loop that knows all tags. This is sensible, because nearly all of them are the same.

But the two inputs need different tags to be fast. In a row every atom is an index, so this case belongs in the
middle of the loop, and so does the empty map, for which rows have a [tag of their own](empty-map-literal.md) in
Arinsal. In bytes from outside the first practically never occurs and the second is an error. There, the two cases
only take registers from the others. So Arinsal compiles the loop twice from one source, with the format as a
constant (*function specialisation*). The loop for bytes from outside is without the two cases, and leaves an atom
by its index, which OTP accepts there too, to the function for rare tags. The pass before it, which checks all
lengths and counts the words of the term, is specialised in the same way. In OTP it asks a flag at run time.

Terms, errors and reductions are the same as with one loop. The price is a second copy of the loop in the program.
The table shows user-space instructions and time per call on an AMD Ryzen 7 9700X, for packaged builds, with times as
means of twelve link orders:

| | One loop | Two loops |
|---|---:|---:|
| `binary_to_term/1`, a small term | 1,313 instructions, 41.7 ns | 1,311 instructions, 40.9 ns |
| `ets:lookup/2`, a compressed row of five elements | 1,611 instructions, 57.9 ns | 1,540 instructions, 57.6 ns |
| `ets:tab2list/1`, for each such row | 98.4 ns | 98.6 ns |

So the gain is small, and it is on the side of `binary_to_term/1`. There the number of instructions is nearly the
same, but the loop has more registers for the cases that do occur. Rows need fewer instructions, and their time stays
the same: the link orders of one build differ by more than the two builds do.

## The packaged build

Marks and hand-made loops are for the places that we know. For all others there is a well-known method,
*profile-guided optimisation*. The runtime is built once with counters in it, runs a set of training programs, and
is built again with the counts at hand. The compiler then knows for every branch how often it was taken. OTP has
build rules for this, too, but they are switched off in 29.1.1. The packaged program of Arinsal is built in this
way, so a comparison of packages contains this advantage.

Per transaction of the same proxy, one scheduler, user mode, medians:

| | Plain release build | With the recorded profile | Blocks then reordered from a profile of the proxy itself |
|---|---:|---:|---:|
| taken branches | 3,823 | 1,931 | 1,609 |
| instruction cache lines loaded | 3,135 | 1,740 | 1,372 |
| issue slots left empty by instruction fetch | 106,005 | 67,325 | 64,311 |
| cycles | 18,895 | 13,955 | 13,724 (−2 %) |

The profile saves a quarter of the cycles. The last column shows what a tool that reorders the finished program
(BOLT) could still add. It is a bound and not a build to ship, because its layout was made from the program that it
is measured with. Made from the training programs instead, it gave 1.4 % at best, and nothing measurable on
machines whose processor cannot record branches. So the packaged program is not reordered.

### Functions the training does not call

The training programs exercise the core of the runtime: messages, processes, ports, sockets, tables. They call
about a quarter of the built-in functions. What does the compiler do with the others? It takes the count of zero at
its word. It makes these functions small instead of fast, does not inline the helpers that they use, and moves them
far away. `math:sqrt/1` and `binary:decode_unsigned/1` were slower in the packaged build than in a plain one, for
this reason alone.

But "not called in the training" does not mean "rare in a program". So the build script removes the records of all
functions that the compiler would treat as cold, and it compiles them as if there were no profile. GCC has an
option for the same purpose, `-fprofile-partial-training`.

One could call every built-in function in the training instead. That gave the same times for these functions, but
it damaged others. Rare branches inside frequently used functions now looked used, and the compiler inlined their
code. `binary_to_term/1` for a small tuple took 14 % more cycles, `maps:to_list/1` 6 % and `maps:remove/2` 5 %.
Besides, somebody would have to keep the list of functions complete.

User-space cycles per call, Ryzen 7 9700X, one core, medians of five rotated runs, the same sources in both builds:

| Function | OTP 29.1.1 | Whole profile | Without the records of unused functions |
|---|---:|---:|---:|
| `math:sqrt/1` | 26.7 | 28.6 | 23.3 |
| `math:pow/2` | 61.8 | 63.0 | 55.3 |
| `binary:decode_unsigned/1`, 7 bytes | 24.6 | 30.3 | 28.4 |

### Does this spread the busy code?

Functions without a record are no longer moved behind the others. One could fear that they now lie between the busy
ones. They do not: the linker first places the functions that call each other in the profile, and everything else
after them. In a load test of a PostgreSQL connection pooler, 99 % of the time in the runtime falls on functions
that start on 131 pages of 4 KB, and it was 137 with the whole profile. For the TCP proxy it is 76 pages instead of
77, and in both builds 89 % of the time falls on the first 0.6 MB of the code.

Two builds that differ only in this rule, made from one training run, are level:

| | Whole profile | Without the unused records | The second one, linked in another order |
|---|---:|---:|---:|
| proxy, 4 schedulers, transactions per second | 480,600 | 480,800 | 480,900 / 476,200 |
| user cycles per transaction | 18,230 | 18,220 | 18,260 / 18,380 |
| compiling four modules, cycles | 18.67 G | 18.78 G | 18.86 G / 18.93 G |

With one scheduler, a transaction of the proxy took 11,993 cycles with the whole profile, 12,095 in a copy of that
build, and 11,790 without the unused records, where a few library functions are faster as well. With four
schedulers the three builds took 18,857, 19,029 and 19,047 cycles, in the same order. Compiling four modules of the
standard library took 1 % more instructions than before, and 1.6 % fewer than OTP.

## When two builds of the same source differ

The counts of two training runs are never quite the same. So functions change a little in size, and those behind
them move in steps of 16 bytes. This should not matter, but for a short loop it does. The processor fetches
instructions in units of 64 bytes, and a loop that crosses the border of such a unit needs two of them for each
turn. Here the same machine code was linked four times, with one function moved. The numbers are cycles per call:

| Start of the function in its 64 bytes | 0 | 16 | 32 | 48 |
|---|---:|---:|---:|---:|
| `lists:subtract/2`, 100 and 10 elements | 1,884 | 1,994 | 1,956 | 2,126 |
| `maps:from_list/1`, 8 keys | 146 | 143 | 154 | 145 |

So a difference of up to 13 % in one function between two builds says nothing about a change, as long as the
instructions are the same. No position is best for all loops, and to align every function would not make every loop
fast.

Two more examples. The match interpreter jumps to its next instruction from one place, ten times for a row with a
guard. This place is 33 bytes long and crossed a border in half of the positions. `erlang:raise/3` walks the stack
slot by slot to find the `catch`, in a loop of 42 bytes. The table has thousand cycles for `ets:select/2` over
1,000 rows, and cycles for `erlang:raise/3` inside a `try`, as means of two and of six builds for each position:

| Start of the function in its 64 bytes | 0 | 16 | 32 | 48 |
|---|---:|---:|---:|---:|
| `ets:select/2`, before the changes above | 70.0 | 70.3 | 77.4 | 78.4 |
| `ets:select/2`, with the first three of them | 66.3 | 71.9 | 65.8 | 68.1 |
| `erlang:raise/3` | 79.3 | 81.9 | 80.7 | 78.6 |

What alignment can do is to make builds comparable. Twelve builds with their functions in different order differed
by up to 17.6 % in `ets:select/2` before the changes above, and by 11.6 % with the first three of them. With all
functions at borders of 64 bytes it was 3.3 % and 4.5 %.

One loop was so sensitive that it was changed. To load a module, the runtime looks for processes that still run its
old code, and passes over all slots of the process table for this, by default more than a million and nearly all of
them empty. One turn of the loop used to test eight slots, a cache line. It now tests 32, and the position hardly
matters any more. Thousand cycles for loading a module with 40 functions, the same build linked four times:

| Start of the scan in its 64 bytes | 0 | 16 | 32 | 48 | OTP 29.1.1 |
|---|---:|---:|---:|---:|---:|
| 8 slots per turn | 1,814 | 1,809 | 1,531 | 1,529 | 5,159 |
| 32 slots per turn | 1,542 | 1,559 | 1,534 | 1,536 | |

## Match specifications that fail in OTP

Four kinds of match specification return a wrong result in OTP 29.1.1 or end it with a segmentation fault. Arinsal
returns what the specification says. All four are rare, and three of them concern maps that are built by the
specification.

**A map whose keys become equal.** Take `#{'$2' => '$1', k => '$3'}` and a row with `k` in the second place. Both
keys are now `k`. OTP builds the map with room for all keys, sorts it, and drops the equal ones. But it moves too
few words when it drops a key, so the map can have one key twice and lose another. It also leaves the unused words
at the end as they are, and a later garbage collection can read them as terms. Arinsal moves all words, and one
header makes the unused ones an object without terms. The last of the equal keys counts, as in a map literal.

**A map with constant keys that change their order when they are computed.** An example is `#{3 => '$1', {const, 2}
=> '$2'}`. The compiler puts the keys into the program as one tuple. The body of an `ets:select/2` copies the tuple
for each row, but a guard and a trace pattern do not. There, sorting the map changes the program itself, and from
the second row on the keys belong to other values. Arinsal uses the tuple of the program only if its keys are in
order, and builds a new one for each map otherwise.

**A map of more than 32 keys, all constant, with a tuple in a key.** In `#{{const, {a}} => 1, ...}` the key means
`{a}`. A map of this size stores a key by its hash, and `{const, {a}}` has another hash than `{a}`. OTP replaces
the keys in place, so they lie where nobody looks for them, and `map_get/2` does not find them. Arinsal builds the
map from the computed keys, for each row.

**A variable that a condition may skip.** This one needs no maps: `ets:fun2ms(fun({K, V}) -> {V, K > 5000 andalso
is_list(V)} end)`. The body copies a variable out of the table where it is first used, and later uses take the
copy. The last element of a tuple is computed first, so here the first use of `V` is behind `andalso`. If `K` is
too small, this use is skipped and there is no copy. The result then holds a pointer into the table, where the row
can be deleted at any time. In Arinsal only the first operand of `andalso` and `orelse` counts as always computed,
and a use after the condition copies again.

The last correction has a price. In rows where the condition does not skip the variable, it is copied twice. For
100 rows `{K, _, V}` with a list of two elements as `V`, of which 50 are skipped, a select of `{V, K > 50 andalso
is_list(V)}` takes 90,504 instructions. It was 66,371 without the missing copies, and OTP takes 86,054 without
them.

## Summary

- Code that does not run still costs, if it lies between code that does. Rare branches are marked, by their meaning
  and not by a profile, and move to the end of their function.
- The interpreter of match specifications keeps its three pointers in registers, because the instructions of trace
  patterns are out of the way, and it looks up once what is the same for all rows.
- The decoder of terms is compiled once for bytes from outside and once for rows of compressed tables, so neither
  carries the special cases of the other.
- The packaged build uses a recorded profile. Functions that the training does not call are compiled as if there
  were none.
- The position of a short loop in memory can change its time by 13 %. Such a difference between two builds means
  nothing if the instructions are the same.
- Four kinds of match specification that return a wrong result in OTP, or crash it, work.

## For those who change this code: the tests

`crates/vm/tests/ets/ets_random_specs.rs` compares 3,000 random match specifications with OTP 29.1.1, for tables of
all types, lists of rows and the arguments of traced calls.

OTP is no reference for maps that it builds wrongly. `ets_map_expressions.rs` therefore compares random map
expressions with a model, in bodies, guards, `ets:match_spec_run/2` and trace messages, also in parallel, and looks
up every key of large maps. `maps_with_equal_keys_survive_a_collection` and
`a_variable_behind_a_condition_is_copied_by_its_next_use` in `ets_select_gc.rs` collect garbage after such a
select.

`malformed_and_record_inputs_match_otp` in `crates/vm/tests/bifs/external_decode_trap.rs` compares atoms by their
index and broken input with OTP, and `a_changed_byte_is_refused_wherever_the_slices_end` in the crate `external`
ends the first pass at every possible place.

The scan of the process table is covered by `crates/vm/tests/bifs/processes_next_differential.rs`, which walks a
table with gaps in batches of 1 to 4,000 processes. The profile is recorded and filtered in
`tools/release/build_pgo.sh`. One function of the match interpreter is marked although its reason is only that few
patterns use it: the comparison with a reference, whose call takes registers of the loop.
