# In-place map updates

Count requests by method. The accumulator is a map with eight counters, and a fold runs over a list of 1,000 requests:

```erlang
Count = fun(Method, Acc) -> #{Method := N} = Acc, Acc#{Method := N + 1} end,
lists:foldl(Count, Counters, Requests)
```

Each step changes one number. On OTP 29.1.1 each step also copies the seven others, because a map can never be
changed. The whole fold takes 53.5 µs there and 7.0 µs in Arinsal. Arinsal writes the new number into the old map.

How can that be right in a language in which no term ever changes? It is right as long as nobody can see it. This page
explains how the runtime finds out that nobody can, although the fold and the fun live in different modules, and
neither was compiled with this in mind.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Update of a map of up to 32 keys | copy of the header and all values, O(n) | in place if the old map is proved to be dead, otherwise the same copy |
| Garbage of an update | 4 to 35 words | none if in place |
| How it is decided | | a static *uniqueness analysis* when a module is loaded, and one word for each process that is compared at run time |
| Larger maps | copy of the path in the tree, O(log n) | the same |
| Memory of a process | | 56 bytes more |
| Fold over 1,000 elements, map of 8 counters | 53.5 µs, 1,246 instructions an element | 7.0 µs, 193 instructions an element |
| Cost | | loading a module takes 0.2 to 3.9 % more instructions than without it, and stays below OTP; a fun that qualifies but is called from elsewhere pays a few instructions for each update |

## Why an update copies

A map of up to 32 keys, a *flatmap*, consists of a header, the number of keys, a pointer to the tuple of keys, and the
values. `M#{k := V}` allocates a new map, copies the values, and writes one of them. The keys are shared. Whoever
still holds `M` goes on seeing the old values. For this OTP needs to know nothing about the program, and the rule is
right in every case.

In our fold, however, nobody holds the old version. The fun returns the new map, the fold passes it to the next call,
and the one before is garbage. The copy protects a reader who does not exist. If nobody can read the old map again, no
code can tell a copy from the old map with one value replaced.

OTP uses this insight itself for tuples and records. Its compiler proves inside a function that an old tuple is dead,
and marks the update as `inplace`. For maps it does not, and for our fold it could not. A compiler sees one module at
a time. It sees `lists:foldl/3` without the fun, and the fun without the fold.

Functional languages have two known answers. Lean 4, Koka and Roc keep a *reference count* in each object, and a value
whose count is one may be reused. The BEAM has no reference counts for terms, and adding them would make every copy of
a pointer more expensive. Clean has *uniqueness types*, where the programmer or the compiler writes down which values
have one owner. Erlang has no place for that, and existing `.beam` files have to run unmodified. Arinsal combines a
small part of both. The loader proves what can be proved about a single function, and one word at run time carries the
proof from one function to the next.

## One word instead of a count

Each process has a word called the *map token*. It is zero, or it is the address of one map on the heap of the
process, and then it means: there is exactly one live reference to this map, and the code that is running holds it.

An update that the loader has marked compares its map with the token. If they are the same, the update writes in
place. If not, it copies as OTP does. But now something is known about the copy: it was made a moment ago, and only
this update has its address. So the copy becomes the token.

```mermaid
sequenceDiagram
    participant F as lists:foldl
    participant C as Fun
    participant H as Heap
    F->>C: get, Counters
    Note over C: Counters is not the token
    C->>H: copy with get = 1
    Note over H: the copy is the token
    C->>F: the copy
    F->>C: post, the copy
    Note over C: this is the token
    C->>H: write post = 1 into it
    C->>F: the same map
```

The first update of a fold therefore always copies. This is necessary, because the caller of the fold may still use
the map that it passed. Every following update can write in place.

## What the loader must prove

The token is only true while no second reference to the map comes into being. That can happen in many ways: the map is
stored in a tuple, sent in a message, put into ETS, captured by a fun, passed to an unknown function. So the loader
reads each function that updates maps or calls funs in a loop, follows the map through it, and places a *clear* before
every such instruction. A clear is a single store of zero to the token. From then on the map is an ordinary one, and
the next update copies.

