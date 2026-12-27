# Library function benchmarks

These benchmarks measure how long one call to an OTP or Elixir standard library
function takes on Arinsal and on ERTS (the reference Erlang runtime). Every case
is a remote call to a public function (`lists:sort/1`, `maps:get/2`,
`binary:split/3`, `json:decode/1`, `'Elixir.Enum':map/2`, ...) made the way user
code makes it. The library code itself (the `.beam` files of `stdlib`, `kernel`
and Elixir) is the same on both runtimes; what differs is the runtime that
executes it and the built-in functions it calls.

Results: [results.md](results.md).

Processes, messages, scheduling, ports, timers and exceptions are not covered by
this suite.

## What is measured

Each case is one function call in a tail-recursive loop in
[`bench/modules/libbench.erl`](../../bench/modules/libbench.erl). The loop
carries only its counter; the result of the call is dropped:

```erlang
loop(0, _A, _B) -> ok;
loop(N, A, B) -> _ = lists:reverse(A), loop(N - 1, A, B).
```

- **fixed** loop: the same input on every call, as above.
- **walk** loop: for cases where the input changes the execution path (key
  lookups, sorting, parsing, ets lookups), the loop takes its inputs in turn
  from a list of 10 000 pre-built inputs and restarts at the head of the list
  when it reaches the end:

  ```erlang
  loop(0, _, _, _) -> ok;
  loop(N, [], All, B) -> loop(N, All, All, B);
  loop(N, [X | T], All, B) -> _ = maps:get(X, B), loop(N - 1, T, All, B).
  ```

  When one input is large, the list is shorter so that it holds at most
  1 000 000 elements in total (`lists:sort/1` on 10 000 integers walks 100
  inputs). The list is built before timing and passed to the loop as an
  argument (it is not copied).

Each loop function also has a first clause `loop(once, ...)` that returns the
result of one call; it is used only by the correctness check below, outside
any timing.

The loop step itself (counter decrement and compare, or taking the next
input) is part of every measured iteration and is not subtracted. Measuring an
empty loop and subtracting it would not be fair between runtimes: a JIT can
compile the empty loop differently from the loop around a call, so the
subtraction would charge one runtime for the other's loop code.

Results are not kept, folded or hashed: the suite measures speed, not
correctness. The compiled assembly (`erlc -S`) of every case contains its
call. As for any module compiled by `erlc` 29.1.1, `maps:get/2` is compiled to
the `map_get` instruction and `maps:is_key/2` to the `is_map_key` instruction.
`erlc` removes a call to `term_to_binary/1` whose result is unused (the
compiler knows it cannot fail), so the `term_to_binary` cases call
`term_to_binary(Term, [])`, which produces the same binary.

Correctness is checked separately from timing: each VM calls the case once
before timing, prints the result with `~w`, and the runner compares the text
between the runtimes. A case whose result differs, or that raises an error, is
listed as FAIL.

### Inputs

Each case seeds `rand` with `rand:seed(exsss, {1,2,3})` before building its
input, so both runtimes get identical data. Integers are uniform in
1..1 000 000; map, ets, `gb_trees` and `sets` keys are such integers. Lookups
walk keys that are present; "new key" cases walk keys that are absent.
`lists:usort/1` sorts 100 integers from 1..50. Binary cases use 1024 bytes of
lowercase words separated by `", "`. String cases use one UTF-8 binary of 100
characters (Latin and Cyrillic letters, spaces, two leading and two trailing
spaces). "1 KB term" and "1 KB document" are the smallest generated term or
JSON document whose encoding is at least 1024 bytes. The exact inputs are the
`input/1` clauses of `libbench.erl`.

## Method

