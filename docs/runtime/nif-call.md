# Calling a NIF

A NIF is a C function that Erlang code calls like any other function. One that returns its argument needs two
instructions. On OTP 29.1.1 a turn of a loop that calls it takes 176, while the same function written in Erlang takes 38.
So 138 instructions have to do with its being a NIF. For long calculations in C this does not matter. For the
many small NIFs that read a counter, hash a key or compare two binaries, the way into the function can cost more than
the function.

Most of these instructions prepare for things that this NIF never does: allocate memory, raise an exception, keep a
temporary buffer. In Arinsal such a turn of the loop takes 84 instructions, and the libraries do not have to be
compiled again.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Environment of the call (`ErlNifEnv`) | built for each call, in the stack frame of a C function | one for each scheduler, kept between the calls |
| What is written before a call | all its fields | the 4 that change |
| Way from generated code to the NIF | through a C function of the runtime | direct |
| Work after the call | every step, each finding that it has nothing to do | one test of a word that says what was left behind; the steps only if it is not zero (*lazy cleanup*) |
| Functions that a NIF calls for each argument, such as `enif_get_int` | several nested functions | compiled into one |
| A NIF that returns its argument | 176 instructions, 13.8 ns | 84 instructions, 5.2 ns |
| Cost | | functions of the NIF interface that leave work behind must say so |

## What a call has to prepare

A NIF gets an *environment* as its first argument. For the author of the NIF it is an opaque pointer that has to be
passed to every `enif_` function. For the runtime it is the place where the call keeps its books:

```
 library     whose NIF this is
 process     whose heap terms are built on
 heap top    where the next term goes
 heap end    where the heap ends
 fragment    extra memory, when the heap was too small
 temporary   buffers to free when the NIF returns
 exception   whether one was raised
```

OTP calls a C function from the generated code, and this function does what one expects. It creates an environment and fills in
all its fields. It notes in the data of the scheduler that a NIF runs, calls the NIF, and removes the note. Then it
writes the heap top back to the process, or the size of the last fragment, frees the temporary buffers, looks whether an
exception was raised, and asks whether the process should collect garbage.

This is plainly correct. Every call begins with a fresh environment and ends with a clean one, no matter
what the NIF has done. But look at a NIF that adds two integers. Three of the seven fields are set to zero, are never
touched, and are then read again to find that they are zero.

## An environment that stays

These three fields are zero at the beginning of a call, and nearly always at its end. So we can turn the duty
around. The environment is not cleaned before each call, but after a call that has made it dirty. Then it can stay where
it is. In Arinsal each scheduler has one environment, next to the registers of the Erlang machine, and only four
fields are written for a call: library, process, heap top and heap end. Four stores do not justify a C
function in between, so generated code writes them itself and calls the NIF directly.

The field "process" also takes over the work of the note. While it is set, a NIF runs on this scheduler, and after the
call it is cleared.

## Knowing that there is nothing to do

Now the end of the call. If we kept the steps of OTP, we would still look at each of the three fields. Instead the environment
has one more word, which says what is left to do. The functions that leave something behind set a bit in it:

| The NIF | Left to do |
|---|---|
| raised an exception | drop the return value |
| got a temporary buffer, for example for a binary that does not start on a byte boundary | free it |
| allocated more than the heap had room for | note the size of the heap fragment |

After the call, generated code tests this word. If it is zero, only the heap top has to go from the environment back to
its register. Otherwise a function of the runtime does all the steps as OTP does, and leaves the environment
clean for the next call.

One question has to be asked after every call, whatever the word says: should the process collect garbage? A NIF can
have made many large binaries, or the process had fragments of the heap before, for example from received messages. OTP
asks after each call, and because the moment of a collection can be observed, so does Arinsal. Generated code makes this
test, too. A process that has heap fragments goes through the function of the runtime, which compares their size with
the free heap.

## The functions a NIF calls

A NIF with two arguments calls the runtime two or three times to read them and to build a result. These calls cost the
same kind of overhead on a smaller scale. The ones used for every argument (`enif_get_int` and its relatives,
`enif_make_int` and its relatives, `enif_get_list_cell`, `enif_get_tuple`, `enif_inspect_binary`, the `enif_is_`
functions and `enif_make_badarg`) are compiled into one piece each, without calls of inner functions in the common cases. For
small integers they need no stack frame.

## What it costs

A NIF that raises, allocates past the heap or gets a temporary buffer does what it did before, and one test more.
Dirty NIFs, load callbacks and tracer NIFs keep environments of their own, as in OTP, and gain nothing for the call itself.

