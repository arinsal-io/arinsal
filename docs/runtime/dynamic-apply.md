# Calls to a module and function known at run time

`Mod:Fun(Args)` with variables for the module or the function, and `apply/3`, find the function
when the call is made. Behaviour callbacks, protocol dispatch and most plug-in style code do this
for every event. The call must reach the function as it is at that moment: the newest version after a
module was loaded, the error handler after it was deleted, the trace when somebody traces.

OTP looks the function up in the export table of the active code: it hashes module, function and
arity, reads the bucket, and compares the entries of the bucket through two pointers each. That is
about five cache lines that nothing else in the call needs. A program with many modules has them
spread over megabytes. What the search finds is always the same, though: the entry of a function never
moves, only the address in it changes. Arinsal remembers the entry and reads the address at every call.

## What stays the same

Results, exceptions and their stack traces, `error_handler` and `$handle_undefined_function`, call
tracing, code loading, `apply/3` of `apply/3`, and reductions.

## Why a remembered entry is never out of date

An export entry is created once for a module, function and arity, whether the function exists or
not. It is never freed and never changes its name. Loading, deleting and purging code and setting
trace patterns change the addresses inside the entry, and a call reads the address after it has found
the entry. A remembered entry is therefore as current as one from the table.

## What a scheduler remembers

Each scheduler keeps the 1,024 exports it called this way last, in a table of 8 KB indexed by a hash of
module, function and arity. A call reads one slot and compares the three words with the export it
names. If they match, that is the export. If not, the call looks in the export table as OTP does and
puts the result in the slot.

The comparison also proves that the two terms are atoms, so a remembered call needs no separate checks for that. The
tail calls of `error/1,2,3`, `exit/1` and `throw/1`, which prepare the stack trace for the exception,
always take the ordinary path.

## Measured effect

Ryzen 7 9700X (Zen 5), one scheduler, pinned, median of three interleaved runs; user cycles for
one round. "Before" and "After" differ only in this change.

| Workload | OTP 29.1.1 | Before | After |
|---|---:|---:|---:|
| 8 calls of 8 functions | 561 | 250 | 165 |
| 8 calls of one function | 564 | 252 | 163 |
| 1,000 calls of 1,000 functions | 122,107 | 93,694 | 80,844 |

The last row has more functions than fit without sharing slots, so a part of the calls still goes
to the export table.

Tests: `crates/vm/tests/code/dynamic_apply_differential.rs` against OTP 29.1.1, with the same calls
repeated on every scheduler: functions that are loaded, replaced, deleted, purged and traced between
the calls, 20,000 different exports, undefined functions, tail calls of the exception BIFs, and terms
that are no atoms.