| parameter | value |
|---|---|
| sample | one timed run of K calls: `erlang:monotonic_time(nanosecond)` read once before and once after |
| K (calls per sample) | per case, from `run.py --calibrate` on ERTS so that one sample takes 10 ms; committed in [`iterations.term`](../../bench/modules/iterations.term); both runtimes run the same K |
| warm-up | 50 samples, discarded |
| measured | 30 samples per VM start |
| ns per call | sample ns / K: one call plus one loop step |
| reported | ns per call: the median over the VM starts of each start's p50 (nearest rank); p99: over the samples of all starts together (300). min, p50, p90, p99 and max per start go to `tmp/bench_modules/results.json` (not committed) |
| CPU ns per call | utime + stime of the whole OS process (all threads) from `/proc/self/stat`, read before and after the measured samples of a start, divided by 30 × K; the mean over the starts. The kernel counts CPU time in clock ticks (10 ms with USER_HZ 100) |
| RSS MB | `VmHWM` (peak resident set) from `/proc/self/status` after the run, in MiB (1 048 576 bytes); `VmRSS` goes to `tmp/bench_modules/results.json` |
| VM starts | 10 per case and runtime; in each pass every case runs once on ERTS and then once on Arinsal, each in a fresh VM. The time of a case moves more between VM starts than between the samples of one start (each start places code and data at different addresses and builds a different allocator state), so a case is measured in many starts with few samples each |
| 🟢 🔴 ⚪ | the Mann-Whitney U test (two-sided; exact, or the normal approximation when values repeat) compares the 10 per-start p50s of ERTS with those of Arinsal; the p-values of all cases are adjusted by the Benjamini-Hochberg procedure, and a case is 🟢 (faster) or 🔴 (slower) when its adjusted value is below 0.05, otherwise ⚪ (no difference) |
| instructions per call | when `perf stat` works (Linux), every VM runs under `perf stat -e instructions:u,cycles:u` with the counters off; they are switched on after the warm-up and off after the last measured sample, so they count only the measured samples. Divided by 30 × K, this is the user-space instructions (and cycles, in the raw file) of one loop iteration. The median over the starts is shown |
| flags | `+S 1:1` (one scheduler, one dirty CPU scheduler) on both runtimes, `-noshell`; nothing else |
| pinning | both runtimes run under `taskset -c 4,12` (the two hardware threads of one physical core); `--cpus` names other CPUs |
| several cases at a time | `--cpus '0,8;1,9;2,10;3,11'` runs four cases at a time, each on a core of its own. Both runtimes of a case run on the same core, one after the other, so what a neighbour does to the clock and to the shared cache happens to both. Cases that work on more than 512 KB of data run alone after the others. The nanoseconds of both runtimes are higher than in a run of one case at a time, because the clock is lower when more cores work; the percentages are the same within the difference of two runs. Compare nanoseconds only between runs with the same `--cpus` |
| other work | `run.py` adds up how long the pinned CPUs were busy during the run (`/proc/stat`) and takes away the CPU time of its own VMs. If other work used more than 2 % of these CPUs, it warns and `results.md` says the numbers are not publishable. Without pinning the 1-min load of the machine decides, with a limit of 1.0 above the benchmark's own |
| one run at a time | `run.py` takes an exclusive lock (`arinsal_bench_modules.lock` in the system temp directory) before it starts any VM; a second `run.py` on the same machine waits until the first one exits, so two runs never share CPUs |

CPU time and RSS are read from Linux `/proc` files; on other operating systems
those columns are empty and no pinning is applied.

Both runtimes load the same `libbench.beam`, compiled by ERTS's `erlc`, and
the same Elixir `ebin` directory. The place of a function in this module changes
its time on both runtimes: one function added before the measured ones moved
`lists:map/2` by 11 % and `lists:foldl/3` by 6 to 13 %. Numbers of two versions of
`libbench.erl` are therefore not compared.

## Noise: where it comes from and why the method looks like this

The numbers below were measured on the machine named in `results.md`, with the
VM pinned as in the method above. ERTS and Arinsal show the same effects.

**The time of a case moves between VM starts, not within one.** Inside one
start the samples of `binary:match/2` on 1 KB lie within 1% of each other
(min, p50 and p90). Between starts the level jumps: in 8 starts the p50 was
150.5-163.0 ns on ERTS and 98.1-112.6 ns on Arinsal. More samples in one start
do not help; only more starts do. Two builds of the same Arinsal source,
compared with 3 starts each, came out "slower" in 57 of 124 cases and
"faster" in 67: with identical code, the sign of a difference is a coin
toss, and single differences reached 10%.

