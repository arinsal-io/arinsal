# Tier-2 JIT

This function adds up a list:

```erlang
sum([H | T], Acc) -> sum(T, Acc + H);
sum([], Acc) -> Acc.
```

For each element OTP's JIT executes 36 machine instructions. The addition is one of them. Most of the others ask
questions that were answered a moment ago, or move values between the processor and memory. After such a loop has
run for about 10 milliseconds, Arinsal compiles it a second time, and then an element takes 12 instructions.

This page explains what the second compiler knows that the first one does not, and how the program keeps behaving as
in OTP when it is traced, reloaded or fails in the middle of such a loop.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Compilers in the runtime | one, BeamAsm: each BEAM instruction becomes a piece of machine code (*template JIT*) | the same for all code, and an optimising compiler for hot functions (*tiered compilation*) |
| When | when a module is loaded | when a function has run for about 10 ms, on a thread of its own |
| Finding hot functions | | sampling at the end of time slices, no counter in the code |
| Unit of compilation | one instruction, some fixed groups | one function, as a graph in *SSA form* |
| Types | those that the Erlang compiler wrote into the file | those that the code itself proves (*abstract interpretation*), and assumptions about types and ranges, tested once before a loop (*loop predication*) |
| Registers | X and Y registers, on x86-64 slots in memory; a cache for the last ones | one pass over the whole function (*linear scan*), 8 machine registers on x86-64, 12 on arm64 |
| Unusual cases | in the same code | back to the code of the first compiler (*deoptimisation*) |
| Memory | | compressed parts of each BEAM file, the optimised code and its tables |
| Sum of a list, for one element | 36.1 instructions | 12.2 instructions |
| Cost | | compile time on another core; nothing gained in loops that mostly call other functions |

## Why the first compiler cannot do better

OTP's JIT turns each BEAM instruction into machine code while the module is loaded. This has great advantages.
Loading is fast. All instructions follow the same rules: the values are in the BEAM registers, and each instruction
tests the types it needs, unless the file has told it that a test is not necessary. So at every instruction the
program can stop, be traced, fail, or go on.

A loop pays for these rules at every turn. For one element our `sum/2` loads the list from its slot, tests that it
is a cell, loads head and tail, tests that the element and the sum are small integers, adds them, tests for an
overflow, stores the sum and the tail into their slots, counts a reduction, and jumps. The sum was a small integer
after the last turn, and nothing has happened to it since. But the instruction that adds does not know what happened
before it.

A compiler that looks at the whole loop would know. It needs much more time, though, and most functions of a program
run so rarely that this time would never come back. Java and JavaScript have the same problem, and their virtual
machines solve it with *tiered compilation*: a quick compiler for everything, and a thorough one for the little code
in which the program spends its time.

Arinsal does this too. The code of the second compiler is called a *region* here, because it stands in for a part of
the function. The code of the first compiler stays in place, and the region hands over to it whenever something
unusual happens. All this works with unmodified `.beam` files, on x86-64 and arm64.

## Finding the hot functions

Which functions are worth it? Many virtual machines count calls and loop turns with instructions in the code. Then
every function pays for the counter, also those that never get hot.

The BEAM offers something cheaper. When a process has used up its time slice, its scheduler knows the function in
which it stopped. This is a sample of where the time goes, and it costs the running code nothing. The scheduler
notes the function in a ring of 64 entries, and the notes are counted in batches, next to the loaded module. If the
ring is full, the oldest note is lost, which does not matter for a sample.

A note stands for about 40 microseconds of running time. A function with 256 notes, or about 10 ms, goes to the
compiler thread. That is ten times as long as a request costs. Most hot functions of a large program do not get a
region, because they mostly call others and have no work that a region could remove. The limit keeps the cost of
trying them below a tenth of their running time.

