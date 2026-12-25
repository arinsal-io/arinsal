# Appending to a binary in the JIT

A loop such as `f(<<H, T/binary>>, Acc) -> f(T, <<Acc/binary, (g(H))>>)` builds its result by appending. A binary never changes for the program, so each turn makes a new one. When the compiler can prove that nobody else sees the accumulator, it emits a *private append*: the accumulator is extended in place. `base64:encode/1` and `base64:decode/1` are loops of this kind, and so is much code that produces text.

OTP 29.1.1 calls the C function `erts_bs_private_append_checked` for every private append. The call switches from the Erlang stack to the runtime's stack, stores the heap and reduction registers, and loads them again afterwards. The function itself has little to do when the binary still has room, which is nearly always, because it doubles when it grows.

Arinsal does the same steps for this common case in a code fragment that the JIT shares between all appends. It is entered with a plain call and uses scratch registers only, so nothing has to be stored. When there is more to do than extend the binary, it calls the function of the runtime.

## Observable differences

None. Results, exceptions, reductions, the growth of the binary, the count of binary memory and so the moments of garbage collection are the same. The machine code of an append is shorter, so offsets that a crash dump prints after a function name differ.

## What the fragment does

1. It checks that the binary is still being appended to and that the new bits fit in the memory it has.
2. It sets the new size in the accumulator and in the binary.
3. It adds the added words to the process's count of binary memory, in the young or the old generation, depending on where the reference to the binary lives. The garbage collector uses that count to decide when to run.
4. It tells the code that writes the segments where to start.

In every other case the fragment calls the same runtime function as OTP:

- the binary is full and has to be moved to a larger block,
- it is the first append after a garbage collection, which may have shrunk the binary and ended the appending,
- a tracer has received the binary, so it must no longer change in place.

## Measured effect

Ryzen 7 9700X (Zen 5), one core, user mode, per call, medians of five rotated runs of the plain release build.

| Benchmark | | erts 29.1.1 | Before | After |
|---|---|---:|---:|---:|
| `base64:decode/1`, 1 KB | cycles | 10,748 | 11,371 | 8,399 |
| | instructions | 59,107 | 60,020 | 48,300 |
| `base64:encode/1`, 1 KB | cycles | 10,328 | 9,986 | 8,179 |

arm64 has the same fragment.