**What it is not.** Turning address space layout randomization off
(`setarch -R`) left the spread unchanged (ERTS 150.5-162.9 ns, Arinsal
98.3-110.7 ns). The clock frequency was the same in every start (cycles per
task-clock).

**What it is.** The number of instructions a call executes differs between
starts. In the same 8 starts of `binary:match/2`, the fast starts of Arinsal
executed 23.2 billion user-space instructions and the slow ones 24.5-25.0
billion; per call, the published run measured 3,665-4,109 instructions on
ERTS and 2,512-2,749 on Arinsal over 10 starts each. A profile per start shows where the difference is: the
memory allocator. The work to find and free a block depends on the state of
the allocator's free lists and trees, which every start builds differently
while the runtime boots (threads start and allocate in a slightly different
order each time). So does the place in memory where each block lands, which
changes cache behaviour.

**Garbage collection adds a second effect.** `binary_to_list/1` on 1 KB makes
garbage fast enough that the process collects its heap every 5 calls (2,398-
2,401 collections in each 10 ms sample, the same in every sample), yet the
sample time varied from 9.25 to 10.30 ms within one start: the cost of each
collection depends on where the new heap lands. Across starts the same case is
bimodal: each start settles into one of two regimes and stays there. In the
published run, 10 starts each: 20,990-21,010 or 27,481-27,587 instructions per
call on ERTS (568-640 or 798-869 ns), 17,683-17,696 or 23,976-24,076 on
Arinsal (592-601 or 799-905 ns). Part of the gap is the heap shrink after each
collection: the allocator either shrinks the heap block in place or moves it,
depending on the free blocks it holds, and a moved heap is copied and its
pointers rewritten (about 3,600 instructions per call). Both runtimes do this
the same way.

**What did not help.** Forcing a full collection (and a minor one, to move the
input to the old heap) before every sample did not reduce the spread and
changed what is measured: the heap shrinks to the live data, the loop then
collects more often, and cases became slower (`json:decode/1` on 1 KB from 5.6
to 9.2 µs on ERTS, `lists:reverse/1` on 100 from 118 to 132 ns). Disabling
garbage collection is not possible in Erlang, and a heap large enough to
avoid collections during a sample (hundreds of MB for some cases) would
measure a program no one runs. Collections are part of the cost of a call,
so they stay in the measurement.

**So the method:**

- many fresh VMs per case (10) with few samples each (30), alternating between
  the runtimes, so that each runtime's distribution of start states is
  sampled;
- a statistical test over the per-start values instead of the sign of the
  difference of two medians, corrected for testing 124 cases at once; a
  difference smaller than the start-to-start spread shows as ⚪;
- instructions per call next to time, because they do not depend on clock
  frequency or other load and show small changes in the executed code; when
  time and instructions disagree, the cause is in memory (cache misses,
  allocator, collection), and cycles and cache-miss counters tell more.

With this method the same two builds of one Arinsal source, 10 starts each,
showed a difference in 0 of 124 cases.

The same problem and the same answers are common to benchmark tools: Go's
`benchstat` compares repeated runs with the Mann-Whitney U test and reports
"~" for no significant difference; BenchmarkDotNet can launch several processes
per benchmark and randomize memory layout between iterations; the Rust compiler's
performance tracking uses instruction counts as its primary metric. Mytkowicz
et al., "Producing Wrong Data Without Doing Anything Obviously Wrong!"
(ASPLOS 2009), show that changes as small as the size of the environment
variables or the link order move measured times enough to reverse a
conclusion.

## Running

Requirements: Python 3, Erlang/OTP 29.1.1, Elixir 1.20.4 on OTP 29, and an
Arinsal build (its `erl` launcher).

