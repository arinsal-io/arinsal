# Projects of others on a packaged runtime

Run before a release. `erl` and the package run the same sources; any difference is a finding.

1. **Compiler output** (no download, no container). `compile_otp.erl` compiles the sources of an
   installed OTP, `compile_elixir.sh` those of an installed Elixir, each with the runtime that runs
   it; `compare_beams.py <expected> <actual>` compares the trees. Elixir compiles in parallel: run it
   twice on `erl` first, what differs there is no finding. `Mix.Tasks.New` differs so in its `ExCk`
   chunk, the same term with its map keys in the order in which the atoms were created.
2. **Examples of the documentation** (no download, no container).
   `elixir doc_examples.exs elixir` and `elixir doc_examples.exs otp stdlib crypto ...`. Some examples
   need helpers of Elixir's own tests and fail everywhere: compare the lists of failures.
3. **Projects** (`projects.txt`, pinned). `fetch.py <dir>` downloads them and the packages of their
   lock files, and checks the checksums; it runs none of their code. `run.py` compiles and tests each
   in a container without a network, on both runtimes, and prints a table with results, times and the
   beams that differ.

`docker` is the one in `PATH`. Rebar projects get only the packages in `rebar.lock`; test
dependencies that are not locked are missing without a network, and their run fails on both sides.
