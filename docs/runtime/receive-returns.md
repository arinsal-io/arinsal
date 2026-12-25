# Leaving a `receive` with an empty queue

A `receive` first looks for a message. The JIT does this in a shared piece of code that every `receive` calls. With a message it returns to the clause that follows. With an empty queue OTP 29.1.1 takes the return address off the stack and jumps straight to the instruction that makes the process wait.

Arinsal returns in both cases, and a branch after the call goes to the wait. The process does the same steps, and the processor sees a return for every call.

## Why

A processor predicts where a return goes from a small stack of its own. Each call pushes an address, each return pops one. A call that is never returned from leaves its address on that stack. From then on every return pops the address of the call before the right one, and each of them is predicted wrong until the stack runs empty.

A process that waits in a `receive` does so at the bottom of a few Erlang calls, for example `gen:do_call`, `gen:call` and the function that called the server. When the reply comes, it returns through all of them. Each of these returns was predicted wrong.

## What stays the same

The process is suspended at the same instruction with the same stack, reductions and flags. Yielding in a `receive`, and handling signals that end or suspend the process, does not go through this return.

The code of a `receive` is two bytes longer: the branch replaces loading the address of the wait.

## Measured effect

Ryzen 7 9700X (Zen 5), one scheduler, "Before" and "After" differ only in this change. The machine was shared with other work, and the cycles of repeated runs differed by more than this change saves, so only counts are given.

| Loop of `gen_server:call/2` | Before | After |
|---|---:|---:|
| mispredicted returns per call | 2.0 | 0.0 |
| instructions per call | 6,266 | 6,266 |

In a TCP proxy the returns after a wait are about 2 of the 20 mispredicted returns per transaction. Most of the others follow a system call, which leaves the processor's stack in the same state, and stay.

Tests: `crates/vm/tests/beamasm/native_sig_fetch.rs`, and the byte comparison with the code of OTP 29.1.1 in `crates/vm/tests/beamasm/x86_module_dump.rs`, where this branch is the only expected difference of the instruction.
