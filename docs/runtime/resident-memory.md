# Memory a node does not use

A node reserves some tables at their full size when it starts, and maps generated code twice. In OTP 29.1.1 all of this counts as resident memory from the first second, whether it is used or not. Arinsal lets a page take memory when something is stored in it.

## Tables

| Table | Size | Contents of an unused slot |
|---|---:|---|
| processes, at the default limit of 1,048,576 | 8 MiB of slots, 8 MiB of free identifiers | empty; the identifier the slot starts with |
| ports, at the same limit (taken from the file descriptor limit) | 8 MiB | empty |
| timer wheel, one per scheduler | 256 KiB | empty |

OTP writes every word of these tables at start. In Arinsal they begin as pages of zeros, which the operating system provides when a page is first written.

- An empty slot is zero already, so nothing has to be written.
- The list of free identifiers is a ring. Position *n* starts with identifier *n*. Arinsal stores the difference (exclusive or) between a position's identifier and its number, so the ring also starts as zeros. Taking or returning an identifier costs one more instruction.
- Reading an unused page, as `processes/0` does, takes no memory either.

The saving is for slots that were never used. Consecutive identifiers lie in different cache lines, as in OTP, so that schedulers creating processes do not disturb each other. After about 130,000 processes every page of the process table has been used once and stays resident; the same holds for the port table and ports.

## The writable view of generated code

The memory with generated code is mapped twice on Linux: one view can be executed, the other can be written. Both views show the same pages, but the resident size of the process counts them twice. OTP keeps both.

Loading a module writes all of its code. When the load is finished, Arinsal removes the pages of the writable view from the process. The code itself stays where it is. A later change, such as setting a breakpoint, writes a few words: it maps the pages it needs again, and they stay.

This lowers the resident size (RSS) and not the memory the machine has to provide: the proportional size (PSS) counts such pages once in either case. Where code is mapped once, as on Apple silicon, there is nothing to remove.

## Loader input kept for the second JIT tier

The [tier-2 JIT](tier2-jit.md) needs parts of the BEAM file of a module when one of its functions becomes hot. They are kept compressed with Zstandard at its fastest regular level, at about 0.6 of their size, and unpacked by the compiler thread when they are needed.

## What stays the same

Process and port identifiers and their order, limits, the order of `processes/0` and `ports/0`, timers, breakpoints and tracing, `erlang:memory/0,1`, `erlang:system_info/1` and the allocator statistics. A table is still one block of its full size to the allocators.

## Measured effect

Ryzen 7 9700X, Linux 7.0, MiB. "Before" is the same runtime without these changes.

| | OTP | Before | After |
|---|---:|---:|---:|
| idle node, RSS | 56.9 | 55.1 | 27.3 |
| idle node, PSS | 46.6 | 48.7 | 20.9 |
| idle node after 2.2 million short processes, RSS | 57.3 | 57.5 | 42.8 |
| idle node after 2.2 million short processes, PSS | 46.9 | 51.1 | 36.4 |
| input kept for tier 2 in Supavisor, about 800 modules | – | 8.1 | 5.4 |
| Supavisor, session mode, 64 clients under load, RSS | 150.3 | 146.6 | 107.5 |
| the same, PSS | 123.5 | 120.3 | 101.5 |
| Supavisor, transaction mode, 64 clients under load, RSS | 154.1 | 153.9 | 105.7 |
| the same, PSS | 127.3 | 127.6 | 99.8 |

The Supavisor rows are medians of four rounds in rotation; the time Supavisor spends per transaction is the same as before within 2 % in the medians.

`code_load` runs 1.013 times the instructions of the version before, and creating a process 1.003 times.

Tests: `crates/vm/tests/term/unit_ptab.rs`, `crates/vm/tests/misc/pid_layout_differential.rs` (identifiers over four laps of a small table, compared with OTP 29.1.1), and unit tests in `crates/alloc/src/raw/mmap.rs` and `crates/asmjit/src/jitallocator/raw.rs`.