The compiler thread then loads the module once more, up to the point where the loader has chosen its instructions,
from a [compressed copy of the loader's input](resident-memory.md). All waiting functions of a module are served by
one such pass.

## What the compiler sees

The function becomes a graph of blocks in *static single assignment form* (SSA): each value has exactly one
definition, and where paths meet, a *phi* chooses between the values that they bring. Reading and writing BEAM
registers disappears in this form. What is left are the values and the operations on them. For `sum/2` it looks like
this:

```text
before:  is Acc0 a small integer?              no  -> leave
loop:    L   = phi(L0, T)
         Acc = phi(Acc0, Sum)
         count a reduction, all used up?       yes -> leave
         is L a cell?                          no  -> the second clause
         H = head of L,  T = tail of L
         is H a small integer?                 no  -> leave
         Sum = Acc + H, overflow?              yes -> leave
         back to loop
```

The test of `Acc` has moved out of the loop, and nothing is stored in memory any more. The tests that remain are
needed, since each element is new and each sum can overflow. Two questions follow. How does the compiler know that
`Acc` needs no test? And what exactly does "leave" mean?

## How types are known

Each value has a *fact*: any term, a small integer in some range, a cons cell, a tuple of some size, and so on. A
fact comes from the code itself:

- from a test that was passed, on the paths behind it: behind `N > 0`, a small integer `N` is at least 1;
- from an operation that did not raise, for the terms it needs;
- from a constant, or from the result of an operation: `X rem 10` is between -9 and 9, and an element of the
  constant tuple `{10, 20, 30}` is between 10 and 30, whatever the index is.

Many compilers for dynamic languages observe the running program instead, and speculate that it goes on in the same
way. Facts of the kind above are always true and need no check of their own. In Erlang there are many of them,
because clauses and guards test types all the time.

A loop needs more care, since its values depend on themselves. `Acc` is a small integer in this turn if it was one
in the last. The compiler starts with what enters the loop and repeats the pass over the body. Integer ranges that
keep growing are widened after a few rounds, so that this ends, and one more pass makes them as narrow as the body
allows. This is *abstract interpretation with widening and narrowing*.

What enters the loop is often unknown, like the first `Acc`, which comes from the caller. Here the region makes an
*assumption*. Every way back to the head of the loop brings a small integer. So if the first `Acc` is one too, all
are. The region tests this once, before the loop, and leaves if it does not hold. It assumes only types that every
way back really gives.

With the facts, a test whose answer is known is removed, a branch that is always taken becomes a jump, and an
addition that cannot overflow loses its overflow check.

### Ranges that only the caller knows

One kind of fact is still missing: the range of an argument. Take a loop that translates numbers with a constant
table of 128 elements, of which the caller chooses a part:

```erlang
translate([X | L], Offset, Acc) ->
    translate(L, Offset, [element((X band 63) + Offset, ?TABLE) | Acc]);
translate([], _, Acc) -> Acc.
```

`X band 63` is between 0 and 63, but nothing in the code says how large `Offset` is. So the sum could overflow, and the
index could miss the table. Both would have to be tested for each element, although `Offset` never changes.

The loop itself tells which offsets need no test, however. With one from 1 to 65, the index is between 1 and 128
whatever `X` is. So the region assumes this range, and tests it once before the loop, in the place where it tested the
type. In the loop both tests are gone. In compilers for Java this is known as *loop predication*.

The compiler looks for two such uses of a value:

- **An index with an offset that stays the same**, as here, also with `-` and with several sums in a row. The range is
  the one in which every index hits the tuple. If there is none, because the table is too small for all values of `X`,
  nothing is assumed.
- **A counter that is counted down.** `N - 1` could overflow for the smallest small integer. If `N` starts at zero or
  above and the loop ends at zero, it never gets there, so the region tests that it starts there.

As with types, every way back to the head of the loop must prove the range from the range. A loop that ends at zero but
subtracts 2 does not, because it can pass zero, and then only the type is assumed. The compiler does not invent a range
from the values that it has seen, and it does not take one from the BEAM file.

### The cost of facts

The facts at a block are those of the block before it and what the branch between them adds, so the blocks share
them in a persistent map. The memory of a compilation grows with the length of the function and not with its square:
a function of 3,000 statements takes 40 MB, for a tenth of a second.

## Types in the BEAM file, and why they are not trusted

The Erlang compiler knows types too. It writes into the file that a value is, for example, "an integer from 0 to
64". It would be natural to start from these. Tier 2 does not use them as facts, because in OTP 29.1.1 some of them
are wrong.

The compiler makes a mistake in the range of `bor`. For `(X rem 2 - 16) bor 16` it writes "-15 at most", and the
value is -1 when `X` is -1. Every sum, product or negation made from the value inherits the mistake. Whole types can
follow from it too. When a value is "a tuple or an integer up to -15" and is found equal to one that is "a tuple or
an integer from -10 to 5", the compiler concludes that both are tuples, and they are both -1. A tuple or a list is
lost in the same way: the compiler takes `{V}` and `{W}` for different when the ranges of `V` and `W` do not meet,
so it can write "an atom or a map" for the tuple `{-1}`. The file does not show which entries are concerned.

OTP mostly uses the types to leave out checks and still compares such values at run time, with the right result. A
region that decided the comparison by the type would give a wrong one, without any error. That is why tier 2
computes its ranges itself.

But not using the wrong types is not enough. The first compiler uses the types as OTP does, and some of its results
depend on them. `X rem 8` and `X div 8` are computed with a mask and a shift when the file says that `X` is not
below zero. (On arm64 this is also so for a product plus a number that is said to be above zero.) Some tests are
answered by them as well. An integer too large for one word is taken to be less than 5 without a look at its sign
when the file says "-7 at most", and what is "an atom or a tuple" is an atom when it is not a pointer. When the file
is wrong, so is the answer, in OTP too. A region that found the right one there would go on to code that OTP never
reaches with this value, and that code may rely on the same wrong type. One such program stopped the node.

So there is one rule: wherever the first compiler's code reads a type of the file to give an answer, the region
tests that the value has one of the types that the file names, and leaves for the first compiler's code if not. The
rule does not ask how the type became wrong. A function gives the same result before and after it gets a region, and
it is the result of OTP. A region that leaves too often because of this is removed again, as with any other test
that fails.

One answer of OTP is wrong with correct types: when the file says that a value is "a list or an integer", `=:=`
finds two equal integers unequal if they are too large for one word and stored in two places. This one is corrected
in Arinsal. Both compilers compare the two integers, as OTP does where the file says nothing.

This caution costs little. What the file states and the code does not prove is mostly the range of an argument, and
where a loop gains from one, the region [tests it before the loop](#ranges-that-only-the-caller-knows). The loops of
`base64:encode/1` need the most such ranges among the functions measured. For a list they take 37 % fewer instructions
than in OTP.

## Leaving a region

A region contains only the usual cases. It has type tests, comparisons, arithmetic on small integers, access to
lists and tuples and their construction, functions that are allowed in guards, matching and building of binaries,
and tail calls. It leaves at an operation that it does not contain, such as a call of another function whose result
is needed, a call of a fun, `receive`, or arithmetic with floats. It also leaves at a value of an unexpected type,
at an overflow into a large integer, and when the reductions are used up.

Leaving must be possible in the middle of the work, and the first compiler's code must be able to go on as if the
region had never been there. For this, some places in the graph are *re-execution points*: the entry, the head of a
loop, the place after each operation that has an effect, and places where paths with different effects meet. A point
records which value every live BEAM register has there, the frame, and the count of reductions. Between two points
all operations are *pure*, so they can be done twice without harm.

```mermaid
sequenceDiagram
    participant R as Region
    participant F as Code of the first compiler
    Note over R: point: head of the loop, L = [3, x, 5], Acc = 10
    R->>R: 3 is a small integer, Sum = 13
    Note over R: point: head of the loop, L = [x, 5], Acc = 13
    R->>R: x is no small integer
    R->>F: X0 = [x, 5], X1 = 13, reductions as at the point
    F->>F: begins the turn again
    F->>F: 13 + x raises badarith, as in OTP
```

The way out puts every live value into the BEAM register that the point names, corrects the count of reductions, and
jumps to the first compiler's code of that point. This is known as *deoptimisation*, and Graal and V8 record their
points in a similar way.

The great advantage is that there is one implementation of everything unusual. The first compiler's code raises the
exception, creates the large integer, or gives up the time slice. So the stack trace, the reductions, the size of
the stack and the moment of a collection are those of OTP. A region does two things itself, a garbage collection and
the `badarith` of an addition. For both it calls the same functions of the runtime, with the address of the first
compiler's instruction.

At the end of a time slice our loop gives up the processor in the code of the first compiler. When the process runs
again, the next call of `sum/2` leads through the entry of the function into the region again.

If a region leaves too often, it does harm. Each region counts its entries, and the exits that were not planned. If
in 1,024 entries more than one in eight ends in such an exit, the region is removed, and the function is compiled once
more with fewer assumptions: first without those about ranges, and if that is left too often as well, without any. So
a caller with unusual offsets does not cost the loop its types. If the region without assumptions is left too often
too, the function stays with the first compiler's code. The end of a time slice does not count.

## Loops

With the graph, three classic improvements of loops are possible:

- **A self tail call is a jump** to the head of the loop. The test at the head is repeated at the end of the body,
  so a turn has one jump and not two (*loop rotation*). A call `?MODULE:sum(T, Acc)` may lead to a new version of
  the module, so there the region tests at each turn that it still leads to this function.
- **A value that replaces an argument** is computed at the end of the body. Then the old value is dead, the new one
  can take its register, and the jump back moves nothing.
- **Recursion that builds a list is a loop as well** (*tail recursion modulo cons*, as in OCaml).
  `f([H | T]) -> [H * 2 | f(T)]` pushes a frame for each element and builds the list on the way back. The region
  allocates the cell of an element as soon as its head is known, and fills in the tail with the next cell. A cell
  takes the same two words that the frame would have taken from the stack, so garbage collections happen at the same
  element. If the region has to be left in the middle, the frames are rebuilt from the cells. This works when
  nothing but the cell is built after the call and no other function is called on the way down.

Calls of other functions remain calls, and no function is merged into another. Between modules this would need
further checks, since each module can be replaced alone.

## Registers

BEAM registers are only names, and on x86-64 the first compiler keeps them in memory. The region assigns machine
registers in one pass over the blocks, in the order in which the code is written. A *linear scan* of this kind is
common in compilers that have little time, for example in V8 and Go. *Graph colouring* finds better solutions but
needs much more time.

A value for which no machine register is free is stored in a BEAM register that no other live value uses at that
time. Where paths meet, the first one decides which values are in registers, and the others follow with a parallel
move. An operation that may call the runtime saves only what is still needed, and one that calls it only in a rare
case saves nothing on the usual path.

Small integers keep their tag in registers. Addition and subtraction work on tagged words with at most one more
instruction, and nothing has to be converted when the region is left.

## Heap and binaries

**One heap check for a stretch of code.** All terms that are built between two re-execution points are paid for by
the first check. If it fails, the region collects only when OTP's own check at that place would fail too. Otherwise
it leaves, and the first compiler's code does its checks one by one. So a collection happens where OTP does it.

**The position in a binary** stays in a register while a loop reads the binary. OTP's code loads it from the match
context and stores it there again for each match. The region writes it back when it is left, when the match context
is handed on, and after a step whose length is not known before. A position that is only needed when a clause fails
is not computed on the way that succeeds. The match is started once, before the loop.

Fields that follow each other are read with one load of up to 64 bits, as in OTP. Appending to a binary uses [the
same fragment](binary-append.md) as the first compiler's code.

## When a region is worth it

A region is not always better. It has an entry, it counts, and sometimes it tests what the first compiler does not
test because of a range in the file. So before it is installed, the compiler compares both versions along each path
that the hot code repeats: what the region removes, and what it adds. It is installed only if it removes work on one
of these paths and adds none on any of them. If the graph alone shows that nothing can be gained, no code is
generated at all.

To install it, every scheduler first executes an instruction barrier after the region was written. Then all
schedulers [stand still for a moment](code-changes.md) while the entry of the function is changed to lead to the
region. From then on a call of the function costs one additional jump.

## Tracing and code loading

Whoever traces a function wants to see every call, and a region has no place for a trace message. So a breakpoint of
any kind (local call trace, `call_count`, `call_time`, `call_memory`, meta trace) removes the region first, and so
does a NIF that replaces the function. `erlang:trace_pattern/3` returns when no process runs in the region any more,
so every call after that is traced. A global call trace needs nothing removed. A region calls exported functions
through the same entry as other code, and the trace is there.

A region belongs to one loaded version of a module. New code is entered through exports as usual, and a purge also
looks for processes that wait in a region.

Modules compiled for the debugger or for coverage, native functions and functions with breakpoints are not compiled
a second time.

## What a program can notice

Results, exceptions with their stack traces, the order of effects, trace events, and the points of garbage
collection are those of OTP. Addresses inside a region resolve to the function and line of the original code, so
`process_info/2`, crash dumps and `system_monitor/2` name them as in OTP.

What differs:

- A region charges at most the reductions that OTP charges, so `reductions` can be lower.
- The profilers of OTP (`tprof`, `eprof`, `cprof`, `fprof`) are based on tracing, which removes the regions of the
  traced functions. Their results are complete, but they show these functions without a region.
- `perf` with `+JPperf` shows a region under a name of its own.
- A module keeps the parts of its file that the second compiler needs, compressed. Each function has a small record
  and each scheduler its ring of notes. Regions and their tables count as code in `erlang:memory(code)`. An idle or
  short program does not compile anything twice.

### Regions in `perf`

`+JPperf` works as in OTP, on Linux: `map` writes `perf-<pid>.map`, `dump` writes `jit-<pid>.dump` with the code and
its source lines, `true` writes both and turns frame pointers on. The names are those of OTP. A region is an
additional entry, `lists:foldl/3-Optimized` next to `lists:foldl/3`, written before a process can enter it:

```sh
perf record -k mono -- erl +JPperf true
perf inject --jit -i perf.data -o perf.jitted.data
perf report -i perf.jitted.data
perf annotate -i perf.jitted.data 'lists:foldl/3-Optimized'
```

- To add a region to its function in a flame graph, strip the suffix: `sed 's/-Optimized//'`.
- The source lines are those of the original instructions that the code of the region stands for.
- The memory of a removed region or an unloaded module is used again. The records of the dump have a time, so
  `perf inject` gives each sample the code that was there when it was taken. The map has no time: for an address
  that is in it twice, `perf` shows the first entry. Use the dump when code is reloaded during the measurement.
- Frame pointers go through regions as through other code. The functions of the runtime system itself are built
  without them, unlike those of OTP, so a sample taken inside such a function has no Erlang callers.
- Without `+JPperf` nothing is written, and loading a module and installing a region cost what they cost before.

## Measurements

AMD Ryzen 7 9700X (x86-64). `lists:seq(1, 1000)`, one call:

| | First compiler | With a region |
|---|---:|---:|
| instructions | 20,084 | 10,593 |
| time, ns | 1,057 | 365 |

Four loops over 1,000 elements, for one element. The time is the fastest of up to 18 runs on a busy machine, so it
is a rough size. The instructions repeat within 0.2.

| | OTP 29.1.1 | First compiler | With a region |
|---|---:|---:|---:|
| sum of integers: instructions | 36.1 | 36.2 | 12.2 |
| time, ns | 2.2 | 1.9 | 0.7 |
| count a byte in a binary: instructions | 44.4 | 44.5 | 32.9 |
| time, ns | 2.2 | 2.2 | 1.1 |
| `[X * 2 \|\| X <- L]`: instructions | 45.6 | 46.6 | 25.0 |
| time, ns | 4.3 | 3.0 | 1.1 |
| a row of an edit distance from the row before: instructions | 91.2 | 93.3 | 69.3 |
| time, ns | 4.8 | 5.4 | 3.0 |

What a function gains depends on what its loop does. Loops over lists, small integers and binary fields gain most. A
loop that calls another function for each element, handles messages, or works in built-in functions gains nothing,
and floats and large integers are computed by the same code as before.

## Summary

- A compiler that translates instruction by instruction has to test and store everything again in each turn of a
  loop. One that sees the whole loop does not.
- Such a compiler is slow, so it gets only the functions that are found again and again at the end of a time slice.
- Its facts come from the tests in the code and from assumptions about types and ranges, checked once before a loop.
  They do not come from the types in the BEAM file, because some of those are wrong.
- For everything unusual the region returns to the code of the first compiler, at a point where all BEAM registers
  are known. So exceptions, tracing and garbage collection behave as in OTP.
- It is installed only if it saves work on the paths that are repeated, and it is removed when it leaves too often.

## For those who change this code: hints and tests

After every pass that moves, renames or adds code the compiler checks the graph: each value is defined on every path
that reads it, a loop does not read what only its first turn may see, the inputs of a phi match the edges, every
edge into a block brings the same re-execution point, and every register at which a collection looks holds a term.
The checks are part of every compilation, not only of debug builds. A function that fails one keeps the first
compiler's code.

Tail recursion modulo cons is the one loop that can continue inside its region after a time slice, while it returns
the frames. These places are jumps to the first compiler's code as soon as the region is removed, and its memory is
freed only after no process waits there. Such a loop is also removed when its exits rebuild more frames than it
completes.

Two tests look for wrong results. An interpreter of the graph runs functions of a test set, hand-written and
generated, before and after every pass and compares the results. A generator (`tools/tier2_fuzz`) writes random
programs and runs each on OTP 29.1.1 and on Arinsal: before a region exists, as it is installed, long after, while
it is traced, and after a reload. It compares results, exceptions with stack traces, the order of effects, and
reductions.

`crates/vm/tests/beamasm/tier2_*.rs` compare regions with OTP 29.1.1, among them results, exceptions, reductions and
the state of a process at every point where it yields, and reload, purge and tracing while a region runs.
`tier2_type_ranges.rs` has the wrong types of the BEAM file, and the loops with a tested range, with values at both
sides of every bound. `tier2_storm.rs` has the regions that leave too often.
`perf_map.rs` and `perf_dump.rs` test the output for `perf`. `crates/tier2` tests the graph, the facts, the
registers and each transformation alone.
