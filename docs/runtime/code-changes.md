# Changing code while it runs

Switching on a trace for a function changes a single byte of its machine code. The function may be running on
several cores at that moment. Usually nothing bad happens, but the manual of Intel's processors forbids it: a core
that executes code which another core changes has to be stopped first, even for one byte. A second case is worse.
When `erlang:load_nif/2` replaces a function by native code while a process waits inside that function, OTP 29.1.1
ends with a segmentation fault.

Arinsal lets the schedulers stand still while it makes such a change. This page explains why that is needed, how it
works without locks, and how long a program has to wait for it.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Storing into code that may be running | one small store beside the running code, then a barrier on every scheduler | *stop the world*: the schedulers stand still, the store, then a barrier on every scheduler |
| Allowed by the manual of | AMD, Arm | Intel, AMD, Arm |
| Work for one change | O(1) per function | O(1) per function, and a wait until each scheduler has finished the run of its process |
| Steps of `load_nif` | four, three of them wait for a barrier | one |
| Process that waits in a function which `load_nif` replaces | may continue in the middle of the new code | completes the Erlang function |
| Taking over a resource type | four steps, wrappers with a read-write lock | one pointer to a record that never changes |
| Instructions in a function | | the same |
| Memory | | 0.31 % more code in a started node |
| `load_nif`, 3 of 4 schedulers busy | 29 µs | 31 µs |
| Cost | | a native function that blocks a scheduler for 15 ms makes the change, and all schedulers, wait for 15 ms |

## One byte in a running function

Let us follow what happens when somebody calls `erlang:trace_pattern({lists, foldl, 3}, true, [local])`. In both
runtimes the JIT has prepared every function for this. A function begins with a short jump over a call of the
breakpoint code:

```text
            normal                              with a breakpoint
byte 0      jump to byte 8  ----+               jump to byte 3  --+
byte 3      call breakpoint     |               call breakpoint <-+
byte 8      the function    <---+               the function
```

The two states differ in one byte, the distance of the jump. So the breakpoint costs nothing but this jump while it
is off, and switching it on is one store.

Now assume that another core runs `lists:foldl/3` at this moment. A processor does not read an instruction when it
executes it. It fetches the code far ahead, decodes it, and keeps the decoded form. After our store the other core
may use the old bytes, or the new ones, or have read a part before and a part after the store. For one byte in the
middle of an instruction it is natural to expect that the result is always one of the two valid jumps. But is it
guaranteed?

## What the manuals say

The three manuals give three different answers:

| | Text | What it allows |
|---|---|---|
| Intel SDM volume 3A, 11.1.3 (253668-093) | "To write cross-modifying code and ensure that it is compliant with current and future versions of the IA-32 architecture, the following processor synchronization algorithm must be implemented" | The storing core sets a flag after the store. Every other core waits for the flag and executes a serializing instruction before it runs the code. There is no exception for small stores |
| AMD64 manual volume 2, 7.6.1 (24593, 3.38) | "Such modifications must be done via a single store to the target thread's instruction stream that is contained entirely within a naturally-aligned quadword" | One such store beside running code, or any store with the same procedure as Intel's |
| Arm ARM, B2.2.5 (DDI 0487K.a) | "Concurrent modification and execution of instructions can lead to the resulting instruction performing any behavior that can be achieved by executing any sequence of instructions that can be executed from the same Exception level, except where each of the instruction before modification and the instruction after modification is one of a B, B.cond, BL, BRK, CBNZ, CBZ, HVC, ISB, NOP, SMC, SVC, TBNZ, TBZ, or TRCIT instruction" | The replacement of one instruction of this list by another beside running code. For anything else no core may execute the instruction while it is modified, and after the store the data cache is cleaned, the instruction cache invalidated (`dc cvau`, `dsb ish`, `ic ivau`, `dsb ish`), and every core that will run the code executes `isb` |

OTP relies on the second and third answer. Each of its breakpoint stores is a single small one, and afterwards every
scheduler executes an instruction barrier before the next step of the trace begins. On processors of AMD and Arm
this is correct. For those of Intel the manual does not promise it.

## The obvious ways out

One could avoid changing code at all. If each function read a data word at its entry and jumped where the word
points, a trace would only change data. But every call would pay for it, also when nobody traces. It costs 2.3
instructions per call, and 2 % of the cycles of `lists:foldl/3`.

