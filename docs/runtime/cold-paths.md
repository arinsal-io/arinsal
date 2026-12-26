# Rare branches out of the way

A message through a socket runs about 40,000 instructions of the runtime and touches some 1,500 cache lines of its code, three times what the first level instruction cache holds. Half of the bytes in those lines are not executed: they belong to branches for tracing, profiling, closing ports, full queues or lost races, which sit between the instructions that do run.

All of these branches are needed, and none of them changes. What changes is where their code lies. OTP 29.1.1 marks a few such branches with `ERTS_UNLIKELY`. Arinsal marks more of them, with `std::hint::cold_path()`, on the paths of messages, monitors, port commands, socket input and memory allocation. The compiler places a marked branch at the end of the function and lets the usual case fall through.

Every test is made as before, and results, signal order, reductions and trace events are the same.

## Which branches are marked

A mark needs a reason in the meaning of the branch, not in a profile: an error, a lost lock race, a switch that is off by default (tracing, profiling, microstate accounting), a priority alias, an exhausted time slice, a forced end of a port. A branch that is rare in one program and common in another, such as the type of a term, has no mark. So the marks do not age as a recorded profile does, and they apply in every build.

## Measured effect

Ryzen 7 9700X (Zen 5), per transaction of a TCP proxy (64 connections, 100 bytes), runtime code on 4 KB pages, medians of three sessions with six windows of one second each per build. Two copies of one binary differed by up to 0.5 % in cycles.

| | Schedulers | Before | After |
|---|---:|---:|---:|
| user cycles | 1 | 20,227 | 19,752 (−2.2 %) |
| user instructions | 1 | 39,453 | 39,162 (−0.7 %) |
| instruction cache lines loaded | 1 | 3,472 | 3,281 (−5.8 %) |
| user cycles | 4 | 28,099 | 27,536 (−2.0 %) |

A build whose blocks were ordered by a tool from a recorded profile of the same programs needed 10 to 16 % fewer cycles. That is the upper bound for this kind of change in a plain release build.

## The loop of the match interpreter

A match specification of `ets:select/2` or of a trace pattern is compiled to a small program. One function runs it for each row of the table or each traced call, `db_prog_match`, a loop over 65 kinds of instructions. OTP has the same function and the same programs. Nearly every instruction uses three pointers: to the program, to the term that is matched and to the stack of the terms being built. The loop is fast when they stay in registers.

A compiler cannot know that a third of the instructions occur only in programs for trace patterns. Those call into tracing, and their calls took registers away from the loop: depending on the build, one of the three pointers was saved and loaded again around every guard. Three things are arranged differently from OTP:

- The 18 branches of instructions that only a trace pattern can contain (`caller`, `return_trace`, `set_seq_token`, `silent` and so on) are marked with `cold_path()`. The reason is in their meaning, as for all marks.
- The pointer to the program moves on once, at the end of an instruction. OTP moves it with every word it reads. That made the compiler carry two copies of it.
- The number of the instruction is not compared with the last known one. OTP stops the runtime with an error when it finds an unknown instruction. A program comes only from the compiler for match specifications inside the runtime, never from a user or a file. Debug builds check the number.

Results, errors, the order of rows, reductions, the words built on the heap and all trace events are the same.

User-space instructions per call on x86-64, a `set` table of 100 rows, release builds with profile-guided optimization:

| | before | now |
|---|---:|---:|
| `ets:match_object/2`, one element bound | 26,786 | 25,139 |
| `ets:select/2`, one guard | 42,584 | 39,955 |
| `ets:tab2list/1` | 50,535 | 49,165 |

Speed was not measured on arm64.

Tests: `crates/vm/tests/ets/ets_random_specs.rs` compares 3,000 random match specifications with OTP, for tables of all types, lists of rows and the arguments of traced calls.

## The packaged build

The packaged program is built with a recorded profile (`tools/release/build_pgo.sh`), and the compiler already uses it to place blocks and functions. Per transaction of the same proxy, one scheduler, user mode, medians:

| | Plain release build | With the recorded profile | Blocks then reordered by BOLT from the proxy itself |
|---|---:|---:|---:|
| taken branches | 3,823 | 1,931 | 1,609 |
| instruction cache lines loaded | 3,135 | 1,740 | 1,372 |
| issue slots left empty by instruction fetch | 106,005 | 67,325 | 64,311 |
| cycles | 18,895 | 13,955 | 13,724 (−2 %) |

