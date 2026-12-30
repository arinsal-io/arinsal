# The hash of a local external term

A process that sends on a socket through the [message protocol of a port](inet-port-protocol.md) puts a small binary
in front of its data. The binary holds a reference, and the driver reads it back to address its answer. It is made
with `term_to_binary(Ref, [local])`, and before it is trusted, a hash of its contents is checked. So each such send
computes a hash twice, over about 20 bytes. With another hash function, a send and receive over loopback takes 455
instructions less.

This page explains what the hash is for, why it could be exchanged, and three cases in which OTP 29.1.1 refuses its
own binaries or accepts damaged ones.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Hash function | Bob Jenkins' hash with three 32-bit words | folded multiplication: a 64 × 64-bit product, both halves combined |
| Work for a block of 12 bytes | nine rounds, each waits for the one before | one multiplication on x86-64, two on arm64 |
| State | 96 bits | 64 bits |
| Result, seed | 32 bits; a new number for each start of the runtime | the same |
| `gen_tcp:send/2` and `recv/2` | 18,622 instructions in total | 7,693 with OTP's hash, 7,238 with the new one |
| Cost | many dependent steps | none that a program can see; the value of the hash differs |

## What the hash protects

A pid or a reference in an ordinary external term carries the name of its node. If distribution is started or stopped,
the node gets another name, and a reference that was encoded before is no longer the same reference when it comes
back. For a driver that answers a second later this would be a problem. So `term_to_binary(Term, [local])` leaves the
name out and only says "this node".

But then nothing in the binary tells which node that is. Read by another node, or by the same node after a restart, it
would give a reference to something else. That would not be an error message but a wrong term.

So the binary begins with a 32-bit hash of its contents, and the hash is seeded with a number made from the time of
the start, the host name and the number of the operating system process. `binary_to_term/1` computes the hash again
and refuses the binary if it does not match. This finds a binary that was damaged, one from another node, and one from
an earlier start.

Nobody else reads the hash. The format does not promise how it is computed, and no other program could compute it,
since it does not know the seed. So only one property counts: a changed binary must almost never have the same hash.
Any function with this property will do, and we can take the quickest.

## Mixing by multiplication

A good hash lets every bit of the input influence every bit of the result. The function of OTP does this with simple
operations: subtract, shift, exclusive or, in nine rounds for each 12 bytes. Each round needs the result of the round
before, so the processor cannot do them side by side. When the function was designed, multiplication was slow, and
this was the better way.

Today a processor multiplies two 64-bit numbers in a few cycles, and multiplication mixes very well: every bit of one
factor influences all higher bits of the product. The lowest bits of the product are mixed badly and the highest ones
well, so we take the full 128-bit product and combine its two halves with an exclusive or.

For each block of 12 bytes:

```
first factor   =  state          xor  bytes 1 to 8
second factor  =  a constant     xor  bytes 9 to 12
product        =  first factor * second factor        128 bits
state          =  upper half     xor  lower half
```

The length of the data goes into the last step, so data that only differ in zeros at the end do not get the same hash.

A change of any input bit changes about half of the bits of the result, which is what the check needs. Like the hash
of OTP, it protects against accidents and against reading a term of another instance. It is not a signature, and it
does not protect against somebody who wants to deceive.

## Funs

OTP 29.1.1 cannot encode a fun with the option `local`. It writes one more header in front of each integer inside the
encoding of the fun. A binary with a local fun is then refused by the node that made it, and
`term_to_binary(fun lists:map/2, [local])` stops the node, because the header was not counted in the size.

Arinsal writes the header once, in front of the whole term, as for every other term. So a term with funs in it is read
back by the runtime that made it. `external_size/2` gives the size of the binary in both.

## I/O vectors

`term_to_iovec(Term, [local])` gives the same bytes as `term_to_binary(Term, [local])`, but in several binaries. So
the hash has to be computed over pieces, and must not depend on where the pieces are cut.

The hash takes 12 bytes at a time, and fewer than 12 are left at the end. If these last bytes lie in more than one
piece, OTP 29.1.1 counts only those in the last one. It gets another hash, and the node refuses its own term: of
`{binary:copy(<<1>>, N), a}` with N from 100 to 115, it refuses 10 of 16.

Arinsal counts all the last bytes, so every such term is read back.

## Large binaries

A large binary cannot be checked in one go, because the process must yield now and then. `binary_to_term/1` checks up
to 512,000 bytes in one time slice.

If the check does not end in the slice in which it began, and nothing follows the term, OTP 29.1.1 does not continue
it. It returns the term with its hash unchecked. So it accepts a large binary that was damaged, or that another node
wrote. A process that has used most of its slice before the call sees the same with a binary of a few hundred bytes.

Arinsal continues the check in the next slice and refuses such a binary. The call then counts the reductions for the
whole check, one for each 128 bytes, as OTP does where something follows the term.

## What a program can notice

The value of the hash is not the one OTP would compute. It also differs between two starts of the same runtime, as in
OTP. Except for the three cases above, the same terms are read back and the same binaries are refused with `badarg`.

The format of the binary, its size and the place of the hash in it are the same. The hash counts its work in blocks of
12 bytes as in OTP, so long terms yield after the same number of bytes and cost the same reductions.

`erlang:phash2/1,2` and the hashes of ETS and maps are other functions and have not changed.

## Measurements

Ryzen 7 9700X (Zen 5), one scheduler, user mode, instructions for each operation. The sends were measured through the
message protocol, before [the answer of a TCP send became its return value](inet-send.md).

| Benchmark | OTP 29.1.1 | Arinsal with OTP's hash | Arinsal |
|---|---:|---:|---:|
| `gen_tcp:send/2` and `gen_tcp:recv/2` over loopback | 18,622 | 7,693 | 7,238 |
| `gen_tcp:send/2`, `{active, true}` receiver | 18,770 | 9,448 | 8,985 |

## Summary

- The hash lets a runtime refuse local binaries that are damaged or not its own. Nobody else computes it, so the
  function could be exchanged.
- One multiplication for each 12 bytes replaces nine dependent rounds.
- Funs, I/O vectors and large binaries are encoded and checked correctly, where OTP 29.1.1 gets them wrong.

## For those who change this code

The hash over one block, over a block in several time slices and over an I/O vector must be equal for equal bytes. The
high half of the second factor must never be zero, which the constant ensures.

Tests:

- `crates/external/src/local_hash.rs`: every single-bit change, length and seed, every budget of a time slice, and
  every cut of an I/O vector.
- `local_terms_are_read_back_or_refused` in `crates/vm/tests/inet/inet_port_exec.rs`: comparison with OTP 29.1.1.
- `crates/vm/tests/bifs/term_to_binary_local.rs`: every kind of term with every option, funs among them, I/O vectors
  cut at every place of the last 12 bytes, and changed binaries whose check ends in another time slice.