Intel's manual describes the other way. The core that changes the code makes all others wait. After the store each
of them executes an instruction that empties its queue of fetched code, and only then goes on. In a normal program
this is hard to arrange, because one would have to interrupt threads at arbitrary places. A runtime for Erlang has
it easier. Each scheduler runs a process for a limited number of reductions, and between two processes it is in a
known state and executes no module code. If it stops there, nothing has to be interrupted.

Virtual machines for Java know this as a *safepoint* or *stop the world*. OTP has it too: it uses it when a module
is loaded over one that is being traced, or when such a module is deleted. Arinsal uses it for every store into code
that may be running.

## The stop

```mermaid
sequenceDiagram
    participant C as Scheduler 1 (changes code)
    participant S2 as Scheduler 2 (runs a process)
    participant S3 as Scheduler 3 (sleeps)
    C->>C: takes the permission to change code
    C->>S2: asks all to stand still
    Note over S3: counts as standing still
    S2->>S2: its process ends its time slice
    S2-->>C: stands still
    C->>C: stores the new bytes, counts the change
    C->>C: executes a barrier
    C->>S2: go on
    S2->>S2: sees a new count, executes a barrier
    Note over S3: later wakes, sees a new count, executes a barrier
```

1. The caller takes the permission to change code. There is one for the whole node, so there is one change at a
   time. It must hold no lock that another scheduler could wait for, since that scheduler would never stand still.
2. It asks the others to stand still and waits. A scheduler looks for such a request [each time it changes from one
   process to the next](scheduler-duties.md).
3. It stores the bytes. All functions of one operation change in one stop: those of a trace pattern, of a library,
   or of one compilation. If nothing has to be changed, there is no stop.
4. It adds one to a counter of changes and executes an instruction barrier (`cpuid` on x86-64, `isb` on arm64).
5. It lets the others go on. Before a scheduler runs a process, it compares the counter with the value of its last
   barrier. If they differ, it executes a barrier.

Three questions remain.

**What about a scheduler that sleeps?** It executes no code, so nobody has to wake it. But the change must not be
forgotten when it wakes. OTP remembers a change for one round of [thread progress](scheduler-duties.md), and such a
round does not wait for sleeping schedulers. One that slept longer goes on without the barrier. With the counter it
does not matter how long a scheduler slept, or how many changes it missed. The same is true for schedulers that
`erlang:system_flag(multi_scheduling, block)` has suspended.

**What about threads that do not stop?** Dirty schedulers run only C functions, and a process returns to a normal
scheduler before it runs Erlang code again. So a long dirty function delays no change. The thread of the optimising
compiler and the threads of drivers run no Erlang code either.

**What if the operating system moves a thread to another core after its barrier?** The switch of the thread makes
the new core fetch the current code. Every runtime with a JIT relies on this.

## Which operations need a stop

| Operation | What is stored | x86-64 bytes | Allowed without a stop by Intel / AMD / Arm |
|---|---|---|---|
| Breakpoint of a function: `trace_pattern` with `local`, `call_count`, `call_time`, `call_memory`; `erts_debug:breakpoint/2`; loading over a traced module or deleting it | distance of the jump at the entry | 1 | no / yes / yes |
| Line breakpoint of the debugger (`erl_debugger`) | distance of the jump at the line | 1 | no / yes / yes |
| `load_nif`: the call of the C function replaces the Erlang one | the 56 bytes behind the entry | 56 | no / no / no |
| Linking a loop of the [optimising compiler](tier2-jit.md) | jump at the entry | 8 | no / yes / yes |
| Unlinking it: breakpoint, `load_nif`, or data that no longer fits | jump at the entry | 8 | no / yes / yes |
| The same, for processes that were scheduled out inside the optimised loop | a jump at each place where they continue | 8 | no / yes / yes |

Most changes of a running system need none:

| Operation | Why |
|---|---|
| Loading a module, writing an optimised loop | The bytes go to memory that no scheduler can reach yet. Every scheduler executes a barrier before the address is published, as in OTP |
| Deleting and purging a module that is not traced | Nothing is stored. The memory is released when no process has the code any more and all schedulers have made progress. The next module there is a load |
| Global call traces, exports, funs | A call reads an address from a data word and jumps to it. Changing the word changes no instruction |
| The flags of a function, its breakpoint record, coverage counters, the `on_load` field | Data between the functions, which no core executes |
| Match specifications | They are interpreted, so there is no code |
| Code fragments shared by all modules | Written once, before the schedulers start |

