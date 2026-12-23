# Tier-2 JIT

Arinsal first compiles loaded BEAM code with BeamAsm. A second JIT can replace part of a hot
function with an optimized region. Regions use the same BEAM registers, term representation,
process heap, and calling conventions as the original code. They run unmodified `.beam` files
on x86-64 and arm64.

## When a function tiers up

When a normal scheduler finishes a reduction slice and the process is still runnable, it can
sample the function at which the process yielded. The scheduler records the sample in a
64-entry buffer and counts the samples in batches. The count belongs to a function in a
particular loaded version of a module. At 256 samples, about 10 ms of running time, the
function enters the compiler queue. A request costs just under 1 ms of CPU whether or not it
leads to a region, and most hot functions of a large program lead to none, so the runtime asks
only for functions that have already run much longer than that.
This measures where slices end. A function can run many times without tiering up if the
scheduler usually runs out of reductions elsewhere. Calls in baseline code have no profiling
counter.

The compiler thread reconstructs the function's instructions and their locations from the
loader input saved with the module. It looks for a region that removes work on a hot path
without adding work to any of the hot paths it evaluates. For example, a recursive loop can
keep values in machine registers, combine heap checks, or omit a type test when a previous
test or the loaded code's type information establishes the type.

Functions of one module that are waiting in the queue are compiled from one reading of the
module. The compiler thread looks up everything it needs about the loaded module itself. It
holds back thread progress and takes the lock that protects old code for the length of each
lookup, so a function that turns out not to need a region costs the schedulers no work. A
scheduler takes part only to install a finished region, and checks again at that point that the
module version is still loaded and that the function has no breakpoint or NIF.

## Entering and leaving a region

A region starts at a function entry and covers the parts of the function the compiler can
optimize. Installation waits for a code barrier so each scheduler can execute the new code.
The function's breakpoint word then directs calls to the region. An existing reference to the
function, such as a local call or a fun, still uses the original entry address.

A region can return directly or transfer control to a baseline instruction. At that transfer
it puts the live values back in the X registers and stack slots that the baseline instruction
expects. This happens, for example, on a failed speculative test or at an instruction whose
behavior the region leaves to BeamAsm. A recursive loop can also yield at a region resume point.
The resume point has a specific baseline continuation, so the process can resume even if the
region was unlinked while it was off the scheduler.

If an instruction raises, the error handler receives the original instruction's program
counter. Ordinary calls out of a region leave baseline return addresses, and existing BEAM
catch handlers receive exceptions as usual. Stack traces, current locations, and long-schedule
reports resolve region addresses to their locations in the original module.

## Garbage collection

At a collection point the region puts every live term back where the baseline collector
expects it, including the baseline live prefix of the X registers. The collector can move
those terms, so execution reloads them from those locations afterwards. A light built-in
function that traps, yields, or collects after the call uses the baseline continuation.

Some body-recursive list builders can use a loop that puts the cell where the recursive
frame would have been. Before leaving such a loop at a point that needs a BEAM stack, the
region reconstructs the frames that would have been present there.

## Reload, purge, and tracing

Each region belongs to the module version from which it was compiled. Calls through exports
use the ordinary active code index, so loading a new version redirects those calls at the
usual points. Before publishing a region the runtime verifies that its original version is
still loaded and eligible. Purge accounts for suspended processes at region resume points
when it checks for references to old code.

A local trace breakpoint or a NIF replacement unlinks the affected region before changing
the function's entry. A global trace can still intercept calls through an export, and
`save_calls` uses the ordinary dispatch paths. After unlinking, new calls enter the
baseline. The runtime keeps the region's code and address map until schedulers and suspended
processes can no longer use them.

## Cost and limits

Loaded modules retain a copy of the input needed for replay: selected BEAM chunks, which are
[kept compressed](resident-memory.md), atom indices, and literal words. Each function has a small tiering record and each normal
scheduler has a sample buffer. Installed regions add executable code, a program-counter map,
and exit counters. Their executable memory is included in `erlang:memory(code)`.

On the x86-64 parity benchmark, building a 1,000-element list with `lists:seq(1, 1000)` used
10,593.0 instructions with tier-2 and 20,084.2 with the baseline, or 52.74% of the baseline
instruction count. The corresponding medians were 365.38 ns and 1,056.77 ns per operation.
The benefit depends on the function and which paths execute.

The compiler leaves debugger- and coverage-instrumented modules, NIF functions, and functions
with active breakpoints in baseline code. A region can include ordinary calls and operations
that use baseline code, but it does not inline functions across module versions. Code
dominated by message handling or calls to runtime helpers has less work for the optimizer
to remove. Repeated exits can cause a speculative region to be unlinked and recompiled
once without speculation. If exits still dominate, the function continues in the baseline.

## Binary kernels

A region can keep the bit position of an `ErlSubBits` match context in a register. In eligible
loops, it moves match initialization to the incoming edges and carries the position across
iterations. Consecutive integer fields can share a read of up to 64 bits. The region writes
the position required by the baseline before exiting. If a call moves a live context during
collection, the region reads the position back from the relocated context.

Binary construction uses the baseline emitter with the installed module's literal and string
references. It uses the baseline heap check and continues at the original failure label or
raises at the original instruction. Matching operations outside the region's supported shapes
continue in BeamAsm with their match state restored.
