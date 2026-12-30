# Thread-specific pointers

"Who am I?" is a question that a thread of the runtime asks surprisingly often. When it frees a block of memory, it
has to know which allocator is its own. When it sends a signal, it has to know which scheduler it is. One database
transaction through a connection pooler asks about 255 times.

The answer is a pointer that never changes. This page is about the cost of reading it.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Where the pointers are | under POSIX keys (*thread-specific data*) | in *thread-local variables* of the executable |
| Reading one | `pthread_getspecific`, a call into the C library | on Linux one load, relative to the register that points to the thread |
| `gen_server:call/2`, one scheduler | 10,921 instructions | 8,705, and 9,139 before this change |
| Cost | | the event of a thread is stored twice; on macOS little is gained |

## Keys and variables

Five pointers are read all the time: the scheduler of the thread, its thread progress state, its allocators, its
record for microstate accounting, and the event that it sleeps on.

OTP keeps them under keys that it creates at the start. This is the portable way, which every POSIX system offers,
and it needs nothing from the compiler. A key is only known when the program runs, though. So each read is a call
to a function which checks the key, finds the place for it, and checks that the key has not been deleted and
created again in between.

The runtime knows its pointers when it is compiled. They can be thread-local variables of the executable. On Linux
the memory for these is at a fixed distance from the address in a register that is different for each thread. The
distance is a constant that the linker writes into the instruction. What is left is a load from memory that is
always in the cache, on x86-64 and arm64 alike.

macOS finds a thread-local variable through a function of the system, so little changes there.

## What stays under a key

A key can do one thing that a plain variable cannot: call a function when the thread ends. The event that a thread
sleeps on needs this, because it goes back to a pool then. So the event is still stored under its key, and the
variable is a second copy for reading. Both are set in the same place.

Pointers that are read rarely are still under keys, and so is whatever drivers and NIFs store with
`erl_drv_tsd_key_create` and `enif_tsd_key_create`. For Erlang code, drivers and NIFs nothing changes. A thread
that never set one of the pointers reads null, as before.

## Measurements

AMD Ryzen 7 9700X (x86-64), interleaved runs, before and after this change alone.

| Load | OTP 29.1.1 | Before | After |
|---|---:|---:|---:|
| `gen_server:call/2`, one scheduler, instructions | 10,921 | 9,139 | 8,705 |
| the same, user cycles | 4,164 | 3,346 | 3,158 |
| TCP proxy, 4 schedulers, CPU time per transaction | 13.43 µs | 10.63 µs | 10.42 µs |

## For those who change this code: the test

`tse_pool_fetch_use_return_and_thread_exit` in `crates/thr_progress/src/ethread.rs` checks a new thread, the end of
a thread, and the reuse of its event. The other pointers are read by every test of the runtime.