## Replacing a function by native code

So far no process was in danger, because a breakpoint leaves the rest of the function as it is. `load_nif` does not.
It writes the call of the C function, 64 bytes with the entry, over the machine code of the Erlang function. The
stop makes sure that no core runs these bytes. But two others can still refer to them: a process that is scheduled
out, and a call that began before the change was complete.

### A process that waits in the Erlang function

A module `codec` has `encode/1` in Erlang, as a replacement until its library is loaded. A process has called it,
and its time slice ended. When the process runs again, it continues at an address inside the function. This may be
the place behind the test for the end of the time slice (byte 24 in OTP), a place behind a call, or a `receive`. In
OTP these addresses can lie under the 64 new bytes:

```text
              0        8                    24                          64
OTP, Erlang   | entry  | end of time slice? | body of encode/1 ...
                                            ^ the process continues here
OTP, native   | entry  | call of the C function, its address, library   | rest of the old body
                                            ^ and finds this after load_nif

              0        8                    24                          64
Arinsal       | entry  | end of time slice? | filler                    | body of encode/1 ...
                                                                        ^ the process continues here
```

The process then executes the address of the C function as if it were an instruction, and the node ends with a
segmentation fault. Neither a purge nor a second load is needed for this. One `load_nif` while a process waits in
such a function is enough.

Arinsal lets the Erlang code of such a function begin at byte 64. Only the entry and the test stand before it, and
the place where the process continues is byte 64 as well. So nothing to which a process can return is overwritten.
The process completes the Erlang function that it called, and the next call runs the C function.

Only modules that import `erlang:load_nif/2` have this layout. No other module can get native functions, because
`load_nif/2` works only for the module that calls it, and a call built at run time (`apply/3`, a fun) is refused, in
OTP and in Arinsal with the same error. The number of executed instructions does not change. OTP fills a function
that can be replaced up to 240 bytes anyway, so a short one keeps its length. That applies to the functions listed
in `-nifs`, or to all if the module has no such list. The others in these modules become 32 to 48 bytes longer.

If the optimising compiler has linked a loop to the function, it is unlinked in the same stop, and a process inside
the loop leaves it through the Erlang code behind byte 64 like any other.

### A call in the first moments

OTP lets the schedulers go on while it replaces the functions, so it needs an intermediate state. Until three
barriers have passed, a call runs a copy of the new code outside the module, and the copy is freed after the third.
A dirty native function that was called through the copy takes its name from there. If it raises an exception after
the copy was freed, the name is read from freed memory. And while it runs, `code:soft_purge/1` does not see that the
process uses the module. It answers `true` and purges it.

In Arinsal all functions of a library are replaced in one stop, with nothing in between. There are no copies, and
every call belongs to its module.

## Taking a resource type over

A library can define *resource types*, for example for a handle of a database, with functions that the runtime
calls: `dtor` when a resource is freed, `stop`, `down` and `dyncall`. When a new version of the library is loaded,
it can take the types of the old one over. The resources that exist then get the functions of the new library.

Here several things have to change together: the library that owns the type, its callbacks, and the native functions
of the module. OTP does it in four steps. First the owner changes. Then the callbacks are replaced by wrappers that
take a read lock. Then, under the write lock and together with the functions of the module, the callbacks behind the
wrappers change, and last the wrappers give way to the new callbacks. Between the steps the parts of a type belong
to different libraries. The lock covers that time, and the loader waits for the callbacks that took it.

Arinsal uses a known pattern for data that is read often and changed rarely, the *read-copy-update*. The owner and
the callbacks are one record that never changes, and the type has a pointer to it. The new pointer is stored in the
same stop in which the functions of the module are replaced. So there is no moment in which the parts do not fit
together, and wrappers and lock are not needed. The old record, with the references to the old library, is released
after thread progress.