The analysis follows the value through registers, moves, tests and branches. It has three starting points:

- the parameter of a function that calls itself, as in the loop of a hand-written server;
- the last argument of a fun, where folds pass the accumulator;
- a map that the function has built itself from an empty one.

A function is always analysed alone, and nothing is assumed about its callers. An instruction or a call that the
analysis does not know counts as one that keeps the map. So a gap in its knowledge costs speed, never correctness.

## Across the call of a fun

Within a loop that updates its own map, this is enough. In our fold it is not, since the map goes back and forth
between two functions that know nothing of each other. Suppose the fun returns a map that is the token. Is it safe for
the token to survive the return? If the caller is `lists:foldl/3`, yes: it does nothing with the result except pass it
to the next call. But the same fun may be called by a program that stores the result in a list and calls the fun with
it again. Then an update in place would change the element of the list.

So the fun has to know who called it. The answer is already there, in the *return address*. While loading `lists`, the
loader has recognised that its loop passes the result of the fun straight to the next call of the same fun. It enters
the address behind this call into a small sorted table of the module, together with the stack slot in which the loop
keeps the fun. When the fun makes a copy that could become the token, it looks its return address up in the table and
checks that the slot holds this very fun. Only then does the copy become the token.

The call itself is not changed, so a fold pays nothing for being recognised. The look-up happens once for a fold. When
the answer was yes, all later updates find the token. When it was no, the return address is written into the token
word instead. An address of code can never be equal to the address of a map, and the next update of the fun sees by
one comparison that this caller was refused already.

`lists:foldl/3` has one more peculiarity. It calls the fun for the first element itself, and then enters its loop with
the result. The loader recognises this form as well: a call of a fun whose result goes only into the right argument of
a proven loop. Without it the token would come one element later.

## When a write is allowed

Even a map that belongs to nobody else cannot always be overwritten, because the garbage collector has to be
considered too. The heap of a process is *generational*. A minor collection looks only at terms created since the last
one and relies on a rule: old terms never point to young ones. In a language without updates this is always true. An
update in place could break it, if a young tuple were written into an old map.

The usual remedy is a *write barrier*, code that records such stores. Arinsal avoids it in the same way as OTP does
for its tuples. A write is allowed if the new values are small integers, atoms or other values without a pointer into
the heap, or if the map itself was allocated after the last collection. Otherwise the update copies, and the copy is
young.

A collection also moves the map, so it clears the token. After each collection a fold copies once and then goes on in
place. The same holds for every exception, because the map may have been captured in the error reason or in the
arguments of the stack trace.

## Where it does not work

An update copies, as in OTP, in these cases:

- The map has more than 32 keys. Its update copies a path of the tree, and the result never becomes the token.
- The update adds a key, since the larger map needs a new block. The copy becomes the token, so the next update of an
  existing key is in place.
- The state belongs to an OTP behaviour. `gen_server` keeps the old state during a callback, because it has to report
  it if the callback fails.
- The function uses `try` or `catch`, is longer than 512 operations, or holds the map across an instruction that the
  analysis does not know, such as the matching of a binary or the creation of a fun.
- The fold returns the result of the fun instead of passing it on, as `lists:foldr/3` does, or the fun calls another
  fun as its last action, as in `Enum.reduce/3` over a map.
- The fold has a single element. Its only update is the first one.
- The caller of the fun was refused. Then each update of this call copies, also the second and later ones, until the
  next clear.

It does work for loops that call themselves, wherever their map comes from, for receive loops with a map as state, for
`lists:foldl/3`, `maps:fold/3` and folds of the same shape, also if the fun comes from another module, and for direct
calls of `maps:put/3` and `maps:update/3` in such code.