The real price is a rule. In OTP a new function of the interface cannot forget to clean up, because the end of the call looks at
everything. In Arinsal it must set its bit. If it did not, the next NIF on this scheduler would find an
environment that is not clean. This is why the tests below run so many combinations.

## What a program can notice

Nothing but the time. Results, exceptions and stack traces, the values that the `enif_get_` functions leave behind when they
fail, trace messages, reductions, when a collection is due, when temporary buffers are freed, and scheduling with
`enif_schedule_nif` are those of OTP.

A library must not use its environment after the NIF has returned. If it does, it finds what it finds in OTP: the
environment of the NIF that runs now on that scheduler or, when none runs, no process. A thread that sends with
such an environment crashes both runtimes.

## Measurements

AMD Ryzen 7 9700X (x86-64), instructions in user mode for one turn of an Erlang loop that calls the function. The empty
loop takes 15 instructions in OTP and 8 in Arinsal.

| Function | OTP 29.1.1 | Before | Now |
|---|---:|---:|---:|
| NIF that returns its argument | 176 | 173 | 84 |
| NIF that adds two integers (`enif_get_int64` twice, `enif_make_int64`) | 250 | 257 | 147 |
| Erlang function in another module that returns its argument | 38 | 38 | 38 |
| Erlang function in another module that adds two integers | 50 | 50 | 50 |

| Time for one turn | OTP 29.1.1 | Before | Now |
|---|---:|---:|---:|
| NIF that returns its argument | 13.8 ns | 11.7 ns | 5.2 ns |
| NIF that adds two integers | 27.1 ns | 16.1 ns | 9.1 ns |

The times are the best of nine runs on a machine with other work. The last two rows of the first table put the result in
its place: for a small task an Erlang function is still cheaper than a NIF.

## Summary

- OTP builds an environment for every call of a NIF and cleans up after it, whether there is something to clean or not.
- An environment that is always left clean can be kept, and a call then writes only what changes.
- Functions that leave work behind set a bit. One test after the call finds that nothing is left.
- Whether a collection is due is asked after every call, as in OTP.

## For those who change this code: invariants and tests

| Invariant | Who relies on it |
|---|---|
| Between two calls `heap_frag`, `tmp_obj_list`, `tracee` and `after` are zero. `process_main` zeroes the environment once, and `beam_jit_post_nif` restores the zeros after every call that set a bit. | the next call, which does not write these fields |
| Every function that leaves something to do sets its bit in `after`: `enif_raise_exception`, `alloc_tmp_obj`, `alloc_heap_heavy`, `cache_env`. | the test after the call |
| `hp` in the environment is the heap top when no fragment is active. Runtime functions that allocate write it back first and read it again afterwards. | generated code, which loads its heap register from it |
| `hp_end` is the heap limit that every allocation of the runtime has: all words up to the red zone below the stack (three return addresses, six words with frame pointers). It is never below `hp`: on arm64 a BIF can fill the heap up to the red zone, and the return address of the next NIF call then lies in the zone. One word less, and a NIF that fills the heap would get a fragment, and a collection, that OTP does not have. | the red zone, for the next calls on the stack; the same collections as in OTP |
| The process field is set exactly while the NIF runs. | `enif_schedule_nif`, and allocation tags, which name the module of the running NIF |
| The code that calls NIFs does not nest on one scheduler. Tracer NIFs, load callbacks and dirty NIFs have environments of their own. | the single environment per scheduler |

The tests are in `crates/vm/tests/misc/nif_call_differential.rs` and compare with OTP 29.1.1.
`random_nif_programs_match_erts` runs 1,500 random programs in both and compares results, messages, exceptions, stack traces, and
the trace events of every third one. A program is a list of up to nine steps out of 35, followed by one of eight ways
to end. The steps read and make terms, allocate past the heap, use binaries and resources, and send. The endings raise, or
continue on a normal or a dirty scheduler. Other cases check that a process with fragments and off-heap binaries is
collected after the same calls as in OTP, that temporary buffers are freed, that memory is noted for the module of a NIF only
while the NIF runs, and that a dirty NIF may raise and schedule itself in one call.

The module `nif_attack` goes for the state a call leaves behind. It fills the heap to each of its last words, in a NIF
or in a BIF called before it, then allocates in 29 ways, also with frame pointers, and compares collections and
fragments. It reads and makes integers at the ends of every range; runs resource destructors and tracer NIFs that allocate
and raise while a NIF runs; schedules chains of normal and dirty NIFs; reaches `max_heap_size`; and replaces the module
while its NIFs are scheduled. One case has no reference: 24 processes call NIFs while another process suspends, collects,
traces and kills them.