Schedulers that run Erlang code stand still outside of any callback, so a process finds both old or both new, as in
OTP. A callback on a dirty scheduler, or on a thread of the library, goes on during the stop. It has taken its
function and its library from one record, holds a reference to the library until it returns, and ends in the library
in which it began. A function of the new library can answer meanwhile. In OTP this happens to a callback that began
before the load. For one that began some microseconds later, under the lock, `load_nif` returns after it. A library
cannot tell the two apart, since nothing tells a callback whether the load had already begun.

Waiting for callbacks inside the stop would even be a mistake. A callback on a dirty scheduler may wait for an
Erlang process, and nobody runs one during the stop. OTP can stop for ever in a similar way: a callback under the
lock waits for a process that loads a module, and that process needs the permission to change code, which the first
load holds while it waits.

Four things that a library can see are different from OTP:

- **The private data.** `enif_priv_data` in a callback is that of the library to which the callback belongs. OTP
  changes the owner in the first step, so for some microseconds an old callback gets the private data of the new
  library, whose layout it does not know. On a dirty scheduler a new callback can also get the old data.
- **A callback that outlives its library.** OTP closes the old library when its module is purged, even if a `stop`
  or `dyncall` callback, called on a dirty scheduler before the load, still runs in it. The node ends with a
  segmentation fault. In Arinsal the library is closed after the callback has returned.
- **A type without a callback.** During the load OTP calls `stop`, `down` and `dyncall` without checking whether the
  library has them. For a type without `dyncall`, `enif_dynamic_resource_call` jumps to address 0. In Arinsal it
  returns 1, as it does in both runtimes at any other time.
- **A resource allocated during the load.** `enif_alloc_resource` in OTP looks twice whether the type has a `down`
  callback, for the size of the block and before it fills the part for monitors. During a load every type that is
  taken over seems to have one, the wrapper. If the wrapper appears between the two looks, OTP fills a part that the
  block does not have, and the node ends with a segmentation fault later. Arinsal looks once.

## How long a stop can last

The stores themselves take 3 to 180 µs. The rest is waiting. A stop begins when the last scheduler has finished the
run of its process, and the schedulers that finished earlier wait for it. A run of Erlang code ends after 4,000
reductions, well under a millisecond.

The weak point is a native function that stays on a normal scheduler for longer than it should. Every scheduler then
waits for it. In OTP, too, all schedulers wait when a module is loaded over a traced one or such a module is
deleted, for the `upgrade` callback of a library (in Arinsal that is a stop of its own as well), and for
`erlang:system_flag/2`, `system_monitor` and `system_profile`. For breakpoints and native functions, however, only
the caller waits in OTP.

The next table shows the worst case, with a native function of 15 ms that runs in a loop on one of four schedulers.
Each operation was done ten times.

| Operation | OTP 29.1.1 | Before | Now |
|---|---|---|---|
| Breakpoint on and off | no stop | no stop | 2 stops, longest 15.1 ms |
| Loading a module | no stop | no stop | no stop |
| Loading a module over a traced one, and tracing the new one | 1 stop, median 14.1 ms, longest 14.3 ms | 1 stop, median 59.3 ms | 2 stops, median 13.9 ms, longest 20.1 ms |

Nobody asks for the stops of the optimising compiler. So a node whose normal schedulers run native functions of many
milliseconds sees pauses of that length a few times after its start, and whenever a function that was traced becomes
hot again. Such functions belong on dirty schedulers, in OTP as well. Dirty schedulers are not waited for.

How often do stops happen? Loading a native library makes one for its functions. A breakpoint or a new trace pattern
makes one for each step that stores into code. The optimising compiler links few functions, and all that come from
one compilation are linked in one stop.

## What a program can notice

Results, messages and trace events of every operation and their order are those of OTP, and so are the steps of a
trace, with a barrier between them. `process_info/2` of a process that waits in a replaced function, the names and
arguments in the stack trace of a native function that raises, the call trace and the coverage counters are the
same.

What differs:

- Programs that load a library while a process waits in one of the replaced functions work instead of ending the
  node.
- A call in the first moments after `load_nif` counts one reduction more than in OTP, the same as every later call.
- The callbacks of a resource type that is taken over differ in the four points above.
- A change can make all schedulers wait for a long native function.

## Measurements

AMD Ryzen 7 9700X (x86-64), release builds, four schedulers, median of three starts, in microseconds. "Before" is
Arinsal without the stops.