In 1,952 modules of OTP 29.1.1, Elixir 1.20.4 and Hex packages the loader marks 517 updates in 226 modules. It finds
85 calls of funs in loops, 217 funs and 26 maps built in place that qualify. Eight calls have the form of the first
call in `lists:foldl/3`, and two of them are confirmed: that one, and `Enum.reduce/3` over a range.

## What a program can notice

Results, messages, errors and the values in traces are those of OTP. What a program can still read never changes. But
less work and less garbage show in the accounts of the runtime:

- **Fewer collections and reductions.** An update in place allocates nothing, so a loop has fewer garbage collections,
  and is not charged the reductions of these. This shows in `process_info/2`, in `erlang:statistics/1` and in the
  trace of garbage collections. A process also gets further in one time slice, so the order in which processes run can
  differ.
- **Size of a process.** The token and what is remembered about callers take 56 bytes in each process, so
  `process_info(Pid, memory)` and the `Memory` line of a crash dump are larger by this.
- **Dead stack slots.** A slot of the stack that held the map before an update, and will never be read again, still
  points to the same place and so shows the new values. Tools that print whole stack frames show this:
  `process_info(Pid, backtrace)`, `erlang:process_display/2`, crash dumps, and the stack inspection of `erl_debugger`
  on nodes started with `+D`.

## What it costs

The analysis runs while a function is loaded. Most functions are ruled out by the kinds of instructions they contain,
and are not analysed. Instructions for one `erlang:prepare_loading/2`:

| Module | OTP | Without | With |
|---|---:|---:|---:|
| `lists` | 15,698,261 | 11,420,059 | 11,868,107 |
| `maps` | 2,843,323 | 2,130,913 | 2,199,197 |
| `compile` | 14,466,803 | 10,947,748 | 10,966,027 |
| `beam_ssa_opt` | 26,066,364 | 19,372,073 | 19,853,578 |

Starting a node that stops at once (`+S 1`, `-eval 'halt().'`, the fifth of ten starts) takes 848,811,863 instructions
with OTP, 502,583,402 without the analysis and 504,646,378 with it.

At run time a clear is one store, and the call of a fun in a loop is the call of OTP. An update in a fun loads its
return address and compares it with the token word, which makes three or four instructions on x86-64. An update of
several keys with `=>` that finds in the middle that a key is new has compared the first keys in vain, and costs about
30 instructions more. Updates that the loader has not marked execute the same code as without all this.

## Measurements

x86-64, one scheduler. The maps have 8 or 32 integer keys, and each iteration updates one key that is present. The
numbers are instructions per iteration, counted with `perf stat`. "Without" is Arinsal without the updates in place.

| Loop | Keys | OTP | Without | With |
|---|---:|---:|---:|---:|
| function that calls itself, map from `maps:from_keys/2` | 8 | 1,023.65 | 953.90 | 188.94 |
| | 32 | 1,330.03 | 1,243.87 | 296.82 |
| function that calls itself, map literal | 8 | 1,032.74 | 961.36 | 195.88 |
| | 32 | 1,344.25 | 1,261.29 | 303.79 |
| `lists:foldl/3` | 8 | 1,175.49 | 1,085.29 | 304.08 |
| | 32 | 1,522.49 | 1,461.36 | 415.24 |
| `maps:fold/3`, one iteration for each key | 8 | 472.06 | 468.42 | 355.04 |
| | 32 | 1,024.73 | 972.41 | 403.24 |

