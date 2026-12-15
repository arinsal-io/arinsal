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
any timing. The empty loop used to remove the loop cost has the same clauses.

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
| measured | 100 samples |
| loop cost | the same loop with an empty body (same K, same input list): 10 warm-up samples, then 100 samples; their median is subtracted from every measured sample |
| ns per call | (sample ns - median empty-loop sample ns) / K |
| reported | p50 and p99 of ns per call over the 100 samples (nearest rank); min, p50, p90, p99 and max per round go to `tmp/bench_modules/results.json` (not committed) |
| CPU ns per call | utime + stime of the whole OS process (all threads) from `/proc/self/stat`, read before and after the 100 measured samples and before and after the 100 empty-loop samples: (case CPU - empty-loop CPU) / (100 × K). The kernel counts CPU time in clock ticks (10 ms with USER_HZ 100) |
| RSS MB | `VmHWM` (peak resident set) from `/proc/self/status` after the run, in MiB (1 048 576 bytes); `VmRSS` goes to `tmp/bench_modules/results.json` |
| rounds | 3; in each round every case runs once on ERTS and then once on Arinsal, each in a fresh VM. Tables show the median of the 3 rounds |
| flags | `+S 1:1` (one scheduler, one dirty CPU scheduler) on both runtimes, `-noshell`; nothing else |
| pinning | both runtimes run under `taskset -c 4,12` (the two hardware threads of one physical core) |
| machine load | `run.py` reads `/proc/loadavg` before each case and records the maximum 1-min load. The benchmark's own VM keeps one CPU busy and adds 1.0 to the 1-min load, so the limit is 2.0: 1.0 for other work plus 1.0 for the benchmark. Above it `run.py` warns and `results.md` says the numbers are not publishable. Published tables are taken within the limit |
| one run at a time | `run.py` takes an exclusive lock (`arinsal_bench_modules.lock` in the system temp directory) before it starts any VM; a second `run.py` on the same machine waits until the first one exits, so two runs never share CPUs |

CPU time and RSS are read from Linux `/proc` files; on other operating systems
those columns are empty and no pinning is applied.

Both runtimes load the same `libbench.beam`, compiled by ERTS's `erlc`, and
the same Elixir `ebin` directory.

## Running

Requirements: Python 3, Erlang/OTP 29.1.1, Elixir 1.20.4 on OTP 29, and an
Arinsal build (its `erl` launcher).

```sh
# every case once on both runtimes (K = 100, 5 samples), compare results
python3 bench/modules/run.py --erts <path>/bin/erl --arinsal <path>/bin/erl --smoke

# full run: 3 rounds, writes docs/benchmarks/results.md and tmp/bench_modules/results.json
python3 bench/modules/run.py --erts <path>/bin/erl --arinsal <path>/bin/erl

# recompute K on ERTS (rewrites bench/modules/iterations.term)
python3 bench/modules/run.py --erts <path>/bin/erl --arinsal <path>/bin/erl --calibrate
```

Other options: `--elixir-ebin <dir>` (default: asks `elixir` for its library
directory), `--cpus <list>` (taskset CPU list, empty for no pinning),
`--cases <id,id>` (a subset; ids are the first element of each entry in
`cases()` in `libbench.erl`), `--cases-md` (print the cases table below).

## Reading the table

- **ERTS ns / Arinsal ns**: wall-clock nanoseconds per call, p50, loop cost
  removed, median of 3 rounds. Very cheap calls can come out near zero or
  slightly negative after the subtraction.
- **(%)** after an Arinsal value: its difference from ERTS in the same column,
  (Arinsal − ERTS) / ERTS. Negative means Arinsal takes less time, CPU or
  memory; −50% means a call takes half the time on Arinsal. The summary line
  gives the geometric mean of these ratios over all cases.
- **p99**: the 99th percentile of the 100 samples (median of 3 rounds); it
  shows how stable the timing is, including garbage collection.
- **CPU ns**: CPU time per call of the whole VM, all threads. Above the wall
  time when other runtime threads work during the call.
- **RSS MB**: peak resident memory of the VM, which includes the case's input
  data.
- **FAIL**: the case raised an error or returned a different result on one of
  the runtimes; the reason is listed under the section's table.

The header line of `results.md` names the machine, OS, OTP and Elixir
versions, the flags, the date and the maximum load during the run. The table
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
