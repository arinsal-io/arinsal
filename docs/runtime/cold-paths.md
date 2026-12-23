# Rare branches out of the way

A message through a socket runs about 40,000 instructions of the runtime and touches some 1,500 cache lines of its code, three times what the first level instruction cache holds. Half of the bytes in those lines are never executed: they belong to branches for tracing, profiling, closing ports, full queues or lost races, which sit between the instructions that do run.

OTP 29.1.1 marks a few such branches with `ERTS_UNLIKELY`. Arinsal marks more of them, with `std::hint::cold_path()`, on the paths of messages, monitors, port commands, socket input and memory allocation. The compiler places a marked branch at the end of the function and lets the usual case fall through.

Only the placement of code changes. Every branch does what it did, results, signal order, reductions and trace events are the same.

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