The fold over eight keys gains least, because its first update copies and there are only seven more. The times at the
beginning of this page are from the [library benchmark](../benchmarks/results.md#lists).

## Summary

- An update copies a map to protect those who still hold the old one. In a loop or a fold, usually nobody does.
- The loader proves for each function by itself that it does not create a second reference to the map it updates, or
  clears the token where it might.
- One word for each process names the map that has a single owner. An update in place is allowed only if its map is
  this one.
- A fun recognises by its return address whether its caller is a loop that only passes the result on.
- The first update, the first one after a collection, and everything that is not proved copy as in OTP.

## For those who change this code: the complete contract

The names in this section are those of the code.

### The token

**Invariant.** If `uniq_map` names a block, that block is a flatmap on this process's heap, and at most one live
reference to it exists. The word changes in these ways only:

- **Set.** A marked update that could not write in place runs the ordinary update. Its result becomes the token if it
  is a newly allocated flatmap, not the source and not a literal. A marked update of the empty map literal makes its
  fresh map the token in the same way.
- **Kept.** A marked update whose source is the token block writes in place and returns the block.
- **Cleared by generated code**, before the block can reach code about which nothing was proved.
- **Cleared by the runtime**: at every garbage collection, hibernation and other move of the heap, at every exception
  before any handler runs, when a fun of unloaded code is called, and when a breakpoint runs (call tracing, the
  debugger), since a match program reads the arguments and can keep one.
- **Set to a refused caller.** A return address is aligned to four bytes, so its primary tag is 00, that of a header,
  which no term in a register or stack slot has. It never equals anything that an update compares the word with.

### The analysis

The loader reads a whole function, up to 512 generic operations, before it transforms the first one. Functions with
`try` or `catch`, functions with debugger instrumentation, and modules that may load a NIF, which can replace any
function, are not analysed. The register model is that of OTP's bytecode validator: X registers die at calls, Y
registers live in the frame, and `trim` renumbers them. The rules for aliases are those of the compiler pass
`beam_ssa_alias`.

Which calls are known is a table that OTP does not have. `MAP_PROOF_MAPS` names `maps:put/3` and `maps:update/3`,
which return their map argument updated. `MAP_PROOF_BORROWING` names the BIFs of `erlang` that neither keep nor return
an argument: arithmetic, comparisons, type tests, `map_get/2` and others. A call matches by its import entry. The
construction of a binary is known to keep nothing.

A function gets its marks in one of these roles:

- **Linear loop**: a function that calls itself, and one of its parameters. The parameter flows through updates of
  itself, reads, moves, the same parameter of the tail call to itself, `return`, and threading sites.
- **Linear fun**: a lambda and its last user argument, which flows through updates of itself to `return`.
- **Origin**: a map that the function builds itself from the empty map literal.
- **Threading site**: a non-tail call of a fun in a linear loop. The fun is an unchanged parameter, also kept in a Y
  register, and the result takes the place of the loop's value through the tail call. `lists:foldl_1/3` and
  `maps:fold_1/4` have such sites.
- **Entry site**: such a call in a function that is no loop, followed only by `move` instructions and a tail call of
  another function of the module, which gets the result in exactly one argument. The site is confirmed if that
  function is a linear loop in this parameter, and the parameter that its sites call receives the same fun. A loop
  that clears the token before its sites, or has none, asks nothing of the fun. The loop may be defined later in the
  module, so the decision is made at the end of its code. A candidate that is not confirmed is the call of OTP and
  nothing else.

A site hands the value to the fun before anything is checked. So the token may cross it only if the checked return of
a linear fun made it, the slot held a fun running that very code, and the site calls that same fun again. A loop that
updates the value itself, that is passed a map it built, or whose sites call different funs gets a clear before each
of its sites.

What the analysis writes into the code:

| Place | Instruction | At run time |
|---|---|---|
| an update of the followed value | `put_map_assoc_owned`, `put_map_exact_owned`, `call_maps_put_owned`, `call_maps_update_owned` | writes in place if the source is the token, else the ordinary update, whose fresh result becomes the token |
| the value escapes | `clear_uniq_map` before it | the value is not followed further |
| a loop returns the value | `clear_uniq_map` before the return | the caller gets an ordinary map |
| an origin | the instructions of OTP, then `set_uniq_map` | the fresh map is the token |
| a threading site | `i_call_fun2_linear`, `i_call_fun_linear` | the call of OTP; the return address and the Y slot of the fun are in the site table |
| an entry site | `i_call_fun2_entry`, `i_call_fun_entry` | the same, if it was confirmed |
| an update in a linear fun | `put_map_assoc_linear`, `put_map_exact_linear`, `call_maps_put_linear`, `call_maps_update_linear`, with the size of the frame and the lambda | tests first whether this caller was refused; a copy becomes the token only if the fun returns to a site whose fun is of this lambda |

A linear fun whose every exit clears the token needs no caller, and its updates are the plain marked ones. A clear is
placed before the run of constructions, moves and `deallocate` that leads to its instruction, so that the loader still
fuses them as OTP does (`put_list` runs, `move_call_last`, `move_deallocate_return`). The listing of `+JDdump` numbers
each candidate for an entry site and ends with a line for each confirmed one.

The marks depend on the bytes of the module only, never on how the node was started. This matters when the same
version of a module is loaded twice. A fun entry is shared by all loaded instances with one MD5, and a site hands the
token to whichever instance the entry runs, so each of them must have the same clears.

### The site table and the caller check

The last word of the registered range of a module points to the site table in its image. The table has the number of
sites and then a pair of return address and Y slot for each, sorted by address. It takes 8 bytes and 16 for each site,
and the pointer takes 8 in every module. An address is looked up as OTP looks up the function or the line of a code
address, followed by a binary search. A purged module leaves the ranges together with its code, so code that is loaded
later at the same addresses never matches an old entry, and old code keeps its sites while a process can still return
into it.

The return address of a linear fun is read from its frame, whose size the loader knows at every instruction: on x86-64
at `rsp + 8 * frame`, or at `rbp + 8` with frame pointers, and on arm64 at `E + 8 * frame`, where every function entry
stores the link register. If it equals the token word, the caller was refused and the ordinary update runs. Otherwise
the runtime is called with the offset of the return address from the saved stack pointer and with the entry of the
lambda. An offset is passed, and not the address of the slot, because a collection during the update can move the
stack.

- If the source is the token, the map is updated in place, or the token passes to its copy.
- Otherwise the ordinary update runs. A result that is the source, because nothing has changed, decides nothing. If
  the caller were refused there, a fold whose first update changes nothing would copy until the next clear.
- For a fresh flatmap the caller is checked. The process remembers the last accepted and the last refused site with
  their slots, 24 bytes each, and the table is searched when neither fits. The slot of the living caller is read at
  every check and must hold a fun of the lambda. On a match the copy becomes the token. A mismatch, a missing site or
  a result that is no flatmap puts the return address into the token word.

Clearing the token ends a refusal. The remembered sites survive returns, escapes and collections, because they
describe code. Exceptions, funs of unloaded code and breakpoints clear them together with the token, and the purge of
a module discards those that name it, before its addresses can be used again.

`maps:put/3` and `maps:update/3` read their source where the BIF reads its arguments, after any collection. A call
that is traced or recorded by `save_calls` runs the export, as in OTP, and never makes a token.

### The guarded store

A marked update writes in place only if

1. the source is the token block;
2. it is a flatmap;
3. every updated key is in the map already. The keys are found by the walk of OTP over the keys. An update with `=>`
   only compares until it meets a key that the map lacks, then writes the part it has passed and goes on as OTP does
   from there, so no key is compared twice. A missing key of `:=` raises `{badkey, Key}`. An update of several keys
   finds all of them before it stores any value;
4. every new value is an immediate or a literal, or the whole map lies between the high-water mark and the top of the
   young heap. The next minor collection scans that part completely.

### Why no second holder exists

- **The caller of a fold** holds the initial map. This chain of calls never made it the token, so the first update
  copies.
- **A fun called from elsewhere**, by a tracer, another module or code that found it in a stack trace, is never given
  the token block, which only the frames of the chain hold. Its caller check finds no site, so no copy that it makes
  stays the token beyond its return.
- **A fun that calls a linear fun as its last action** makes that fun return to a site with another fun. The check of
  the slot fails.
- **An entry site** passes its fun a map that is never the token. The checked copy comes back to one continuation,
  moves and the tail call into the loop, which enters the loop in the state its own tail call would leave: the token
  in the parameter that it is linear in, made by the fun that its sites call.
- **An exception** clears the token first, so a map in the arguments of a `function_clause` or in `{badmatch, Map}` is
  an ordinary one.
- **A breakpoint** clears the token before its match program runs, so an argument which the program keeps, as
  `{set_seq_token, label, '$1'}` does, is an ordinary map, and so is one that a tracer module or the debugger reads.
  With `return_trace` a fun returns to the trace frame, which is no site. Trace messages are copies.
- **Old code** keeps its sites until it is purged, and a purge waits until no process returns into it. Code that is
  loaded at the same addresses is published only with a table without the old sites.
- **A fun of unloaded code** is called through the error handler, which gets the arguments. The token is cleared on
  that path.

### Files and tests

- `crates/beamops/src/map_ownership/` and `crates/beamops/src/load_code.rs`: reading ahead (`read_ahead.rs`), the
  effect of each operation (`effect.rs`), the register model (`analysis.rs`), and the analysis with its marks
  (`linear.rs`). The rules and the instructions are in `crates/beamops/tab/{x86,arm}/ops.tab`.
- `crates/beamasm/src/x86/{instr_fun.rs, instr_call.rs, instr_map.rs}` and
  `crates/beamasm/src/arm/{fun.rs, instr_call.rs, map.rs}`: the generated code.
- `crates/vm/src/beamasm_integration.rs` and `crates/vm/src/beam_ranges.rs`: the site table and its look-up.
  `crates/vm/src/beam_common/raw.rs`: the caller check and the guarded store.

Tests:

- `crates/vm/tests/process/rt_map_token.rs` compares folds and loops with OTP for every way in which the accumulator
  can be reached from elsewhere: process dictionary, ETS, messages, stack traces, trace messages, the environment of
  funs, error handlers, iterators, BIFs and NIFs that return their argument, `save_calls`, `return_trace`,
  hibernation, and a reload or purge in the middle of a fold. It also covers a reload of the same version under other
  debugger flags, a load at the addresses of purged code while a fold runs, a linear fun compiled with
  `+line_coverage` whose `badkey` must carry its own line, and a traced and a saved `maps:put/3` whose result is its
  argument. Its fixture `rt_map_entry.erl` has the entry sites: loops and functions that keep what they are handed,
  that iterate another fun or are linear in another parameter, results handed on twice, exceptions, a collection, a
  match program, and a reload between the entry call and the loop. Nested folds and loops also run with `+JPperf fp`
  on Linux x86-64.
- `crates/vm/tests/process/rt_map_ownership.rs` compares the results of every case that must be written in place, and
  of every case that must not.
- `crates/vm/tests/process/rt_map_token_fuzz.rs` runs 100 fixed seeds of `tools/map_token_fuzz/`, and `run.sh` there
  runs any others. These are random programs of updates, folds, loops, guards, exceptions, collections, traces and
  reloads, each of them in 13 configurations of heap and garbage. A program keeps versions of its maps together with
  the text they had, and compares them at its end. The same file runs the shapes that `elixirc` makes.
- `crates/vm/tests/beamasm/map_ownership_marks.rs` checks from the listing of the JIT which updates, sites, candidates
  and funs are marked and confirmed.
- `crates/vm/tests/beamasm/transform.rs`, `crates/vm/tests/beamops/erts_tables.rs` and `erts_programs.rs` check that
  every module of OTP and Elixir loads into the instructions of OTP, once those above are mapped to the ones that OTP
  has in their place.
- `crates/vm/tests/gc/map_single_update_gc_differential.rs` compares the garbage collections of updates of one pair.
  The unit tests of `crates/vm/src/beam_common.rs` cover the guarded store, and an update that continues the merge of
  OTP where the walk in place has stopped.
- `crates/beamops/src/map_ownership/linear/tests.rs` checks the size of the frame at each instruction, for every form
  of `allocate`, `trim` and `deallocate`, for branches, loops and paths that meet with different frames, and which
  entry candidates are confirmed.