| Operation | Schedulers | OTP 29.1.1 | Before | Now |
|---|---|---:|---:|---:|
| `trace_pattern`, one function that is running, on | 3 busy | 1,114 | 1,332 | 1,286 |
| the same, off | 3 busy | 414 | 465 | 453 |
| `trace_pattern`, all of `lists`, on | 3 busy | 166 | 172 | 191 |
| the same, off | 3 busy | 94 | 100 | 107 |
| `load_nif` | 3 busy | 29 | 28 | 31 |
| `trace_pattern`, all of `lists`, on | idle | 57 | 57 | 48 |
| `load_nif` | idle | 34 | 32 | 28 |

Two starts of the same program differ by up to 20 % here. If a scheduler is in the middle of a long time slice, the
caller waits for it: in one of the three starts, 5 % of the calls of `load_nif` took more than 0.8 ms.

The code of a started node (`erlang:memory(code)`) grows from 6,285,327 to 6,304,535 bytes, 0.31 %, because of the
modules with native functions. The last section lists them.

## Summary

- A processor reads code ahead. Changing code that another core runs is allowed in some cases by AMD and Arm, and
  never by Intel, unless the other core stops.
- Schedulers are easy to stop, because between two processes they are in a known state. Arinsal stops them for every
  store into code that may be running, so one procedure is correct on all processors.
- A counter of changes, which each scheduler compares with its own, replaces a barrier on sleeping schedulers.
- With all schedulers standing still, the functions of a native library and its resource types change in one step.
  Intermediate states, and the crashes that came from them, are gone.
- The price is the wait for the slowest scheduler. It is short for Erlang code, and as long as the function for
  native code that blocks a normal scheduler.

## For those who change this code: hints and tests

`erts_change_running_code` in `crates/vm/src/code_ix.rs` is the only way to store into code that may be running. The
caller holds the permission to change code. Its main lock is released until the others stand still. Nothing inside
the stop may wait for a lock whose holder can wait for a process.

A missing barrier cannot be seen on a processor that happens to tolerate it. So debug builds check the procedure
itself: a store into code asserts that its thread has stopped the others; the end of a stop asserts that a barrier
followed the stores; and a scheduler asserts, before it runs a process, that it has executed a barrier since the
last change. Each of the three was tested by removing the step it guards.

**macOS.** There a thread that writes to code switches its own view of the memory from executable to writable
(`pthread_jit_write_protect_np`) and back. The view of the other threads does not change, so this alone protects
nobody, but the stop does. The instruction cache is cleared before the schedulers go on, as on arm64 Linux. The
switch covers all code memory of the thread, not one module. An operation that stores into a function and into the
memory of its optimised loop switches once, around both, and the memory of the loop gets its own clearing of the
instruction cache.

**Resource types.** A thread that is not a normal scheduler holds thread progress up while it copies the record of a
type, so the record cannot be released under it.

**Size of the code.** The twelve modules of OTP that import `load_nif/2`, bytes of machine code on x86-64, before
and with the body at byte 64 (`NIFABLE_BODY_OFFSET`):

| Module | Before | Now | |
|---|---:|---:|---:|
| `crypto` | 132,824 | 139,112 | +4.7 % |
| `prim_tty` | 83,344 | 85,824 | +3.0 % |
| `prim_socket` | 58,056 | 60,736 | +4.6 % |
| `prim_file` | 40,304 | 43,280 | +7.4 % |
| `zstd` | 20,872 | 21,520 | +3.1 % |
| `zlib` | 17,272 | 18,944 | +9.7 % |
| `dyntrace` | 17,120 | 18,208 | +6.4 % |
| `pubkey_os_cacerts` | 14,840 | 15,552 | +4.8 % |
| `prim_net` | 11,368 | 11,472 | +0.9 % |
| `asn1rt_nif` | 5,144 | 5,368 | +4.4 % |
| `prim_buffer` | 4,912 | 5,096 | +3.7 % |
| `erl_tracer` | 1,736 | 1,888 | +8.8 % |
| all twelve | 407,792 | 427,000 | +4.7 % |

**Tests of the procedure**