The last column is a bound, not a build to ship: its layout was made from the program it is measured with. A layout made from the training runs of the build gave 1.4 % with one scheduler when the profile came from the branch records of the processor, and nothing measurable when it came from an instrumented program, the only way that works on build machines without such records. The packaged program is therefore not reordered after linking.

## Functions the training does not call

The training runs measure the core of the runtime: messages, processes, ports, sockets, tables. They call about a quarter of the built-in functions. A compiler that gets a recorded profile treats every other function as cold: it optimises it for size, calls helpers that it would otherwise inline, and moves it away from the rest. `math:sqrt/1` and `binary:decode_unsigned/1` were slower in the packaged build than in a plain one for this reason alone.

That a function is not called in the training says nothing about a program. So the build script removes the records of such functions from the profile, and they are compiled as in a build without one. GCC has the option `-fprofile-partial-training` for the same purpose. Functions with a record are compiled as before.

The alternative is to call every built-in function in the training. It gave the same times for these functions, but it also made rare branches inside frequently used functions look used. The compiler then inlined their code, and `binary_to_term/1` for a small tuple took 14 % more cycles, `maps:to_list/1` 6 % and `maps:remove/2` 5 %. A list of functions also has to be kept complete.

User-space cycles per call, Ryzen 7 9700X (Zen 5), one core, medians of five rotated runs, the same sources in both builds:

| Function | erts 29.1.1 | Whole profile | Without the records of unused functions |
|---|---:|---:|---:|
| `math:sqrt/1` | 26.7 | 28.6 | 23.3 |
| `math:pow/2` | 61.8 | 63.0 | 55.3 |
| `binary:decode_unsigned/1`, 7 bytes | 24.6 | 30.3 | 28.4 |

What the profile is for stays. Per transaction of the TCP proxy with one scheduler, the build with the whole profile took 11,993 cycles, a copy of it 12,095, and the build without the unused records, which also has a few faster library functions, 11,790. With four schedulers it took 19,047, the two copies 18,857 and 19,029. Compiling four modules of the standard library took 1 % more instructions than before, 1.6 % fewer than OTP.

## Where the functions without a record lie

A function without a record is no longer marked as cold, so the linker does not move it behind the others. It does not spread the busy code over more memory either. The linker first places the functions that call each other in the profile, in the order of these calls, and everything else after them. In a load test of a PostgreSQL connection pooler, 99 % of the time in the runtime falls on functions that start on 137 pages of 4 KB with the whole profile and on 131 without the unused records. The TCP proxy was sampled in the packaged builds before and after the change: 77 and 76 pages, and in both 89 % of the time falls on the first 0.6 MB of the code.

Two builds that differ only in the profile rule, made from one training run, are level:

| | Whole profile | Without the unused records | The second one, linked in another order |
|---|---:|---:|---:|
| proxy, 4 schedulers, transactions per second | 480,600 | 480,800 | 480,900 / 476,200 |
| user cycles per transaction | 18,230 | 18,220 | 18,260 / 18,380 |
| compiling four modules, cycles | 18.67 G | 18.78 G | 18.86 G / 18.93 G |

## Differences between two builds of the same source

The counts of two training runs are never quite the same, so functions change a little in size and those behind them move in steps of 16 bytes. For a short loop it matters whether it crosses a border of 64 bytes, the unit in which the processor fetches instructions. The same machine code, linked four times with one function moved, takes per call

| Start of the function in its 64 bytes | 0 | 16 | 32 | 48 |
|---|---:|---:|---:|---:|
| `lists:subtract/2`, 100 and 10 elements | 1,884 | 1,994 | 1,956 | 2,126 |
| `maps:from_list/1`, 8 keys | 146 | 143 | 154 | 145 |

A difference of up to 13 % in one function between two builds therefore says nothing about a change, as long as the instructions are the same. No position is best for all loops, so aligning every function does not help.

One loop was sensitive enough to be changed. Loading a module looks for processes that still run old code, and for that passes over all slots of the process table, by default more than a million and nearly all of them empty. A turn of the loop used to test eight slots, one cache line; it now tests 32. Per load of a module with 40 functions, the same build linked four times:

| Start of the scan in its 64 bytes | 0 | 16 | 32 | 48 | OTP 29.1.1 |
|---|---:|---:|---:|---:|---:|
| 8 slots per turn, thousand cycles | 1,814 | 1,809 | 1,531 | 1,529 | 5,159 |
| 32 slots per turn | 1,542 | 1,559 | 1,534 | 1,536 | |

Tests: `crates/vm/tests/bifs/processes_next_differential.rs` walks a table with gaps in batches of 1 to 4,000 processes.
