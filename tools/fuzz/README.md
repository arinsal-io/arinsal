# Random programs on `erl` and on Arinsal

`tools/fuzz/run.sh` writes programs from seeds, runs each on `erl` 29.1.1 and on Arinsal and
compares what they do. A difference is cut down to a small program and saved as one `.erl` file.

```
tools/fuzz/run.sh count=200                          # seeds 1 to 200 of every family
tools/fuzz/run.sh families=ets,maps from=1 count=500
tools/fuzz/run.sh seconds=600 from=20270101          # a fixed time, shared by the families
tools/fuzz/run.sh show=procs from=17                 # the text of a program
tools/fuzz/run.sh file=X.erl options=ets             # one program from a file, run as that family
```

`ARINSAL_BIN` names the runtime (`target/release/arinsal`). The exit status is 0 without a
difference. The options are in the head of `run.sh`.

## Families

| family | programs |
|---|---|
| `bifs` | BIFs and library functions with random terms, many of them of a wrong type |
| `bits` | binaries built from random segments and matched; bit strings that grow from a common beginning |
| `maps` | sequences of map operations, below and above 32 keys |
| `ets` | sequences of operations on one or two tables of every type |
| `procs` | links, monitors, aliases, signals, names, timers, one step after the other |
| `code` | versions of a module loaded, deleted and purged while processes run and hold them |
| `facts` | loops over integers with comparisons at the edges of their ranges |
| `jit` | loops and calls for the optimising compiler (`tools/tier2_fuzz`) |
| `folds` | loops and folds that update a map (`tools/map_token_fuzz`) |
| `signals` | processes that run at the same time, against rules (`tools/sig_fuzz`) |
| `ports` | sockets and ports (`tools/port_fuzz`) |
| `specs`, `shared_table` | match specifications; one table and readers on every scheduler (`crates/vm/tests/ets`) |
| `equality`, `identity`, `order`, `list_walks`, `queue`, `exchange`, `nifs` | the random modules of `crates/vm/tests/fixtures` |

A family is a function from a seed to `{Text, Options}`. `Text` is a module that exports
`fuzz_cases/0`, a list of `{Function, Arguments}`. To add one, write `fuzz_<name>.erl` with
`program(Seed, Name)`, or a clause in `fuzz_corpus.erl` for a module that draws while it runs, and
name it with its share of the time in `families/0` of `fuzz.erl`.

Options: `stages` (below), `timeout` in milliseconds for one stage of one case,
`trace => full` (calls, messages and process events instead of calls alone), `schedulers`,
`runner` (a module that runs the program itself).

Atoms that a program uses as keys of maps have to be in the list in `fuzz_worker:main/0`: the
order of small maps is the order in which the node met the atoms.

## What is compared

`tools/tier2_fuzz/fuzz_worker.erl` runs a program in both nodes. Each case runs in several stages:
`cold`, while the optimising compiler works on it, with its code, after many calls, traced, no
longer traced, as old code, and loaded again. Heap sizes and places in the time slice differ.
Compared are, for each stage:

- the value, or the exception with its whole stack and `error_info`;
- the messages that arrived, in their order;
- the trace messages, for each process in their order (`traced`);
- the reductions. More than `erl` is a difference. Fewer is one only in the cold stage and
  only when the program does nothing that `docs/runtime` describes as cheaper. The reductions of
  processes that race each other are not compared.

A runtime that ends, hangs or runs out of memory is a difference too. A stage has three minutes: on a
loaded machine a program that needs a tenth of a second was seen to take 38 seconds, in `erl`. What
the processes were doing when the time was over is in `difference.txt`.

## When `erl` differs from itself

Before a difference is reported, the program runs on three new nodes of `erl`, with one, two and
four schedulers. The places of a result that differ between these runs are not compared; the rest of
the result is, after five more runs of `erl`. A program of which nothing is left to report is counted
as `erl_varies`; `varies.tsv` says where the runs parted. A difference of reductions has to stay over eight more pairs
of new nodes, because the cost of building a large map differs from node to node in both
runtimes. A difference that Arinsal does not show each time is reported with how often it did.

## Output

`<out>/failures/<family>_<seed>/` holds the small program with the seed, both results and the
command in its head, the original program and the details. `<out>/failures.tsv` has one line for each.

Two differences are the same one when their kind is the same (value or trace, in which stage, what
each runtime gave: an integer, a list, `badarg`) and their small programs are made of the same
functions, operators and options. So a known difference in `ets:insert/2` does not hide one in
`ets:select/2`. The second program of a difference counts as `repeated`, or as `known` when the
difference is in the file given as `known=`. To find that out each program is cut down, which takes up
to two minutes of the time of its family. After ten of one kind in a run the next ones are only
counted, as `not_looked`; their seeds are in the log. A program with a known difference is searched
for a second one of another kind.

The other counts: `erl_no_result` (`erl` reached the limit of time or memory), `unchecked` (the run
was stopped before it was sure; the seed is in the log), `no_program` (the generator wrote something
that does not compile, a fault of the tool).

The small file is ready to become a regression test: copy it to `crates/vm/tests/fixtures` and compare
`fuzz_cases/0` of both runtimes, or run it with `file=`, which exits with 1 while it differs.

## The night run

```
FUZZ_LOCKS=<lock file>:<lock file> systemd-run --user --unit=fuzz-night -E FUZZ_LOCKS \
    -p MemoryMax=24G -p MemorySwapMax=0 -p OOMPolicy=continue <repository>/tools/fuzz/night.sh 14400
```

It uses cores 4 to 7 only and takes its seeds from the date. `FUZZ_LOCKS` names the files that
benchmarks lock with `flock`. While one is locked the run does not start, and a benchmark that begins
later stops all programs in about ten seconds. A node may use 6 GB of addresses and leaves no core
file. All failures of a night
are in one directory, and one line for each night is added to `tmp/fuzz_nights/summary.txt`:

```
fuzz 20261228: programs=… different=… … broken=0 blocks=24 waited=0s arinsal=<md5> …/failures.tsv
```

Lines of a `failures.tsv` copied to `tmp/fuzz_nights/known.tsv` are counted as `known` in the next
nights. Delete a line when its cause is fixed. A node ends when its driver does, however that ended;
the systemd unit ends one that hangs.
