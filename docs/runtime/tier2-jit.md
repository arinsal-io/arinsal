# Tier-2 JIT

OTP 29.1.1 has one compiler in the runtime, BeamAsm. It turns each BEAM instruction of a module into machine code when the module is loaded. That is quick, and execution can stop, be traced, fail or go on at every instruction, because all of them follow the same rules: values are in the BEAM registers, which on x86-64 are slots in memory, and each instruction tests the types it needs.

A loop pays for these rules at every turn. Summing a list of small integers loads the cell, tests that it is a cell, tests that the element and the sum are small integers, adds, tests for overflow, stores the sum, counts a reduction and jumps, although nothing about the types has changed since the turn before.

Arinsal loads modules with BeamAsm as well. Functions that run long enough are compiled a second time, by an optimizing compiler on a thread of its own. Its code, a *region*, stands in for a part of the function. The first compiler's code stays in place, and a region hands over to it wherever something unusual happens, such as an unexpected type or the end of a time slice. When somebody traces a function, its region is removed. This works for unmodified `.beam` files, on x86-64 and arm64.

## What stays the same

Results, exceptions with their stack traces, the order of effects, trace events, and garbage collection at the same points. `process_info/2`, crash dumps and `system_monitor/2` name the function and line as on OTP.

## Code loading, tracing and debugging

- A region belongs to one loaded version of a module. New code is entered through exports as usual. Purging looks for processes at the resume points of regions too.
- A breakpoint of any kind (local call trace, `call_count`, `call_time`, `call_memory`, meta trace) and a NIF that replaces the function remove the region first. `erlang:trace_pattern/3` returns when no process runs in it any more, so every call after that is traced. Global call trace needs nothing removed: a region calls exported functions through the same entry as other code, and the trace is there.
- Addresses inside a region resolve to the function and line of the original code, in stack traces, `current_function`, long schedule reports and crash dumps.
- Modules compiled for the debugger or for coverage, NIF functions and functions with breakpoints are not compiled a second time. Functions of different modules are not merged into each other, since each can be replaced alone.

## What is different

- A region charges at most the reductions that OTP charges, so `reductions` can be lower.
- The profilers of OTP (`tprof`, `eprof`, `cprof`, `fprof`) are based on tracing, which removes the regions of the traced functions first. Their results are complete, and show the traced functions without a region.
- `perf` with `+JPperf` shows a region under a name of its own, see below.

## Regions in `perf`

`+JPperf` works as on OTP, on Linux: `map` writes `perf-<pid>.map`, `dump` writes `jit-<pid>.dump` with the code and its source lines, `true` writes both and turns frame pointers on. The names are those of OTP. A region is one more entry, `lists:foldl/3-Optimized` next to `lists:foldl/3`, written before a process can enter it:

```sh
perf record -k mono -- erl +JPperf true
perf inject --jit -i perf.data -o perf.jitted.data
perf report -i perf.jitted.data
perf annotate -i perf.jitted.data 'lists:foldl/3-Optimized'
```

- To add a region to its function in a flame graph, strip the suffix: `sed 's/-Optimized//'`.
- The source lines are those of the original instructions that the code of the region stands for.
- The memory of a removed region or an unloaded module is used again. The records of the dump have a time, so `perf inject` gives each sample the code that was there when it was taken. The map has no time: for an address that is in it twice, `perf` shows the first entry. Use the dump when code is reloaded during the measurement.
- Frame pointers go through regions as through other code. The functions of the runtime system itself are built without them, unlike those of OTP, so a sample taken inside such a function has no Erlang callers.
- Without `+JPperf` nothing is written, and loading a module and installing a region cost what they cost before.

## Finding hot functions

There is no counter in the code. When a process has used up its time slice, its scheduler knows the function it stopped in and notes it in a ring of 64 entries. The notes are counted in batches, next to the loaded module. A note stands for about 40 microseconds of running time.

A function with 256 notes goes to the compiler thread. By then it has run for about 10 ms, ten times as long as a request costs. Most hot functions of a large program do not get a region, because they mostly call others and have no work that a region could remove. The limit keeps the cost of trying them below a tenth of their running time.

