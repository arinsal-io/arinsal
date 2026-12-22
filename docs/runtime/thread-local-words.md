# Thread-specific pointers

The runtime finds the data of the current thread through a few pointers: its scheduler, its thread progress state, its allocators, its microstate accounting record, and the event it sleeps on. OTP 29.1.1 keeps them under POSIX keys and reads them with `pthread_getspecific`, a call into the C library each time.

One transaction through a connection pooler reads them about 255 times: when memory of another scheduler is freed, when a signal is sent, when a lock is taken, when a scheduler looks for work.

Arinsal keeps these five pointers in thread-local variables of the executable. On Linux a read is one load relative to the thread register, on x86-64 and arm64 alike. On macOS a thread-local variable is found through a function of the system, so little changes there.

The pointers are set in the same places as before and are null in a thread that never set them. The event has a destructor that returns it to a pool when its thread ends. It stays under its key for that, and the thread-local variable is a second copy for reading. Pointers that are read rarely, and the keys that drivers create with `erl_drv_tsd_key_create`, are still POSIX keys.

Nothing changes for Erlang code, drivers or NIFs.

## Measured effect

Ryzen 7 9700X (Zen 5), interleaved runs. "Before" and "After" differ only in this change.

| Workload | OTP 29.1.1 | Before | After |
|---|---:|---:|---:|
| `gen_server:call/2`, one scheduler, instructions | 10,921 | 9,139 | 8,705 |
| the same, user cycles | 4,164 | 3,346 | 3,158 |
| TCP proxy, 4 schedulers, CPU per transaction | 13.43 µs | 10.63 µs | 10.42 µs |

Tests: `tse_pool_fetch_use_return_and_thread_exit` in `crates/thr_progress/src/ethread.rs` checks a new thread, the end of a thread, and the reuse of its event. Every other test of the runtime reads the rest.
