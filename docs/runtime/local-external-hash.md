# The hash of a local external term

`term_to_binary(Term, [local])` makes a binary that only the runtime instance that made it can read. It starts with a 32-bit hash of its contents, seeded with a number that every start of the runtime chooses anew. `binary_to_term/1` refuses a binary whose hash does not match. This detects a binary that was damaged, or that comes from another instance or an earlier start.

Since nobody else reads the value of the hash, only its ability to find such a binary counts. Arinsal uses a function that is quicker to compute and just as sensitive to each bit of the input.

Not only programs use such binaries. A send through the [message protocol of a socket](inet-port-protocol.md) puts one with a reference in it in front of the data, and the driver reads it back to address its reply. Such a send computes the hash twice, over about 20 bytes.

## What stays the same

- The format of the binary, its size, and the place of the hash in it.
- The terms that are read back and the binaries that are refused with `badarg`, for `term_to_binary/2`, `term_to_iovec/2` and `binary_to_term/1,2`.
- The work per time slice. The hash counts blocks of 12 bytes as in OTP, so long terms yield after the same number of bytes and cost the same reductions.
- `erlang:phash2/1,2`, and the hashes of ETS and maps. They are other functions.

The value of the hash differs from the one OTP would compute. It also differs between two starts of the same runtime.

## The function

OTP 29.1.1 uses a hash that mixes each block of 12 bytes in nine dependent rounds of two subtractions, a shift and an exclusive or. Arinsal multiplies: the state and 8 bytes of the block form one 64-bit factor, the other 4 bytes and a constant the second, and the two halves of the 128-bit product are combined into the new state. That is one multiplication per block on x86-64 and two on arm64. The length goes into the last step.

A multiplication of this kind changes about half of the bits of the result for any change of its input, which is what the check needs. Like the hash of OTP, it protects against accidents and against reading a term of another instance. It is not a signature.

## Measured effect

Ryzen 7 9700X (Zen 5), one scheduler, user mode, per operation. The sends were measured through the message protocol, before [the answer of a TCP send became its return value](inet-send.md):

| Benchmark | Instructions before | After | OTP 29.1.1 |
|---|---:|---:|---:|
| `gen_tcp:send/2` and `gen_tcp:recv/2` over loopback | 7,693 | 7,238 | 18,622 |
| `gen_tcp:send/2`, `{active, true}` receiver | 9,448 | 8,985 | 18,770 |

Tests: every single-bit change, length and seed in `crates/external`, and `local_terms_are_read_back_or_refused` in `crates/vm/tests/inet/inet_port_exec.rs` against OTP 29.1.1.
