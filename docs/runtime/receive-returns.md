# Leaving a `receive` with an empty queue

A processor does not wait until it knows where a `return` goes. It guesses, and it is almost always right, because
every return belongs to a call that it has seen before. But in a loop of `gen_server:call/2`, in which nothing
unusual happens, exactly two returns per call were guessed wrong. Each time the processor had to throw away the work
it had begun and start again at the right place.

The cause was a single jump, in the code that every `receive` runs when its queue is empty. This page explains what
a jump has to do with returns that come much later, and how the two wrong guesses went to zero without one
instruction more.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Structure | one shared piece of code that looks for a message, called by every `receive` | the same |
| Way out with a message | return to the `receive` | the same |
| Way out with an empty queue | forget the return address, jump straight to the wait | return with a flag; a branch after the call goes to the wait |
| Calls and returns, as the processor sees them | one return is missing for each wait | in balance |
| Size of a `receive` | x86-64: 20 bytes; arm64: 3 instructions | x86-64: 22 bytes; arm64: 3 instructions |
| Wrongly predicted returns per `gen_server:call/2` | | 0.0, and 2.0 with the jump |
| Cost | | on x86-64 two bytes for each `receive` |

## How a processor predicts a return

A modern core works on many instructions at the same time, far ahead of the one that is just being finished. When it
meets a `return`, it does not know yet where the program goes on, because the return address must first be read from
memory. For this it has a small stack of its own, the *return stack buffer*. Each `call` pushes the address after
it, and each `return` pops one. As long as calls and returns come in pairs, the prediction is perfect, and it costs
nothing.

The stack holds only addresses, though. It does not know which call an address came from. If a program leaves a
function in another way than by a return, the address stays on the stack, and from then on every return finds the
address of the call *before* the right one.

## A shortcut that costs more than it saves

The JIT compiler of OTP compiles a `receive` in a sensible way. To look for the next message takes a lot of steps,
so the code for it exists only once, and each `receive` calls it. If there is a message, this code returns, and the
clauses of the `receive` follow.

If the queue is empty, the process has to wait, and the instruction for that is somewhere else in the function. OTP
hands its address to the shared code. When no message is found, the shared code drops its return address and jumps
directly to the wait. Why return first, if one knows where to go? This saves a branch in the `receive`. But for the
processor it is a call without a return.

The price comes later. A process that waits in a `receive` does so at the bottom of some Erlang calls. In a
`gen_server:call/2` with a pid two of them are open: our program has called `gen_server:call/2`, which has called the
module `gen`. (The calls inside `gen` are tail calls and leave nothing behind.) When the answer has come, the process
returns through both:

```
 return stack buffer after the jump                   the returns that follow

 top →  address after the look for a message      ←  predicted for the return into gen_server:call
        address in gen_server:call                ←  predicted for the return into our program
        address in our program                    ←  predicted for the next return after that
```

The one address too many shifts all predictions by one, until the stack is empty. The two returns of the call are the
two wrong guesses.

## Returning in both cases

The remedy is to return always. The shared code tells the `receive` by a flag whether it has found a message, and
the `receive` begins with a branch: without a message, go to the wait. The processor predicts this branch from its
history, like any other, and the return is in its place.

It costs no instruction more, because the address of the wait does not have to be handed over any more. On arm64 the
code has the same length, and on x86-64 it is two bytes longer.

There are other ways out of this code: the process has used up its time slice, or a signal ends or suspends it.
These leave it as in OTP. They are rare compared with a wait.

## What a program can notice

Nothing but the time. The process is suspended at the same instruction with the same stack, reductions and flags.

## Measurements

AMD Ryzen 7 9700X (x86-64), one scheduler, a loop of `gen_server:call/2`. "Jump" is Arinsal with the way out that OTP
uses.

| Per call | Jump | Return |
|---|---:|---:|
| wrongly predicted returns | 2.0 | 0.0 |
| instructions | 6,266 | 6,266 |

We give counts and no times. The cycles of repeated runs differed by more than this change saves.

Not every return can be saved in this way. In a TCP proxy about 20 returns per transaction are predicted wrong, and
only about 2 of them came from waiting. Most of the others follow a system call, which leaves the return stack
buffer in the same state.

## Summary

- A processor predicts returns with a small stack of the calls it has seen. The prediction needs one return for each
  call.
- OTP leaves the look for a message by a jump when the queue is empty. This makes the returns that follow go wrong.
- Arinsal returns with a flag and then branches. The number of instructions is the same.

## For those who change this code: comparing with the code of OTP

The generated code is compared with that of OTP 29.1.1, and this is an intended difference. On x86-64 the shared
code returns with the zero flag set when the queue is empty, and `jz` follows the call; on arm64 it returns zero in
the register of the result, and `cbz` follows. The code after a `receive` can move by the two bytes, so the padding
before a later local call may differ as well.

The tests are `crates/vm/tests/beamasm/x86_module_dump.rs`, which compares every byte of a function and knows this
difference, the comparison of the shared code with that of OTP in `crates/beamasm`, and
`crates/vm/tests/beamasm/native_sig_fetch.rs`, which runs a `receive` against OTP while messages, exits, links,
monitors and timeouts arrive.
