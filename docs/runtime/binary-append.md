# Appending to a binary in the JIT

Many Erlang loops build their result by appending to a binary:

```erlang
f(<<H, T/binary>>, Acc) -> f(T, <<Acc/binary, (g(H))>>);
f(<<>>, Acc) -> Acc.
```

`base64:encode/1` and `base64:decode/1` are of this kind, and so is much code that produces text. Each turn has very
little to do: put a few bytes at the end and note the new length. If the runtime has to be called for that, the way
there and back is a large part of the whole. With these steps in generated code instead, `base64:decode/1` of 1 KB
takes 8,399 CPU cycles, a quarter less than the 11,371 before.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Append to a binary that nobody else sees | in place, by a C function | in place, by a fragment of generated code |
| Way to it | switch to the stack of the runtime, save and load registers | a plain call inside generated code |
| Growth of the buffer | by doubling, amortised O(1) per byte | the same, by the same function |
| Data structures, memory | | the same |
| `base64:decode/1`, 1 KB | 10,748 cycles | 8,399 cycles |
| Cost | | an append with more to do makes a few checks before it calls the function |

## Appending in place

A binary never changes for the program, so in principle `<<Acc/binary, X>>` makes a new one, and a loop over *n*
bytes would copy O(*n*²) bytes. OTP avoids that in two steps.

The first is a buffer with spare room, as many languages have it for their string builders. When a buffer is full,
the new one gets twice the size that is needed, and above 16 MB only 20 % more than needed. The bytes are then
copied a constant number of times on average.

The second step is due to the compiler. In a loop like the one above, it can often prove that nobody else holds a
reference to the accumulator. Then the old value is dead as soon as the new one exists, and the runtime may change
it where it lies. This is a *destructive update*, and the compiler marks it with a flag of its own, the *private
append*. An append without this proof has to create a new small heap object for each new value. A private append
changes the length in the existing one.

Three objects take part:

```mermaid
flowchart LR
    A["accumulator<br/>on the process heap<br/>end = 24 bits"] --> R["reference<br/>on the process heap"]
    R --> B["binary, outside the heap<br/>capacity = 256 bytes<br/>used = 3 bytes<br/>flags: writable, being appended"]
```

To append one byte, the runtime checks that there is room, sets the end to 32 bits and the used size to 4 bytes, and
tells the code that writes the byte where to put it.

## Where the time goes

OTP does this in a C function. Generated code cannot simply call it. Erlang code runs on the stack of the process,
and C code needs the stack of the scheduler thread. The JIT also keeps the top of the heap and the number of
reductions in machine registers, which have to be stored before the call and loaded afterwards. For a function that
does real work this does not matter. Here the work is a handful of additions and stores, because the buffer is
almost never full.

So Arinsal has these few steps as a fragment of machine code. It exists once and is shared by all appends. It uses
scratch registers only, so nothing has to be saved, and it stays on the stack of the process. The fragment does what
the function does when there is room:

1. It checks that the binary is still being appended to and that the new bits fit into its capacity.
2. It writes the new end into the accumulator and the new used size into the binary.
3. It adds the growth to the count of binary memory of the process. The garbage collector uses this count to decide
   when to run, and it has one for the young and one for the old generation. The reference decides which of them is
   right.
4. It hands the start of the buffer and the old end to the code that writes the segments.

## When the runtime is still called

Everything else goes to the function of the runtime, as in OTP:

- The buffer is full and has to be replaced by a larger one.
- It is the first append after a garbage collection. The collector may take unused room away from a binary to which
  nothing is appended any more, and it recognises such binaries by a flag that it clears at each collection. The
  function sets the flag again.
- A tracer has received the binary. It may no longer change in place, and the function makes a copy.

These cases are rare in a loop, and each of them costs the few checks of step 1 in addition.

## What a program can notice

Only the time. Results, exceptions, reductions, the growth of the buffer, the count of binary memory, and with it
the moments of garbage collection are those of OTP. Like OTP, Arinsal charges reductions when a buffer is replaced
and none for the other appends. The code of an append is shorter, so the offsets that a crash dump prints after a
function name differ.

## Measurements

AMD Ryzen 7 9700X (x86-64), one core, user mode, per call, medians of five rotated runs. "Before" is Arinsal with a
call of the function for each append.

| Benchmark | Unit | OTP 29.1.1 | Before | Now |
|---|---|---:|---:|---:|
| `base64:decode/1`, 1 KB | cycles | 10,748 | 11,371 | 8,399 |
| | instructions | 59,107 | 60,020 | 48,300 |
| `base64:encode/1`, 1 KB | cycles | 10,328 | 9,986 | 8,179 |

## Summary

- When nobody else sees the accumulator, a binary can be extended in place, in a buffer that doubles when it is
  full. OTP and Arinsal both do this.
- In the common case only a few steps are left to do, too few to be worth the way into the runtime and back.
- Arinsal does the common case in generated code and leaves the others to the same function as OTP.

## For those who change this code: hints and tests

The fragment exists for x86-64 and arm64. It has to change exactly the fields that the function of the runtime
changes, in particular the count of binary memory, in whole words and for the right generation. Otherwise
collections would happen at other moments than in OTP. A loop that the [tier-2 JIT](tier2-jit.md) has compiled uses
the same fragment.

If the fragment calls the runtime, it first takes its own return address from the stack of the process. The code for
errors expects the stack as its caller left it.

The tests in `crates/vm/tests/gc/bs_private_append_grow.rs` compare results, reductions and traces with OTP: buffers
that grow several times, appends across a garbage collection, sizes that are no whole bytes, and an accumulator that
a tracer has received. `crates/beamasm/src/x86/instr_bs/tests.rs` checks that the code around the fragment is the
code of OTP.
