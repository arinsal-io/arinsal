# In-place map updates

Arinsal can update a small map in place instead of copying it, when it knows at run time that
nothing else can see the old map. OTP's own runtime has no such optimisation for maps. Every
result, message, error and value-level trace is the same as in OTP 29.1.1. The work done and the
garbage made are smaller, and that is observable through the runtime's own accounting (see
[Observable differences](#observable-differences)).

## Why

A map update `M#{k := V}` or `maps:put(k, V, M)` builds a new map. For a flatmap (up to 32 keys)
OTP copies the header and the whole value array, then writes the changed value. In a loop that
updates a state map on every iteration, almost all of that work and all of the garbage it makes
are thrown away by the next iteration. The most common such loops are folds:
`lists:foldl(fun(X, Acc) -> Acc#{K := V} end, Acc0, L)`, `maps:fold/3`, and self-recursive
functions that thread a map.

OTP already avoids this for tuples: the compiler pass `beam_ssa_destructive_update` marks a
`setelement` or record update whose old tuple is dead as `inplace`, the loader's transformation
rules turn such an update into its own in-place instruction, and the runtime then writes the
tuple without copying it. It does not do this for maps, and it cannot do it across a fun call:
the compiler sees `lists:foldl/3` and the fun in different modules. Arinsal has to run
unmodified `.beam` files, so the compiler output cannot carry a hint either. The decision is made
by the loader and by one word of run-time state per process.

The same technique (reuse a value in place when its only reference is the one being updated) is
used by functional language runtimes such as Lean 4 and Koka ("functional but in place") and Roc.

## How it works

### 1. The map token

Each process has one word, `uniq_map`, next to its heap pointers. It is either 0 or the address
of one flatmap on the process's heap that is known to have a single live reference: the one the
running code holds. This is the **map token**.

**Invariant.** If `uniq_map` names a block, that block is a flatmap on this process's heap and at
most one live reference to it exists.

The token changes in four ways only:
- **Set.** A marked update (below) that could not write in place runs the ordinary update. Its
  result, when it is a newly allocated flatmap (not the source, not a literal), becomes the token:
  only the destination register holds it. A marked update of the empty map literal makes its
  fresh map the token the same way.
- **Kept.** A marked update whose source is the token block writes it in place and returns it.
- **Cleared by generated code.** Before the block can reach code that nothing was proved about
  (see [the analysis](#2-loading-the-linearity-analysis)).
- **Cleared by the runtime.** At every garbage collection and heap relocation (blocks move), at
  every raised exception before any handler runs, when a fun of unloaded code is called, and
  when a breakpoint runs (call tracing, the debugger): a trace match program reads the
  arguments and can keep one.

### 2. Loading: the linearity analysis

The loader reads a whole function (up to 512 generic operations) before it transforms the first
one, and analyses functions that update a map or call a fun in a self-recursive loop. Functions
with `try`/`catch`, functions with debugger instrumentation, and modules that may load a NIF (a
NIF can replace any function) are not analysed. Nothing is assumed about callers: each function
is analysed alone, and no fact crosses a function or module boundary.

The analysis follows one value through one function, using the register model of OTP's
bytecode validator (X registers die at calls, Y registers live in the frame, `trim` renumbers
them) and the alias rules of the compiler's `beam_ssa_alias` pass (a value stored in a term,
passed to an unknown function or used by an instruction the analysis does not model is shared).
Which calls are known is a table of the loader that OTP does not have (`map_ownership/mod.rs`):
`MAP_PROOF_MAPS` names `maps:put/3` and `maps:update/3`, which return their map argument
updated, and `MAP_PROOF_BORROWING` the BIFs of `erlang` that neither keep nor return an
argument (arithmetic, comparisons, type tests, `map_get/2`, ...). A call matches by its import
entry, as the `u$bif:` patterns of OTP's `ops.tab` match a BIF.
The value must never be held in two places that are read again. A function gets marks in one of
three roles:

- **Linear loop.** A self-recursive function and one of its parameters. The parameter flows
  through updates of itself, borrowing reads (`maps:get/2`, guards, ...), moves, the same
  parameter of a tail self-call, `return`, and **threading sites** (below).
- **Linear fun.** A lambda and its last user argument (the accumulator position of
  `lists:foldl/3`, `maps:fold/3` and most callbacks). The argument flows through updates of
  itself to `return`.
- **Origin.** A map the function builds itself from the empty map literal.

A **threading site** is a non-tail fun call in a linear loop whose fun is an unchanged
parameter, also kept in a Y register, and whose result takes the place of the loop's value
through the tail self-call. `lists:foldl_1/3`, `maps:fold_1/4` and any user loop of that shape
are threading sites.

A site hands the value to the fun before anything is checked, so the token may cross it only
when a linear fun's checked return made it: the fun slot held a fun running that very code, and
the site calls that same fun again. A loop that updates the value itself (its copy may become the token,
for no fun), that is passed a map it built, or whose sites call different funs, gets a
`clear_uniq_map` before each of its sites.

An **entry site** is the fun call of a function that is no loop and hands the fun's result
straight on to a linear loop: `lists:foldl/3` calls the fun for the first element itself and
then calls `lists:foldl_1/3`. The shape is:

- a non-tail fun call whose fun is an unchanged parameter, also kept in a Y register (as at a
  threading site);
- then only `move` instructions;
- then a tail call of another function of the module that passes the fun's result in exactly
  one argument.

Such a call is a threading site when the function it tail-calls is a linear loop in the
parameter that receives the result, and the parameter that loop's sites call receives the same
fun (a loop that clears the token before its sites, or has none, asks nothing of the fun). The
loop may be defined after the function that calls it, as a label may be used before it is
defined, so the loader decides at the end of the module's code; until then the call is recorded
as a candidate. Nothing is written into the function: a candidate that is not confirmed is
OTP's fun call and nothing else.

What the analysis writes into the function's code:

| | instruction | at run time |
|---|---|---|
| an update of the followed value | `put_map_assoc_owned`, `put_map_exact_owned`, `call_maps_put_owned`, `call_maps_update_owned` (from the `inplace` hint, as OTP's `update_record`) | write in place if the source is the token, else the ordinary update, whose fresh result becomes the token |
| the value escapes (stored, sent, passed to unknown code) | `clear_uniq_map` before it | the token is cleared; the value is not followed further |
| a loop returns the value | `clear_uniq_map` before the return | the caller sees an ordinary shared map |
| an origin | `new_map` / `i_new_small_map_lit` as OTP loads, then `set_uniq_map` | the fresh map is the token |
| a threading site | `i_call_fun2_linear`, `i_call_fun_linear` | exactly OTP's fun call; the return address and the Y slot of the fun are recorded in the site table |
| an entry site | `i_call_fun2_entry`, `i_call_fun_entry` | exactly OTP's fun call; recorded in the site table when the loop it hands on to confirms it at the end of the module. The `+JDdump` listing numbers each candidate (`# entry site N`) and ends with a `# entry site N confirmed` line for each confirmed one; these comment lines exist for the marks test, which reads the confirmed set from the listing |
| an update of a linear fun that returns the value | `put_map_assoc_linear`, `put_map_exact_linear`, `call_maps_put_linear`, `call_maps_update_linear`: the update with two more operands, the fun's frame size there and its lambda | the update first tests whether this fun's caller was already refused; a copy becomes the token only when the fun returns to a threading site whose fun is of this lambda. The fun's return is OTP's `return` |

A clear is placed before the run of constructions, moves and `deallocate` that leads to its
instruction, so the loader still fuses them as OTP does (`put_list` runs, `move_call_last`,
`move_deallocate_return`).

The analysis depends on the module's bytes only, never on how the node was started: every
loaded instance of one module version gets the same marks.

### 3. The site table

A linear fun must know whether it returns to a threading site that iterates this very fun. The
site call is the unchanged fun call of OTP, so the return address itself is the key:

- The last word of the registered module range points to the site table in the module's
  image. The table stores the number of sites, then one `(return address, Y slot of the fun)`
  pair per site, sorted by return address. The loader fills it when it finishes the module's code.
- A return address is looked up as OTP looks up the function or the line of a code address:
  the end of the range in the active code index locates the table pointer, and a
  binary search of the module's table gives the slot. A purged module leaves the ranges with
  its code, so code later loaded at the same addresses never matches a stale entry, and old
  code keeps its sites while a process can still return into it.

The check runs where an update of a linear fun makes the token, and its negative answer is
remembered, so a fun that is not called by its own site pays one test per update:

- The token word has a third state: the **return address of a refused caller**. A return
  address is 4-byte aligned, so its primary tag is 00, the tag of a header, which no term in a
  register or stack slot has: it never equals a token, a source map or any other term an
  update compares the token word with, whatever that term is.
- An update of a linear fun calls a token test that compares its return address with the token
  word. The return address is read from the frame, whose size the loader knows
  at every instruction: on x86-64 at `rsp + 8 * frame` (at `rbp + 8` with frame pointers), on
  arm64 at `E + 8 * frame`, where every function entry stores the link register. An equal
  address takes the stock fragment. Update instructions fall through to it, and
  `maps:put/3` and `maps:update/3` branch to the stock light-BIF fragment from their own dispatch.
- An unequal address calls the runtime's linear entry through the shared fragment. The caller
  operands are the word offset of the return
  address from the saved stack pointer and the fun's `ErlFunEntry`. An argument register points
  to them for one pair and for `maps:put/3` and `maps:update/3`. For several pairs they follow
  the update vector. The offset includes the fragment's own frame on x86-64. A source that is
  the token is updated in place when the block may be written, or the token passes to its copy.
  The fun was entered by the site whose checked copy made the token. `maps:put/3` and
  `maps:update/3` read their source where
  the BIF reads its arguments, after any collection. A traced or saved call runs the export,
  as OTP's, and never makes the token.
- Otherwise the stock update runs in the same runtime call. A result that is the source
  (nothing changed) decides nothing. A fresh flatmap checks the caller: the saved stack pointer
  and the offset locate the return address even after garbage collection moves the stack. The
  return address and the update's lambda select the last accepted or refused site's slot, or
  the code-header table supplies the slot. The live caller's `y(Slot)` must hold a fun of
  the update's lambda on every check. On a match the copy becomes the token. A mismatch,
  a missing site, or a result that is not a flatmap puts the return address in the token word.
- Clearing the token ends the refusal of that activation. The saved slots survive loop
  returns, escapes and collections because they describe immutable code. Exception, unloaded
  fun and breakpoint entry clear the slots along with the token. The purge scan discards slots
  and refusals that name the retiring image before its addresses can be reused.

A fun with no linear return (every exit clears the token) needs no caller: its updates are the
plain marked updates.

### 4. The guarded store

A marked update writes in place only when all of these hold; otherwise it runs the ordinary
update (with a copy):

1. the source is the token block;
2. the map is a flatmap (at most 32 keys);
3. every key being updated is already in the map (adding a key changes the size, so it copies);
   the keys are found by OTP's own walk over the map's keys (the merge of `erts_gc_update_map_assoc`
   for `=>`, the ordered walk of `erts_gc_update_map_exact` for `:=`); for `=>` the merge on the
   token only compares until the first key the map lacks, then writes the part it passed and goes
   on as OTP's from there, so no key is compared twice; a missing `:=` key raises `{badkey, Key}`
   there;
4. every new value is an immediate or a literal, or the whole map block lies in the young heap
   between the process's high-water mark and the heap top.

Rule 4 is the rule OTP uses for in-place tuple updates. That part of the heap was allocated after
the last garbage collection, so the next minor collection scans it whole and a store there needs
no write barrier. A value that is an immediate or a literal holds no pointer into the heap, so it
can be stored anywhere.

In a fold, the first update copies the caller's map (as OTP does on every update), and that copy
is the token; every following update of the fold writes it in place.

## Why it is sound

The token names a block that only the running chain of proved code holds. Each way another
holder could appear is closed:

- **The caller of a fold** holds the initial map. That map was never made the token by this
  chain, so the first update copies and the caller's map is never written.
- **Escapes.** Storing the value in a term, sending it, putting it in ETS, the process
  dictionary or a closure, or passing it to unknown code is preceded by `clear_uniq_map`.
- **A loop's result** is returned after a clear, so a result handed to arbitrary code is never
  the token block.
- **A fun called from elsewhere** (a tracer, another module, a stack-trace reader) can never be
  given the token block, which only the chain's own frames hold. Its caller check finds no
  matching site, so no copy it makes stays the token past its return.
- **A loop's own token at a site.** A token the loop made itself (its own update, a map it
  built) or a token one site's fun returned, passed to a site of another fun, could reach a fun
  that keeps it before any check runs. Such loops clear the token before each site, so a site
  passes the token only to the fun whose checked return made it.
- **A fun that tail-calls a linear fun** makes that fun return to a threading site iterating a
  different fun: the fun-slot check fails and no copy of it is the token.
- **An entry site** passes its fun a map that is never the token (its function holds no token,
  or clears it before the call). The fun's checked copy comes back to exactly one continuation:
  moves, then the tail call into the loop, which is entered in the state its own tail self-call
  leaves it in: the token in the parameter it is linear in, made by the fun its sites call. A
  function that keeps what it is handed, a loop that is linear in another parameter, or a loop
  handed another fun never confirms the candidate, so no copy of the fun is the token there.
- **Exceptions.** Every raise clears the token before any handler runs, so a map captured in a
  `function_clause` argument list or a `{badmatch, Map}` reason is an ordinary shared map.
  Multi-key updates find every key before storing any value.
- **Garbage collection, hibernation, heap relocation** clear the token.
- **Tracing.** A breakpoint clears the token before its match program runs, so an argument the
  program keeps (`{set_seq_token, label, '$1'}`) is an ordinary shared map, and so is one a
  tracer module or the debugger reads. With `return_trace` a fun returns to the trace frame,
  which is not a site, so no copy of it is the token; trace messages are copies.
- **Hot code loading.** Old code's sites stay in the table until the purge; a purge waits until
  no process returns into that code, so a matched return address is always loaded code. Code
  loaded at reused addresses is published only with a table rebuilt without the purged sites.
- **Same module version loaded twice.** A fun entry is shared by every loaded instance of one
  module version (one MD5), and a site hands the token to whichever instance the entry runs.
  Because the marks depend only on the module's bytes, every such instance places the same
  clears. (Marks that depended on node flags such as the debugger's would let an unmarked
  instance receive the token block and let it escape without a clear.)
- **A call to a fun of unloaded code** goes through the error handler, which receives the
  arguments; the runtime clears the token on that path.

## Observable differences

Terms are immutable for the program, and no reference to an old map version is ever read again
as a value. Results, messages, errors, `erts_debug:flat_size/1` and the `process_info/2` memory
of the map itself are those of OTP. These differences are observable and accepted:

- **Fewer collections and reductions.** An in-place update allocates nothing, so a loop runs
  fewer garbage collections, and the reductions a collection charges are not charged. This shows in
  `process_info/2` (`heap_size`, `total_heap_size`, `garbage_collection`, `reductions`), in
  `erlang:trace/3` with `garbage_collection`, in `erlang:statistics/1`, and in scheduling: a
  process runs more iterations per time slice, so the interleaving with other processes and
  `running` trace events differ.
- **Process size.** Each process structure holds the token word and the two caller records,
  56 bytes on 64-bit targets, so `process_info(Pid, memory)` and the `Memory` line of a crash
  dump are 56 bytes larger than OTP's.
- **Dead stack slots.** A Y register that held the map before an update, and is dead (never read
  again by the program), still points to the same block, so it shows the updated map. Tools that
  print the whole stack frame, including dead slots, show the new values where OTP shows the old
  ones: `process_info(Pid, backtrace)`, `erlang:process_display/2`, crash dumps, and the stack
  inspection of `erl_debugger` on nodes started with `+D`.

## Coverage

Covered:
- self-recursive loops that update a state map, whatever the map's origin (a literal, an
  argument, a message);
- receive loops that keep a state map (hand-written servers);
- `lists:foldl/3`, `maps:fold/3` and any self-recursive fold of the same shape, with a fun that
  updates its accumulator; also when the fun is defined in another module;
- direct calls of `maps:put/3` and `maps:update/3` in such code.

In 1,952 modules (OTP 29.1.1, Elixir 1.20.4, Hex) the loader marks 517 updates in 226 modules,
85 threading sites, 217 linear funs and 26 origins. Eight fun calls have the shape of an entry
site; two are confirmed: `lists:foldl/3` and `Enum.reduce/3` over a range.

Not covered:
- maps with more than 32 keys (HAMT), and adding a new key (each such update copies, and the copy
  becomes the token);
- `lists:foldr/3` and other folds that return the fun's result instead of passing it on;
- the state of OTP behaviours, which `gen_server` keeps live across calls for its error paths;
- functions with `try`/`catch`, functions longer than 512 operations, and functions that use an
  instruction the analysis does not model, such as binary construction;
- funs that tail-call another fun (Elixir's `Enum.reduce/3` over a map);
- a linear fun whose caller was refused: each of its updates copies, as OTP's, also the second
  and later updates of one call, and also a fold nested through the same site code inside the
  refused one, until the next clear; a refused fun whose own work clears the token (a loop that
  returns a map it updated) checks its caller again at each call;
- a fold of one element: its only update copies the caller's map and checks the caller, and
  nothing is left to write in place.

## Cost

The analysis runs when a function is loaded; most functions are rejected by the operation classes
the loader records while it reads them, and a function with no role is not analysed.

| | instructions at boot (`+S 1`, `-eval 'halt().'`, 5th of 10 starts) |
|---|---:|
| OTP 29.1.1 | 848,811,863 |
| Arinsal without the optimisation | 502,583,402 |
| Arinsal | 504,646,378 |

Loading a module (instructions per `erlang:prepare_loading/2`):

| module | OTP 29.1.1 | Arinsal without the optimisation | Arinsal |
|---|---:|---:|---:|
| `lists` | 15,698,261 | 11,420,059 | 11,868,107 |
| `maps` | 2,843,323 | 2,130,913 | 2,199,197 |
| `compile` | 14,466,803 | 10,947,748 | 10,966,027 |
| `beam_ssa_opt` | 26,066,364 | 19,372,073 | 19,853,578 |

At run time:
- a threading site costs nothing: it is OTP's fun call;
- a clear is one store;
- an update of a linear fun adds the load of its return address and the token test. On x86-64
  that costs three instructions for an update of several pairs, or four for a one-pair update
  and for `maps:put/3` and `maps:update/3`, which also load the caller operand address. The
  refused BIF call takes the branch into the stock fragment. An accepted call reaches the stock fragment with the
  runtime's linear entry; a copy that may become the token adds the caller check (the indexed
  read of the fun's return address and the table probe), once per fold (the entry call of
  `lists:foldl/3` is an entry site, so the second element is already written in place) and once
  per call of a refused fun after a clear. An update that leaves the map unchanged decides
  nothing and takes the linear fragment at every call: refusing the caller there would make a
  fold whose first update from its site changes nothing copy until the next clear;
- an update of the token by several `=>` pairs that adds a key costs its stock update plus about
  30 instructions on x86-64 (the compare-only start of the merge and the hand-over to OTP's
  merge); one that finds every key costs only the compares and the stores;
- the module range ends with an 8-byte pointer. When there are sites, the table takes a
  further 8 bytes plus 16 per site in the module's image.

## Measured effect

Instructions per iteration (`perf stat`, one scheduler), a map with 8 or 32 integer keys, each
iteration updating one existing key:

| loop | keys | OTP 29.1.1 | Arinsal without the optimisation | Arinsal |
|---|---:|---:|---:|---:|
| self-recursive, map from `maps:from_keys/2` | 8 | 1,023.65 | 953.90 | 188.94 |
| | 32 | 1,330.03 | 1,243.87 | 296.82 |
| self-recursive, map literal | 8 | 1,032.74 | 961.36 | 195.88 |
| | 32 | 1,344.25 | 1,261.29 | 303.79 |
| `lists:foldl/3` | 8 | 1,175.49 | 1,085.29 | 304.08 |
| | 32 | 1,522.49 | 1,461.36 | 415.24 |
| `maps:fold/3` (one iteration per key) | 8 | 472.06 | 468.42 | 355.04 |
| | 32 | 1,024.73 | 972.41 | 403.24 |

Updates the analysis does not mark run the stock instructions, whose code is unchanged.

## What OTP does instead

OTP copies the map on every update. For tuples and records it relies on the compiler, which
proves an old tuple dead inside one function and marks the update `inplace`; it has no run-time
ownership state and no proof across a fun call. Its loader reads one operation at a time, and it
keeps address-keyed metadata about loaded code (the function and line tables of each module,
reached from a code address through the code range arrays), which the site table follows.

## Tests

- `crates/vm/tests/process/rt_map_token.rs` with fixture `rt_map_token.erl`: folds and loops
  compared with `erl` against every way to reach the accumulator from elsewhere (process
  dictionary, ETS, messages, stack traces, trace messages, fun environments, error handlers,
  iterators, BIFs and NIFs that return their argument, `save_calls`, `return_trace`,
  hibernation, reload and purge mid-fold); a reload of the same module version under changed
  debugger flags; a purge followed by a load at the same addresses with a fold running across it.
- `crates/vm/tests/process/rt_map_ownership.rs` with fixtures `rt_map_ownership.erl` and
  `rt_map_ownership_bif.erl`: results compared with `erl` for the positive cases and for every
  case that must not be written in place.
- `crates/vm/tests/process/rt_map_token.rs` with fixture `rt_map_entry.erl`: entry sites
  compared with `erl` against a loop or a function that keeps what it is handed, a loop that
  iterates another fun or is linear in another parameter, a result handed on twice, exceptions,
  a collection, a trace match program, and a reload of the loop's module or of `lists`
  between the entry call and the loop.
- `crates/vm/tests/beamasm/map_ownership_marks.rs`: which updates, sites, entry candidates and
  linear funs the loader marks, and which entry candidates it confirms, from the JIT listing:
  the fixture's, and the eight candidates of the OTP and Elixir modules (`lists:foldl/3` and
  `Enum.reduce/3` confirmed).