- `crates/vm/tests/misc/code_changes.rs`: every operation that needs a stop, while processes run the changed
  functions on eight schedulers, on one, with schedulers that sleep or are suspended, and beside long native
  functions. Values, call counts and trace messages are compared with OTP 29.1.1. Line breakpoints, and a node that
  ends while its code changes, have cases of their own.
- `crates/vm/tests/misc/code_model.rs`: loading, purging, libraries that load, refuse or upgrade, breakpoints,
  tracing, optimisation and changes of the number of schedulers, in an order drawn from a seed, on functions that
  run on all schedulers at that moment. A model says what each call, count and trace message must be, and OTP
  follows the same model. A crash dump is written in the middle of such a run too.
- `crates/thr_progress/src/lib.rs`: a scheduler that sleeps through several changes and a round of thread progress.
- `stops_soon` in `crates/vm/tests/process/process_hop_differential.rs`: a stop begins after one run of a process
  that stays in a BIF for 100 ms, as in OTP.
- `crates/vm/tests/misc/crash_dump_suspended.rs`: a crash dump suspends the schedulers wherever they stand, so it
  must not call `malloc`, whose lock one of them can hold. The calls are counted and compared with OTP, and nodes
  end while every scheduler allocates, and while every scheduler adds atoms. The dump prints the number of atoms
  without the lock of the atom table, which a suspended scheduler can own.

**Tests of native functions**

- `nif_replaced_body.rs` (this and the following in `crates/vm/tests/misc`): a process is stopped at each place
  where it can wait in a function, then the library is loaded. With the body at its old place the node ends in every
  case, as OTP does.
- `nif_first_call.rs`: a dirty native function is called right after `load_nif`, its module is replaced while it
  runs, and it raises. The result is compared with that of OTP for the same call made half a second later.
- `nif_replaced_bytes.rs`: the node reads the code of a module before and after `load_nif`. Every byte that differs
  lies in a replaced function, before byte 64. No other function, header or footer changes. It runs with frame
  pointers and with coverage counters too.
- `nif_replaced_info.rs`: `process_info/2` of processes that wait in a replaced function or below it, stack traces
  of native functions that raise, the call trace of their first calls and the coverage of every mode, compared with
  OTP.
- `nif_load_random.rs`: random modules and libraries, compared with OTP: tables that name no function, a function
  outside `-nifs`, a function twice or illegal flags, `load` and `upgrade` callbacks that refuse, `-on_load` that
  fails, a second load, an upgrade from new and from old code, and the purge. 160 more tables have several faults
  each, and the one reported must be the first that OTP finds.
- `crates/vm/tests/beamasm/tier2_image.rs`: for every module of OTP and Elixir that imports `load_nif/2`, the Erlang
  code of each function begins at byte 64 (with coverage counters, behind them), on both processors.
- `crates/vm/tests/beamasm/tier2_install.rs`: twelve processes run the optimised loop of a function while a library
  replaces it, on one scheduler and on eight. Each result is that of the native function, with nothing counted twice
  or lost.
- `partial_replay_matches_full_other_modules_with_nifs` in `crates/tier2/tests/replay.rs`: the optimising compiler
  over every module of OTP that has native functions.

Nine faults were put into this code on purpose, among them a body that begins 8 bytes too early, 8 bytes written too
many, a loop that stays linked, and changes of the order in which the faults of a table are found. Each made at
least one of these tests fail.

**Tests of resource types**, all in `crates/vm/tests/misc`

- `nif_takeover_wait.rs`: a library takes a type over while a callback of the type waits for an Erlang process.
- `nif_takeover_atomic.rs`: two libraries take a type over in turn, 300 times, while a process asks the callback of
  the type, then a function of the module, then the callback again. It never finds one new and the next one old, as
  in OTP.
- `nif_takeover_returns.rs`: callbacks on dirty schedulers that begin before a load, while it waits for the
  schedulers, and without a pause, over 9 versions of a library. Each has the private data of its own library. Those
  that begin while the load waits are still running when `load_nif` has returned, until the process that loaded has
  loaded the next module and so purged the library in which the callback runs. Those that begin before it run
  through two loads.
- `nif_open_twice.rs`: a library that opens one type twice in a load. The first opening decides, as in OTP.

The procedure has been run on AMD's Zen 5 and, under emulation, on arm64. No processor of Intel was available, and
the macOS path has been compiled and checked, but not run.
