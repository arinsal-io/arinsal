# Calling a NIF

A NIF that returns its argument does two instructions of work. In OTP the call around it takes about 130 more. Most of them prepare for things that this NIF never does: allocating, raising an exception, keeping a temporary buffer.

## What OTP does

Generated code leaves the Erlang stack and calls a C function of the runtime, `beam_jit_call_nif`. That function

1. builds an environment (`ErlNifEnv`) in its own stack frame: the library, the process, the top and the end of the heap, and empty fields for heap fragments, temporary objects and exceptions;
2. notes in the scheduler's data that a NIF runs, calls the NIF, and removes the note;
3. writes the heap top back, or the size of the last heap fragment, and frees temporary objects;
4. looks whether an exception was raised;
5. looks whether the process should collect garbage, and returns to generated code, which goes back to the Erlang stack.

## What Arinsal does

The environment lies next to the scheduler's registers and stays there. Its fields for fragments, temporary objects and exceptions are zero between calls, so a call only fills in the four that change: library, process, heap top and heap end. Generated code does that itself and calls the NIF directly. The process field also serves as the note that a NIF runs; it is cleared after the call.

One word of the environment, `after`, says what is left to do. Three things set a bit in it:

| The NIF | Left to do |
|---|---|
| raised an exception | drop the return value |
| got a temporary buffer, for example for a binary that does not start on a byte boundary | free it |
| allocated more than the heap had room for | note the size of the heap fragment |

If the word is zero, nothing is left but the heap top, which moves from the environment to its register. Otherwise the runtime function `beam_jit_post_nif` does steps 3 to 5 as OTP does.

The question whether the process should collect garbage is asked after every call, as in OTP: many off-heap binaries, a requested collection, or heap fragments. A process that has heap fragments, for example from received messages, goes through `beam_jit_post_nif`, which compares their size with the free heap.

The functions a NIF calls for every argument (`enif_get_int` and its relatives, `enif_make_int` and its relatives, `enif_get_list_cell`, `enif_get_tuple`, `enif_inspect_binary`, `enif_is_*`, `enif_make_badarg`) are compiled into their exported symbol. For small integers they need no stack frame, and `enif_make_badarg` no longer looks up the atom by its name.

Libraries are not compiled again and see no difference.

## Invariants

| Invariant | Who relies on it |
|---|---|
| Between two calls `heap_frag`, `tmp_obj_list`, `tracee` and `after` are zero. `process_main` zeroes the environment once, and `beam_jit_post_nif` restores the zeros after every call that set a bit. | the next call, which does not write these fields |
| Every function that leaves something to do sets its bit: `enif_raise_exception`, `alloc_tmp_obj`, `alloc_heap_heavy`, `cache_env`. | the test after the call |
| `hp` in the environment is the heap top when no fragment is active. Runtime functions that allocate write it back first and read it again afterwards. | generated code, which loads its heap register from it |
| `hp_end` is the heap limit that every allocation of the runtime has: all words up to the red zone below the stack (three return addresses). It is never below `hp`: on arm64 a BIF can fill the heap up to the red zone, and the return address of the next NIF call then lies in the zone. One word less, and a NIF that fills the heap would get a fragment, and a collection, that OTP does not have. | the red zone, for the next calls on the stack; the same collections as in OTP |
| The process field is set exactly while the NIF runs. | `enif_schedule_nif`, and allocation tags, which name the module of the running NIF |
| The code that calls NIFs does not nest on one scheduler. Tracer NIFs, load callbacks and dirty NIFs have environments of their own. | the single environment per scheduler |

## What stays the same

Results, exceptions and stack traces, the values that the `enif_get_*` functions leave behind when they fail, trace messages, reductions, when a collection is due, when temporary objects are freed, scheduling with `enif_schedule_nif`, and dirty NIFs, whose call has not changed.

A library must not use its environment after the NIF has returned. If it does, it finds what it finds in OTP: the environment of the NIF that runs now on that scheduler, or, when none runs, no process. A thread that sends with such an environment crashes both runtimes.

## Measured effect

Instructions in user mode for one turn of an Erlang loop that calls the function, Ryzen 7 9700X (Zen 5). The empty loop takes 15 instructions in OTP and 8 in Arinsal.

| Function | OTP 29.1.1 | Before | After |
|---|---:|---:|---:|
| NIF that returns its argument | 176 | 173 | 84 |
| NIF that adds two integers (`enif_get_int64` twice, `enif_make_int64`) | 250 | 257 | 147 |
| Erlang function in another module that returns its argument | 38 | 38 | 38 |
| Erlang function in another module that adds two integers | 50 | 50 | 50 |

One turn with the NIF that returns its argument takes 13.8 ns in OTP, 11.7 ns before and 5.2 ns after; with the NIF that adds, 27.1, 16.1 and 9.1 ns. These are the best of nine runs on a machine with other work.

## Tests

`crates/vm/tests/misc/nif_call_differential.rs`, against OTP 29.1.1. `random_nif_programs_match_erts` runs 1500 random programs in both and compares results, messages, exceptions, stack traces, and the trace events of every third one. A program is a list of up to nine steps out of 35, followed by one of eight ways to end. The steps read and make terms, allocate past the heap, use binaries and resources, and send; the endings raise, or continue on a normal or a dirty scheduler. The other cases check that a process with fragments and off-heap binaries is collected after the same calls as in OTP, that temporary buffers are freed, that memory is noted for the module of a NIF only while the NIF runs, and that a dirty NIF may raise and schedule itself in one call.

The module `nif_attack` goes for the state a call leaves behind. It fills the heap to each of its last words, in a NIF or in a BIF called before it, then allocates in 29 ways, also with frame pointers, and compares collections and fragments. It reads and makes integers at the ends of every range; runs resource destructors and tracer NIFs that allocate and raise while a NIF runs; schedules chains of normal and dirty NIFs; reaches `max_heap_size`; and replaces the module while its NIFs are scheduled. One case has no reference: 24 processes call NIFs while another process suspends, collects, traces and kills them.