- `crates/vm/tests/beamasm/transform.rs`, `crates/vm/tests/beamops/erts_tables.rs`,
  `erts_programs.rs`: every OTP and Elixir module loads into the same instructions as in OTP once
  the instructions above are mapped to the ones OTP loads in their place.
- `crates/vm/tests/gc/map_single_update_gc_differential.rs`: garbage-collection behaviour of
  single-pair updates against `erl`.
- `crates/vm/src/beam_common.rs` unit tests: the guarded store and an associative update that
  continues OTP's merge where the in-place walk stopped.
- `crates/vm/tests/process/rt_map_token.rs`: the corpora above, a module purged and loaded again
  at the addresses of its old code while a fold runs (the site table goes with the code), a
  linear fun compiled with `+line_coverage` whose `badkey` must carry its own line, and a
  traced and a saved `maps:put/3` whose result is its argument.
  The nested fold and owned-loop cases also run with `+JPperf fp` on Linux x86-64.
- `tools/map_token_fuzz/`: random programs of updates, folds, own loops, handed-on results,
  guards, exceptions, collections, traces and reloads, run on `erl` and here in 13
  configurations each. A program keeps versions of its maps with the text they had and
  compares them at its end. `crates/vm/tests/process/rt_map_token_fuzz.rs` runs 100 fixed
  seeds; `run.sh` runs any others. The same file runs the shapes `elixirc` makes
  (`fixtures/rt_map_token_shapes.ex`).
- `crates/beamops/src/map_ownership/linear/tests.rs`: the frame size the analysis gives each
  instruction, for every `allocate`, `trim` and `deallocate` form, branches, loops and paths
  that meet with different frames; which entry candidates the loops of a module confirm.

## Code

- `crates/beamops/src/load_code.rs` and `crates/beamops/src/map_ownership/`: reading a function
  ahead (`read_ahead.rs`), the effects of each operation (`effect.rs`), the register model and
  liveness (`analysis.rs`), the linearity analysis and its marks (`linear.rs`).
- `crates/beamops/tab/{x86,arm}/ops.tab`: the rules and the instructions.
- `crates/beamasm/src/x86/{instr_fun.rs, instr_call.rs, instr_map.rs}`,
  `crates/beamasm/src/arm/{fun.rs, instr_call.rs, map.rs}`: the emitters.
- `crates/vm/src/beamasm_integration.rs` (`finish_linear_sites`): the site table in the module's
  image; `crates/vm/src/beam_ranges.rs` (`erts_linear_site`): its lookup.
- `crates/vm/src/beam_common/raw.rs`: the linear entries of the updates, the caller check and the
  guarded store.