The compiler thread loads the module once more, up to the point where the loader has chosen its instructions, from a [compressed copy of the loader's input](resident-memory.md). All waiting functions of a module are served from one such pass.

## From instructions to a graph

The function becomes a graph of blocks in SSA form: each value has one definition, and where paths meet, a *phi* chooses between the values they bring. Reading and writing BEAM registers disappears in this form. What is left are the values and the operations on them.

Some places in the graph are marked as *re-execution points*: the entry, the head of a loop, and the place after each operation that has an effect. A point records which value every live BEAM register has there, the frame, and the count of reductions. Between two points all operations are pure, so the first compiler's code can always start again at the last point. Graal and V8 use the same idea to leave optimized code.

## What is known about types

Each value has a fact: any term, a small integer in some range, a cons cell, a tuple of some size, and so on. Facts come from

- a test that was passed, on the paths behind it;
- an operation that did not raise, for the terms it needs;
- the types that the Erlang compiler wrote into the file.

They never come from observing the program, so a fact is always true and needs no check of its own.

A loop needs more care, since its values depend on themselves. The compiler starts from what enters the loop and repeats the pass over the body. Integer ranges that keep growing are widened after a few rounds, so that this ends, and one more pass makes them as narrow as the body allows (abstract interpretation with widening and narrowing). For what remains open, the region *assumes* that an argument has the type that every way back to the head gives it, and tests that once, before the loop.

The facts at a block are those of the block before it and what the branch between them adds, so the blocks share them in a persistent map. The memory of a compilation grows with the length of the function and not with its square: a function of 3,000 statements takes 40 MB, for a tenth of a second.

With facts, a test whose answer is known is removed, a branch that is always taken becomes a jump, and an addition that cannot overflow loses its overflow check.

## Loops

- **A self tail call is a jump** to the head of the loop. The test at the head is repeated at the end of the body, so a turn has one jump and not two (loop rotation).
- **Recursion that builds a list is a loop as well.** `f([H | T]) -> [g(H) | f(T)]` pushes a frame for each element and builds the list on the way back. The region allocates the cell of an element as soon as its head is known and fills in the tail with the next cell (tail recursion modulo cons, as in OCaml). A cell takes the same two words that the frame took from the stack, so garbage collections happen at the same element. When the region has to be left in the middle, the frames are rebuilt from the cells.
- **A value that replaces an argument** is computed at the end of the body, so it can take the register of the old one and the jump back moves nothing.

## Registers

One pass over the blocks assigns registers, in the order in which the code is written. A value that is not in a register is in a BEAM register that no other live value uses at that time. Where paths meet, the first one decides which values are in registers, and the others follow with a parallel move. An operation that may call the runtime saves only what is still needed, and one that calls it only in a rare case saves nothing on the usual path.

Small integers keep their tag in registers. Addition and subtraction work on tagged words with at most one more instruction, and nothing has to be converted when the region is left.

## Heap and binaries

- **One heap check for a stretch of code.** All terms built between two re-execution points are paid for by the first check. If it fails, the region collects only when OTP's own check at that place would fail too. Otherwise it leaves, and the first compiler's code does its checks one by one, so a collection happens where OTP does it.
- **The position in a binary** stays in a register while a loop reads it, instead of being loaded from and stored to the match context at each field. It is written back when the region is left, when the match context is handed on, and after a step whose length is not known before. The match is started once, before the loop.
- **Neighbouring fields** of up to 64 bits together are read with one load and taken apart with shifts.
- **A saved position** that is only needed when a clause fails is not computed on the way that succeeds.

## Leaving a region

A region holds the operations that it can do faster. It leaves at an operation it does not know, at a value of an unexpected type, at an overflow into a large integer, and when the reductions are used up. The way out puts every live value into the BEAM register that the nearest re-execution point names, corrects the count of reductions, and jumps to the first compiler's code of that point. That code then goes on, raises the exception, or yields. The two things a region does itself, a collection and the `badarith` of an addition, call the same runtime functions with the address of the first compiler's instruction. So there is one implementation of everything unusual, and a stack trace, the reductions, the size of the stack and the moment of a collection are those of OTP.

A loop that yields can go on in its region when the process runs again. The process is suspended at an instruction of the first compiler's code that has a counterpart in the region.

If a region is left more often than it helps, because the types it tested for at the start do not arrive, it is removed, and the function is compiled once more without assumptions. If that is left too often as well, the function stays with the first compiler's code.

## When a region is worth it

Before it is installed, the compiler compares both versions of the function along each path that the hot code repeats: what the region removes, and what it adds with its entry and its exits. It is installed only if it removes work on one of these paths and adds none on any of them.

Installing waits until every scheduler has passed a point where it cannot be reading old code. Then the entry of the function leads to the region.

## Checks on the compiler

After every pass that moves, renames or adds code the compiler checks the graph: each value is defined on every path that reads it, a loop does not read what only its first turn may see, the inputs of a phi match the edges, every edge into a block brings the same re-execution point, and every register that a collection looks at holds a term. The checks are part of every compilation, not only of debug builds. A function that fails one keeps the first compiler's code.

Two tests look for wrong results. An interpreter of the graph runs functions of a test set, hand-written and generated, before and after every pass and compares the results. A generator writes random programs and runs each on OTP 29.1.1 and on Arinsal: before a region exists, as it is installed, long after, while it is traced, and after a reload. It compares results, exceptions with stack traces, the order of effects, and reductions.

## Cost

A module keeps the parts of its file that the second compiler needs, compressed. Each function has a small record and each scheduler its ring of notes. Regions and their tables count as code in `erlang:memory(code)`. An idle or short program does not compile anything twice.

## Measured effect

Ryzen 7 9700X (Zen 5), `lists:seq(1, 1000)` on x86-64:

| | First compiler | With a region |
|---|---:|---:|
| instructions | 20,084 | 10,593 |
| time, ns | 1,057 | 365 |

Four loops over 1,000 elements, for one element. The time is the fastest of up to 18 runs on a busy machine, so read it as a rough size; the instructions repeat within 0.2.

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

What a function gains depends on what its loop does. Loops over lists, small integers and binary fields gain most. A loop that calls another function for each element, handles messages, or works in built-in functions gains nothing, and floats and large integers are computed by the same code as before.

Tests: `crates/vm/tests/beamasm/tier2_*.rs` compare regions with OTP 29.1.1, among them results, exceptions, reductions and the state of a process at every point where it yields, reload, purge and tracing while a region runs. `tools/tier2_fuzz` does the same for random programs. `crates/tier2` tests the graph, the facts, the registers and each transformation alone.
