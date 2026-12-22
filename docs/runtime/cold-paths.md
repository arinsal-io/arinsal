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

A build whose blocks were ordered by a tool from a recorded profile of the same programs needed 10 to 16 % fewer cycles. That is the upper bound for this kind of change.
