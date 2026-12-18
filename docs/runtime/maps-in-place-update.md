# In-place map updates

Arinsal can update a small map in place instead of copying it, when the loader has proved that
no other part of the program can see the old map. OTP's own runtime has no such optimisation
for maps. Every result, message, error and value-level trace is the same as in OTP 29.1.1. The
work done and the garbage made are smaller, and that is observable through the runtime's own
accounting (see [Observable differences](#observable-differences)).

## Why

A map update `M#{k := V}` or `maps:put(k, V, M)` builds a new map. For a flatmap (up to 32 keys)
OTP copies the header and the whole value array, then writes the changed value. In a loop that
updates a state map on every iteration, almost all of that work and all of the garbage it makes
are thrown away by the next iteration.

OTP already avoids this for tuples: the compiler pass `beam_ssa_destructive_update` marks a
`setelement` or record update whose old tuple is dead as `inplace`, the loader's transformation
rules turn such an update into its own in-place instruction, and the runtime then writes the
tuple without copying it. It does not do this for maps. Arinsal fills that gap in the loader,
because it must run unmodified `.beam` files: the compiler output cannot carry the hint.

The same technique (reuse a value in place when its only reference is the one being updated) is
used by functional language runtimes such as Lean 4 and Koka ("functional but in place") and Roc.

## How it works

The optimisation has three parts: a proof over the module's code before it is loaded, the
loader's transformation rules that select an in-place instruction for each proved update, and a
guarded store at run time. The run-time guard alone is always safe; the proof only decides where
the guarded store is used.

### 1. Before loading: the ownership proof

The loader reads the module's chunks first, then its code. Between the two, a pre-pass reads the
code chunk on its own, the way the loader reads the debug information chunk: it decodes each
operation, keeps what the proof needs and frees the operation at once.

**Which modules.** A module is considered only if it can build a fresh map: one of its literals
is the empty map `#{}`, or it imports `maps:from_list/1` or `maps:from_keys/2`. Modules that may
load a NIF (a NIF can replace any function) and modules with line breakpoints (the debugger reads
dead registers) are excluded. A first pass over the code keeps no copy of it, only the local
calls and a few sets of labels: it looks for a loop the proof would analyse, a self-recursive
function without `try`/`catch` that updates a map held in a register, which local calls reach
from a function that builds a fresh map, and which builds one itself or is not exported, not a
fun and called only by functions that may hold an owned map. Only the modules that have one are
decoded into the proof's operation stream.

**What a register carries.** The proof tracks one fact per register: "if this value is a flatmap,
its header and value block are referenced only by the registers that carry the same identity".
Keys and values inside the map may still be shared; only the map block itself must be owned.

**Where identities come from.**
- A fresh construction: an update of the empty map literal, `maps:from_list/1`,
  `maps:from_keys/2`.
- A parameter of a local function, when every caller passes it an owned value that the caller no
  longer uses afterwards.
- The result of an update of an owned map: it is a fresh block, the source itself, or a large
  map (HAMT), all of which keep the fact.

**What ends a proof.** A value loses its identity when it may become reachable from somewhere else:
- it is stored in a tuple, list, closure, message or another term;
- it is passed to a function the analysis does not know (another module, a fun, an unmodelled
  BIF);
- it is used by an instruction the analysis does not model;
- the function has a `try`/`catch` (exception paths are not modelled).

Guard and arithmetic BIFs that neither keep an argument nor return one of them only borrow
their arguments, so they do not end a proof. The map BIFs the proof knows (fresh maps, updates,
borrowing BIFs) are one table, matched by import index.

**Register model.** X and Y registers are modelled as the OTP bytecode validator models them: X
registers die at calls, Y registers live in the stack frame, `trim` renumbers them. A receive loop
is modelled the same way: a received message is a new term no register held before, `send` is a
call, and a suspension (`wait`, `wait_timeout`, `loop_rec_end`) ends the X registers. So a state
map kept in a Y register across a `receive` keeps its proof (server loops).

**Algorithm.**
1. Split the operation stream into functions, with their labels, local calls and map updates.
2. Keep only functions that can hold an owned value: those that build a fresh map, plus closed
   local functions with at least one argument whose callers can all hold one (a worklist removes a
   function when any caller cannot).
3. Keep only where it pays: self-recursive functions that update a map in a register, and the
   functions that call them.
4. Compute register liveness for each function (backward data flow to a fixpoint).
5. Solve the parameter proofs as a greatest fixpoint over the call graph: every parameter starts
   owned, and stays owned while every call site passes an owned value that is dead in the caller
   after the call.
6. Run the forward data flow of each kept function (states meet at joins, pruned to live
   registers) and mark an update when: its source is owned, no key or value operand is the source
   itself, and no other register that holds the same value is read again.

The analysis rules follow OTP's alias analysis in the compiler (`beam_ssa_alias`: aliasing through
terms, surviving and repeated arguments, the fixpoint over calls) and its destructive update pass
(`beam_ssa_destructive_update`), applied to bytecode instead of SSA.

The result is the ordinal of each proved update among the module's map updates
(`put_map_assoc`, `put_map_exact` and calls of `maps:put/3` and `maps:update/3`).

### 2. Loading: the transformation rules

As the loader reads each map update it counts it, and gives a proved one an in-place hint, as
the compiler gives one to `update_record`. A predicate of the transformation rules,
`map_update_owned()`, holds for an update with the hint, and rules ahead of the stock ones lower
it to its own instruction:

```
put_map_assoc _Fail Src Dst Live Size Rest=* | map_update_owned() =>
    i_put_map_assoc_owned Src Dst Live Size Rest
put_map_exact Fail Src Dst Live Size Rest=* | map_update_owned() =>
    i_put_map_exact_owned Fail Src Dst Live Size Rest
call_ext u Bif=u$bif:maps:put/3 | map_update_owned() =>
    call_maps_put_owned Bif
call_ext u Bif=u$bif:maps:update/3 | map_update_owned() =>
    call_maps_update_owned Bif
```

This is the shape of OTP's own `update_record a==am_inplace => update_record_in_place` rule. The
owned instructions `put_map_assoc_owned`, `put_map_exact_owned`, `call_maps_put_owned` and
`call_maps_update_owned` have their own emitters on x86-64 and AArch64; they call the in-place
variant of the runtime update and fall back to the stock update in the same call. The JIT listing
(`+JDdump true`) names them.

### 3. Run time: the guarded store

An owned update writes in place only when all of these hold; otherwise it runs the stock update
(with a copy):

1. the map is a flatmap (at most 32 keys);
2. every key being updated is already in the map (adding a key changes the size, so it copies);
3. every new value is an immediate or a literal, or the whole map block (header, size, keys
   pointer and values) lies in the young heap between the process's high-water mark and the
   heap top.

Rule 3 is the rule OTP uses for in-place tuple updates. That part of the heap was allocated after
the last garbage collection, so the next minor collection scans it whole and a store there needs
no write barrier. A value that is an immediate or a literal holds no pointer into the heap, so it
can be stored anywhere, also into a map that a collection has moved to the old heap.

In a loop, the first update that stores a heap value copies the map into the young heap (rule 3
fails for a map built before the last collection); every following update writes in place.

## Observable differences

Terms are immutable for the program, and the proof guarantees that no reference to the old map is
ever read again as a value: none is kept in another live register, none was put in a term, sent,
stored in ETS or captured by a fun, and no caller still uses it. Results, messages, errors,
`erts_debug:flat_size/1` and `process_info/2` memory of the map itself are those of OTP. The
following differences are observable; they are accepted:

- **Fewer collections and reductions.** An in-place update allocates nothing, so a loop runs
  fewer garbage collections, and the reductions a collection charges are not charged. This shows in
  `process_info/2` (`heap_size`, `total_heap_size`, `garbage_collection`, `reductions`), in
  `erlang:trace/3` with `garbage_collection`, in `erlang:statistics/1`, and in scheduling: a
  process runs more iterations per time slice, so the interleaving with other processes and
  `running` trace events differ.
- **Dead stack slots.** A Y register that held the map before an update, and is dead (never read
  again by the program), still points to the same block, so it shows the updated map. Tools that
  print the whole stack frame, including dead slots, show the new values where OTP shows the old
  ones: `process_info(Pid, backtrace)`, `erlang:process_display/2` and crash dumps.

## Coverage

Covered:
- self-recursive loops that update a state map (`loop(M) -> ... loop(M#{k := V})`);
- receive loops that keep a state map (hand-written servers, `gen_server`-shaped loops);
- direct calls of `maps:put/3` and `maps:update/3` in such loops.

Not covered yet:
- maps with more than 32 keys (HAMT);
- adding a new key;
- accumulators threaded through another module (`lists:foldl/3`, `maps:fold/3`, `Enum.reduce/3`)
  and the state of OTP behaviours, which lives in `gen_server` code, not in the callback module;
- functions with `try`/`catch`;
- functions that use instructions the analysis does not model, such as binary construction.

## Cost

The proof runs when a module is loaded. A module whose tables rule it out costs nothing more.
Any other module costs one pass over its code chunk that decodes only the operands it looks at.
Only a module that passes the filter is decoded a second time for the proof.

Booting `erl -noshell -eval 'halt().'` (one scheduler) loads 107 modules:
- 50 pass the table check;
- 5 pass the filter;
- 1 (`io_lib_format`) gets owned updates.

| | instructions at boot | peak memory |
|---|---:|---:|
| OTP 29.1.1 | 729,543,452 | 58,312 KiB |
| Arinsal without the proof | 506,051,465 | 54,568 KiB |
| Arinsal | 528,368,178 | 54,716 KiB |

On the same binary, the pre-pass costs these instructions at boot:
- filter: 17,435,322;
- decoding the 5 modules: 6,453,695;
- proof: 1,894,258.

Loading and purging a module repeatedly (`code_load`) retires 22,392,420 instructions per load,
against 22,390,518 without the proof.

## Measured effect

A 32-key map updated in a self-recursive loop with `maps:put/3` and integer values, 4,000,000
iterations (eight schedulers):

| | ns per iteration | instructions per iteration |
|---|---:|---:|
| OTP 29.1.1 | 85.02 | 1,302.87 |
| Arinsal without the proof | 78.03 | 1,149.77 |
| Arinsal | 8.54 | 292.78 |

Updates the proof does not mark run the stock instructions, whose code is unchanged.

## Tests

- `crates/vm/tests/process/rt_map_ownership.rs` with fixtures `rt_map_ownership.erl` and
  `rt_map_ownership_bif.erl`: results compared with `erl` for the positive cases and for every
  case that must not be written in place (old map kept, used twice, sent, put in ETS, captured in a
  fun, stored in a tuple or list, read by a `sys` handler, garbage collection in the middle of a
  chain, exceptions in the middle of a chain, growth into a large map).
- `crates/vm/tests/beamasm/map_ownership_marks.rs`: which updates become owned instructions, from
  the JIT listing (owned loops only, direct map BIF calls, the loops of the GC differential).
- `crates/vm/tests/gc/map_single_update_gc_differential.rs`: garbage-collection behaviour of
  single-pair updates against `erl`, including owned loops that store heap values (collections in
  the loop) and immediates and literals (stores into a map on the old heap).
- `crates/vm/src/beam_common.rs` unit tests: the guarded store's rules, at every map size up to
  100 keys.

## Code

- `crates/beamops/src/map_ownership/`: the pre-pass (`read_map_ownership`), the effects of each
  operation (`effect.rs`), the register model and liveness (`analysis.rs`) and the module proof
  (`module.rs`).
- `crates/beamops/src/transform_helpers.rs`: the `map_update_owned()` predicate;
  `crates/beamops/tab/{x86,arm}/ops.tab`: the rules and the owned instructions.
- `crates/beamasm/src/x86/instr_map.rs`, `crates/beamasm/src/arm/map.rs` and the `bif.rs`
  files: the owned instructions' emitters.
- `crates/vm/src/beam_common/raw.rs`: the owned updates and the guarded store
  (`owned_flatmap_store`).
