# Calls to a module and function known at run time

`Mod:handle_event(Event, State)` looks like an ordinary call, but the runtime does not know the function until the
call is made. Behaviour callbacks, protocol dispatch and most plug-in code work this way. A third of the time of
such a call can go into a question that was answered a moment ago. In a loop that makes the same eight calls again
and again, each of them takes 31 CPU cycles when the function is searched every time, and 21 when the scheduler
remembers what it found the last time.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Finding the function | lookup in the export table at every call | a *method lookup cache* in front of the same table |
| Data structure | hash table with chains, shared by all schedulers | direct-mapped array of 1,024 pointers for each scheduler |
| Work for each call | O(1), about five cache lines | O(1), one slot and the entry it points to |
| Invalidation when code changes | | not needed |
| Memory | | 8 KB for each scheduler |
| 8 calls of 8 functions | 561 cycles | 165 cycles, 250 without the cache |
| Cost | | a call that misses reads and writes one slot in addition to the lookup |

## How OTP finds the function

For every module, function and arity that somebody calls from outside, the runtime has one *export entry*. It
contains the name and the address of the code. A call such as `lists:map(F, L)` names its function in the source, so
the loader puts a pointer to the entry into the generated code, and the call only has to read the address.

For `Mod:Fun(Arg)` the entry has to be found first. OTP computes a hash from module, function and arity and looks in
the hash table that holds all entries. The lookup takes no lock. It reads the head of the table, the bucket, the
element of the chain and then the entry itself, to compare the name. That is about five cache lines that nothing
else in the call needs, and in a program with many modules they are spread over megabytes.

Searching anew each time has an obvious advantage: the call always finds the function as it is at this moment. After
a new version was loaded it must run the new code, after a deletion it must reach the error handler, and while
somebody traces the function it must produce a trace message. A cache that returned an old answer in one of these
cases would be a bug.

## What may be remembered

The way out is to look at what exactly changes. An entry is created once for a module, function and arity, whether
the function exists or not. It is never freed and never gets another name. Loading, deleting, purging and tracing
change only the *address inside* the entry. So the runtime may remember the entry for as long as it likes, provided
that it reads the address anew at each call. There is then nothing to invalidate.

This is a *method lookup cache*, known from the first fast Smalltalk systems. Those have to clear their cache when a
method is redefined, because they remember the code. We remember the place where the address of the code stands.

The usual alternative is an *inline cache*, which keeps the last target beside each call in the code. It suits
languages in which nearly every call is dynamic. Here it would need changeable data for each call site, and several
schedulers that run the same code with different callback modules would keep overwriting it for each other. A table
for each scheduler is written by one thread only and needs neither locks nor atomic operations.

## One call

Say a scheduler runs `Mod:handle_event(Event, State)` with `Mod = my_logger`.

1. It computes the same hash as OTP from the three parts of the name, and takes 10 bits of it as the number of a
   slot.
2. It reads the slot, which contains a pointer to an export entry or nothing.
3. It compares the three words of the name with those in the entry. If they are equal, this is the entry. If not,
   the scheduler looks in the export table as OTP does, and writes the result into the slot.
4. It reads the address for the current version of the code from the entry and jumps there.

The comparison has a useful side effect. The entry contains two atoms, so if the words are equal, `Mod` and the
function are atoms as well, and the separate checks for that are not needed after a hit.

The array is *direct-mapped*: each function has exactly one slot, and a new one replaces the old one. Two functions
with the same slot that are called in turn therefore both miss each time. Such a call costs what it costs in OTP,
plus the look at the slot.

`apply/3` with an argument list uses the same cache after it has unpacked the list.

## What a program can notice

Only the time. Results, exceptions with their stack traces, `error_handler` and `$handle_undefined_function`, call
tracing, code loading, `apply/3` of `apply/3`, and reductions are those of OTP.

## Measurements

AMD Ryzen 7 9700X (x86-64), one scheduler, pinned to a core, median of three interleaved runs. The numbers are user
cycles for one round of the loop. "Before" is Arinsal without the cache, so only the step from "Before" to "Now" is
the subject of this page. The step from OTP to "Before" has other causes.

| Workload | OTP 29.1.1 | Before | Now |
|---|---:|---:|---:|
| 8 calls of 8 functions | 561 | 250 | 165 |
| 8 calls of one function | 564 | 252 | 163 |
| 1,000 calls of 1,000 functions | 122,107 | 93,694 | 80,844 |

The last row shows the limit. If a hash distributes 1,000 functions at random over 1,024 slots, only about four in
ten have a slot for themselves. The others drive each other out, so a large part of the calls still goes to the
export table.

## Summary

- A call with a variable module or function has to search for the function, and OTP does so every time.
- The entry that the search finds never moves and is never freed. Only the address in it changes.
- So each scheduler keeps the entries it found last, and reads the address at each call. New code and traces take
  effect at once, without any invalidation.
- A program that calls many hundreds of functions in turn this way gains less, because they share slots.

## For those who change this code: hints and tests

The cache belongs to the data of a normal scheduler; dirty schedulers run no Erlang code and have none. The slot is
the hash of the export table multiplied by the constant of Fibonacci hashing, and of the product the top 10 bits.
The correctness depends on two properties of export entries: they are never freed, and all versions of the code
share one entry. Whoever changes one of them has to change the cache too.

Two kinds of calls need care. `erlang:apply/3` itself is unwrapped before the lookup and is never remembered. Tail
calls of `error/1,2,3`, `exit/1` and `throw/1` always take the ordinary path, because they prepare the stack trace
of the exception.

The tests in `crates/vm/tests/code/dynamic_apply_differential.rs` compare with OTP 29.1.1 and repeat the same calls
on every scheduler. They cover functions that are loaded, replaced, deleted, purged and traced between the calls,
20,000 different exports, undefined functions, tail calls of the exception BIFs, and terms that are no atoms.