```sh
# every case once on both runtimes (K = 100, 5 samples), compare results
python3 bench/modules/run.py --erts <path>/bin/erl --arinsal <path>/bin/erl --smoke

# full run: 10 VM starts per case and runtime, writes docs/benchmarks/results.md and tmp/bench_modules/results.json
python3 bench/modules/run.py --erts <path>/bin/erl --arinsal <path>/bin/erl

# recompute K on ERTS (rewrites bench/modules/iterations.term)
python3 bench/modules/run.py --erts <path>/bin/erl --arinsal <path>/bin/erl --calibrate
```

Other options: `--elixir-ebin <dir>` (default: asks `elixir` for its library
directory), `--cpus <list>` (taskset CPU list, empty for no pinning; several lists separated
by `;` run that many cases at a time),
`--cases <id,id>` (a subset; ids are the first element of each entry in
`cases()` in `libbench.erl`), `--cases-md` (print the cases table below).

## Reading the table

- **ERTS ns / Arinsal ns**: wall-clock nanoseconds per loop iteration (one
  call plus the loop step), p50, median of 10 VM starts.
- 🟢 / 🔴 / ⚪: Arinsal is faster, slower, or this run cannot tell the two
  runtimes apart, by the test above; ❌ marks a case that failed.
- **(%)** after an Arinsal value: its difference from ERTS in the same column,
  (Arinsal - ERTS) / ERTS. Negative means Arinsal takes less time, CPU or
  memory; -50% means a call takes half the time on Arinsal. The summary line
  gives the geometric mean of these ratios over all cases.
- **p99**: the 99th percentile of the samples of all 10 starts; it
  shows how stable the timing is, including garbage collection.
- **CPU ns**: CPU time per call of the whole VM, all threads. Above the wall
  time when other runtime threads work during the call.
- **RSS MB**: peak resident memory of the VM, which includes the case's input
  data.
- **instructions**: user-space instructions per loop iteration (median of the
  starts). It does not depend on clock frequency or on other load on the
  machine, so it shows small changes in the executed code; it does not show
  cache misses or stalls. It still differs between starts when the runtime
  takes a different path in a start (for example, garbage collections at
  different heap sizes).
- **FAIL**: the case raised an error or returned a different result on one of
  the runtimes; the reason is listed under the section's table.

The header line of `results.md` names the machine, OS, OTP and Elixir
versions, the flags, the CPUs, the date and what other work did on them. The table
belongs to the commit it is stored in: it measures Arinsal built from that
commit.

## Cases

| section | function | input | loop | K |
|---|---|---|---|--:|
| lists | `lists:reverse/1` | 100 | fixed | 75000 |
| lists | `lists:reverse/1` | 10 000 | fixed | 590 |
| lists | `lists:sort/1` | 100 random ints | walk | 4400 |
| lists | `lists:sort/1` | 10 000 random ints | walk | 22 |
| lists | `lists:usort/1` | 100 random ints | walk | 4400 |
| lists | `lists:keyfind/3` | 100 tuples | walk | 210000 |
| lists | `lists:member/2` | 100 | walk | 220000 |
| lists | `lists:map/2` | 100 | fixed | 22000 |
| lists | `lists:foldl/3` | 100 | fixed | 45000 |
| lists | `lists:seq/2` | 1000 | fixed | 5500 |
| lists | `lists:append/2` | 100 + 100 | fixed | 94000 |
| lists | `lists:subtract/2` | 100 - 10 | fixed | 23000 |
| lists | `lists:zip/2` | 100 | fixed | 17000 |
| lists | `lists:flatten/1` | nested, 100 leaves | fixed | 14000 |
| lists | `lists:nth/2` | 100 | walk | 200000 |
| maps | `maps:get/2` | 8 keys | walk | 2500000 |
| maps | `maps:get/2` | 1000 keys | walk | 1400000 |
| maps | `maps:find/2` | 8 keys | walk | 960000 |
| maps | `maps:find/2` | 1000 keys | walk | 710000 |
| maps | `maps:is_key/2` | 8 keys | walk | 1300000 |
| maps | `maps:is_key/2` | 1000 keys | walk | 780000 |
| maps | `maps:put/3` | 8 keys, new key | walk | 590000 |
| maps | `maps:put/3` | 1000 keys, new key | walk | 240000 |
| maps | `maps:put/3` | 8 keys, existing key | walk | 810000 |
| maps | `maps:put/3` | 1000 keys, existing key | walk | 230000 |
| maps | `maps:update/3` | 8 keys | walk | 750000 |
| maps | `maps:update/3` | 1000 keys | walk | 230000 |
| maps | `maps:remove/2` | 8 keys | walk | 650000 |
| maps | `maps:remove/2` | 1000 keys | walk | 250000 |
| maps | `maps:from_list/1` | 8 | fixed | 260000 |
| maps | `maps:from_list/1` | 32 | fixed | 44000 |
| maps | `maps:from_list/1` | 1000 | fixed | 170 |
| maps | `maps:to_list/1` | 8 keys | fixed | 440000 |
| maps | `maps:to_list/1` | 1000 keys | fixed | 2700 |
| maps | `maps:keys/1` | 8 keys | fixed | 640000 |
| maps | `maps:keys/1` | 1000 keys | fixed | 1800 |
| maps | `maps:fold/3` | 8 keys | fixed | 210000 |
| maps | `maps:fold/3` | 1000 keys | fixed | 1500 |
| maps | `maps:merge/2` | 100 + 100 keys | fixed | 20000 |
| binary | `binary:split/2` | 1 KB | fixed | 70000 |
| binary | `binary:split/3 [global]` | 1 KB | fixed | 7700 |
| binary | `binary:match/2` | 1 KB | fixed | 64000 |
| binary | `binary:matches/2` | 1 KB | fixed | 6300 |
| binary | `binary:replace/4 [global]` | 1 KB | fixed | 5900 |
| binary | `binary:part/3` | 200 of 1 KB | fixed | 1200000 |
| binary | `binary:copy/2` | 1 KB x 4 | fixed | 130000 |
| binary | `binary:encode_unsigned/1` | 56-bit integer | fixed | 1400000 |
| binary | `binary:decode_unsigned/1` | 7 bytes | fixed | 2300000 |
| erlang | `term_to_binary/2` | small tuple, options [] | fixed | 190000 |
| erlang | `term_to_binary/2` | 1 KB term, options [] | fixed | 8900 |
| erlang | `binary_to_term/1` | small tuple | walk | 150000 |
| erlang | `binary_to_term/1` | 1 KB term | walk | 4700 |
| erlang | `phash2/1` | small tuple | fixed | 330000 |
| erlang | `phash2/1` | 1 KB term | fixed | 8500 |
| erlang | `iolist_to_binary/1` | nested 1 KB | fixed | 4800 |
| erlang | `iolist_size/1` | nested 1 KB | fixed | 11000 |
| erlang | `binary_to_list/1` | 1 KB | fixed | 12000 |
| erlang | `list_to_binary/1` | 1 KB | fixed | 5600 |
| erlang | `integer_to_binary/1` | small | fixed | 710000 |
| erlang | `integer_to_binary/1` | 200-bit | fixed | 42000 |
| erlang | `binary_to_integer/1` | small | walk | 1200000 |
| erlang | `binary_to_integer/1` | 200-bit | walk | 60000 |
| erlang | `float_to_binary/2 [short]` | float | fixed | 440000 |
| erlang | `binary_to_float/1` | float text | walk | 130000 |
| erlang | `atom_to_binary/1` | 11-char atom | fixed | 2100000 |
| erlang | `binary_to_existing_atom/1` | 100 atoms | walk | 420000 |
| erlang | `tuple_to_list/1` | 10 | fixed | 820000 |
| erlang | `list_to_tuple/1` | 10 | fixed | 940000 |
| string | `string:split/2` | UTF-8 binary, 100 chars | fixed | 67000 |
| string | `string:trim/1` | UTF-8 binary, 100 chars | fixed | 2900 |
| string | `string:lowercase/1` | UTF-8 binary, 100 chars | fixed | 2900 |
| string | `string:uppercase/1` | UTF-8 binary, 100 chars | fixed | 2800 |
| string | `string:find/2` | UTF-8 binary, 100 chars | fixed | 48000 |
| string | `string:replace/3` | UTF-8 binary, 100 chars | fixed | 58000 |
| string | `string:length/1` | UTF-8 binary, 100 chars | fixed | 2600 |
| string | `unicode:characters_to_binary/1` | 100 chars (list) | fixed | 40000 |
| string | `unicode:characters_to_list/1` | 100 chars (UTF-8 binary) | fixed | 56000 |
| json | `json:encode/1` | small object | fixed | 90000 |
| json | `json:encode/1` | 1 KB document | fixed | 2800 |
| json | `json:decode/1` | small object | walk | 64000 |
| json | `json:decode/1` | 1 KB document | walk | 1100 |
| json | `base64:encode/1` | 1 KB | fixed | 5500 |
| json | `base64:decode/1` | 1 KB | fixed | 5000 |
| json | `re:run/3` | 100 bytes, compiled pattern | fixed | 25000 |
| json | `re:replace/4 [global]` | 100 bytes, compiled pattern | fixed | 7500 |
| ets | `ets:lookup/2` | set, 1000 rows | walk | 520000 |
| ets | `ets:lookup/2` | ordered_set, 1000 rows | walk | 250000 |
| ets | `ets:insert/2` | set, 1000 rows | walk | 430000 |
| ets | `ets:insert/2` | ordered_set, 1000 rows | walk | 190000 |
| ets | `ets:update_counter/3` | set, 1000 rows | walk | 430000 |
| ets | `ets:select/2` | set, 100 rows | fixed | 4300 |
| ets | `ets:match_object/2` | set, 100 rows | fixed | 7700 |
| ets | `ets:tab2list/1` | set, 100 rows | fixed | 4100 |
| data | `queue:in/2 + queue:out/1` | 100 items | fixed | 610000 |
| data | `gb_trees:insert/3` | 1000 keys, new key | walk | 130000 |
| data | `gb_trees:lookup/2` | 1000 keys | walk | 270000 |
| data | `sets:add_element/2` | version 2, 1000, new element | walk | 200000 |
| data | `sets:is_element/2` | version 2, 1000 | walk | 990000 |
| data | `array:get/2` | 1000 | walk | 990000 |
| data | `array:set/3` | 1000 | walk | 290000 |
| other | `persistent_term:get/1` | small tuple | fixed | 660000 |
| other | `atomics:add/3` | 1 atomic | fixed | 910000 |
| other | `counters:add/3` | 1 counter | fixed | 830000 |
| other | `math:sqrt/1` | float | fixed | 1900000 |
| other | `math:pow/2` | float, float | fixed | 860000 |
| other | `io_lib:format/2 "~p"` | small term | fixed | 13000 |
| other | `io_lib:format/2 "~s ~b ~.2f"` | string, int, float | fixed | 11000 |
| elixir | `Enum.map/2` | 100 | fixed | 15000 |
| elixir | `Enum.reduce/3` | 100 | fixed | 58000 |
| elixir | `Enum.sort/1` | 100 random ints | walk | 4400 |
| elixir | `Enum.join/2` | 100 strings | fixed | 5600 |
| elixir | `Map.get/2` | 8 keys | walk | 1300000 |
| elixir | `Map.get/2` | 1000 keys | walk | 950000 |
| elixir | `Map.put/3` | 8 keys, new key | walk | 470000 |
| elixir | `Map.put/3` | 1000 keys, new key | walk | 200000 |
| elixir | `Keyword.get/2` | 10 keys | walk | 690000 |
| elixir | `String.split/2` | UTF-8 binary, 100 chars | fixed | 40000 |
| elixir | `String.trim/1` | UTF-8 binary, 100 chars | fixed | 150000 |
| elixir | `String.downcase/1` | UTF-8 binary, 100 chars | fixed | 11000 |
| elixir | `Integer.to_string/1` | small | fixed | 670000 |
| elixir | `JSON.encode!/1` | small object | fixed | 56000 |
| elixir | `JSON.encode!/1` | 1 KB document | fixed | 2000 |
| elixir | `JSON.decode!/1` | small object | walk | 50000 |
| elixir | `JSON.decode!/1` | 1 KB document | walk | 1700 |
