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
3. **Projects** (`projects.txt`, pinned). `fetch.py <dir>` downloads them, the packages of their lock
   files and what they need for their tests but do not lock (`extras.txt`), and checks the checksums;
   it runs none of their code. `run.py` compiles and tests each in a container without a network, on
   both runtimes at the same time, two cores each, and prints a table.

```sh
python3 -I tools/eco/fetch.py tmp/dl
python3 tools/eco/run.py --erl <OTP root> --arinsal <package>/lib/arinsal/otp \
    --elixir <Elixir root> tmp/dl tmp/out [project ...]
```

`docker` is the one in `PATH`; the container uses `/usr` of the host, which must be an Ubuntu 26.04
with gcc, make, git, cmake and `psql`.

How to read the result:

- **Beams.** One that differs is no finding when its chunks hold the same terms (the keys of a small map
  are written in the order in which the atoms were created), or when builds with `erl` differ among
  themselves. Such files are listed in `beams.txt` with the reason.
- **Tests.** When the two sets of failed tests differ, both run three times more. `tests.txt` has how
  often each test failed on each side. Only a test that always fails on one side and never on the other
  counts; look at the others by hand.
- Tests of the internet, of tools that are not in the container or of a git checkout fail on both sides.

`ecto_sql`, `postgrex` and `oban` need a PostgreSQL in `<dir>/tools/pg`: `lib/postgresql/17` and
`share/postgresql` of the image `postgres:17.6`, taken out with `docker create` and `docker cp`, and in
`libs` the ICU, libxml2 and liblzma that its `postgres` links to. `postgres.sh` starts it in the
container, on the loopback interface. The tests of `oban` against MySQL are left out.

## Result

2026-12-25, x86-64, `erl` 29.1.1 with Elixir 1.20.4 against Arinsal 29.1.1-dev, on a loaded machine
(times are comparable between the two columns only). 67 projects, 19219 beams. In the first
round `erl` passed 56002 tests and failed 76, Arinsal passed 56004 and failed 74.
**No test failed always on one side and never on the other.**

¹ The output of the project depends on which modules the parallel compiler has loaded, and both
runtimes give the same two results: the `Compiled` schemas of Absinthe
(`Absinthe.Blueprint.Schema.functions/1` asks `Code.ensure_loaded?/1`), and in Livebook the signatures of
an implementation of a protocol, which Elixir's checker takes from the struct if it is loaded.

² Tests that depend on timing or on random data; the table has the failures of the first round, and
the further rounds showed most of them on both sides. Not on both sides:
- Phoenix restarts a server on the same port at once and got `eaddrinuse` in 4 of 4 rounds on `erl` and
  in none on Arinsal. A listener with 20 acceptors, killed and opened again 3000 times, gets it on both:
  28 and 40 times on `erl`, 2 and 6 times on Arinsal.
- Nx solves equations with random numbers. With the keys 1 to 8000 both runtimes give the same bits,
  and the test's condition fails for the same 42 keys.
- Seen once each, on Arinsal only: `kill_restart_h2` of gun (in 4 runs), and in Thousand Island (in 14
  runs) "should close the connection and call handle_error ..." and "should emit telemetry events as
  expected". In the last one an acceptor had not run yet when its server stopped. The log of Bandit's
  tests shows the same more often: up to 77 acceptors of a server find its listener gone, on `erl` up to
  4. It comes from the choice of the run queue at a wake (`docs/runtime/wake-affinity.md`): without it
  the log is as on `erl`.

`floki` (an NIF in Rust, downloaded) and `earmark_parser` (its `ssl_verify_fun` does not compile on OTP 29)
do not build here, `livebook` downloads `uv` before its tests; `mint_web_socket` and `rebar3` were not run.
The run of `lager` used an older build of the runtime than the others.

| project | version | beams | differ | build s, erl / Arinsal | passed / failed / skipped, erl | Arinsal | test s, erl / Arinsal |
|---|---|---|---|---|---|---|---|
| phoenix ² | v1.8.19 | 458 | 0 | 29.6 / 28.6 | 1132 / 6 / 33 | 1138 / 0 / 33 | 31.7 / 31.0 |
| phoenix_live_view | v1.2.18 | 763 | 0 | 55.8 / 55.4 | 1593 / 2 / 0 | 1593 / 2 / 0 | 20.3 / 18.7 |
| phoenix_html | v4.4.0 | 28 | 0 | 1.3 / 1.1 | 108 / 0 / 0 | 108 / 0 / 0 | 0.8 / 0.7 |
| phoenix_pubsub | v2.4.1 | 27 | 0 | 1.5 / 1.4 | 141 / 0 / 0 | 141 / 0 / 0 | 26.7 / 26.1 |
| phoenix_template | v1.1.0 | 60 | 0 | 3.1 / 3.0 | 17 / 0 / 0 | 17 / 0 / 0 | 0.6 / 0.6 |
| plug | v1.21.0 | 74 | 0 | 5.3 / 4.7 | 764 / 0 / 0 | 764 / 0 / 0 | 5.8 / 4.3 |
| plug_crypto | v2.2.1 | 12 | 0 | 1.2 / 1.0 | 52 / 0 / 0 | 52 / 0 / 0 | 1.3 / 1.2 |
| plug_cowboy | v2.9.0 | 234 | 0 | 44.0 / 41.6 | 54 / 0 / 0 | 54 / 0 / 0 | 11.6 / 11.6 |
| bandit | 1.16.0 | 884 | 0 | 55.0 / 54.6 | 1120 / 0 / 9 | 1120 / 0 / 9 | 29.4 / 27.2 |
| thousand_island ² | 1.6.0 | 630 | 0 | 43.7 / 43.0 | 129 / 0 / 0 | 128 / 1 / 0 | 13.2 / 13.6 |
| websock_adapter | 0.7.2 | 751 | 0 | 45.6 / 46.9 | 108 / 0 / 0 | 108 / 0 / 0 | 3.3 / 3.2 |
| ecto | v3.15.0 | 144 | 0 | 8.8 / 8.5 | 1659 / 0 / 0 | 1659 / 0 / 0 | 18.0 / 18.8 |
| ecto_sql | v3.15.0 | 368 | 0 | 20.7 / 19.3 | 1202 / 0 / 8 | 1202 / 0 / 8 | 22.4 / 21.6 |
| ecto_sqlite3 | v0.27.0 | 538 | 0 | 52.5 / 52.5 | 342 / 1 / 0 | 342 / 1 / 0 | 2.0 / 1.9 |
| db_connection | v2.10.3 | 31 | 0 | 2.1 / 1.9 | 18 / 0 / 0 | 18 / 0 / 0 | 3.2 / 3.2 |
| postgrex ² | v0.23.1 | 176 | 0 | 11.4 / 10.7 | 475 / 1 / 6 | 476 / 0 / 6 | 21.0 / 21.9 |
| jason | v1.4.5 | 117 | 0 | 3.9 / 3.8 | 445 / 0 / 0 | 445 / 0 / 0 | 1.1 / 1.0 |
| decimal | v3.2.1 | 23 | 0 | 2.5 / 2.5 | 358 / 0 / 53 | 358 / 0 / 53 | 4.6 / 4.6 |
| nimble_options | v1.2.0 | 92 | 0 | 4.0 / 3.5 | 160 / 0 / 0 | 160 / 0 / 0 | 1.0 / 0.9 |
| nimble_parsec | v1.4.2 | 11 | 0 | 1.4 / 1.3 | 160 / 0 / 0 | 160 / 0 / 0 | 3.1 / 3.0 |
| nimble_pool | v1.2.0 | 9 | 0 | 1.2 / 1.1 | 53 / 0 / 0 | 53 / 0 / 0 | 2.7 / 2.6 |
| nimble_csv | v1.3.1 | 11 | 0 | 1.2 / 1.1 | 29 / 0 / 0 | 29 / 0 / 0 | 0.8 / 0.7 |
| gen_stage | v1.3.2 | 18 | 0 | 1.5 / 1.5 | 212 / 0 / 0 | 212 / 0 / 0 | 3.6 / 3.7 |
| flow | v1.2.4 | 28 | 0 | 2.0 / 1.8 | 211 / 0 / 0 | 211 / 0 / 0 | 1.9 / 1.8 |
| broadway | v1.3.1 | 130 | 0 | 5.8 / 5.8 | 136 / 0 / 0 | 136 / 0 / 0 | 5.9 / 6.0 |
| oban | v2.24.3 | 1300 | 0 | 116.2 / 115.9 | 397 / 0 / 167 | 397 / 0 / 167 | 6.1 / 6.3 |
| finch | v0.25.0 | 671 | 0 | 33.5 / 33.3 | 289 / 2 / 1 | 289 / 2 / 1 | 32.6 / 32.5 |
| mint | v1.12.1 | 216 | 0 | 9.2 / 8.8 | 851 / 16 / 22 | 851 / 16 / 22 | 55.6 / 54.4 |
| req | v0.7.5 | 372 | 0 | 40.8 / 38.1 | 344 / 0 / 54 | 344 / 0 / 54 | 5.3 / 4.3 |
| tesla ² | v1.23.0 | 821 | 0 | 93.2 / 86.7 | 1379 / 0 / 0 | 1378 / 1 / 0 | 54.9 / 55.0 |
| telemetry | v1.4.3 | 7 | 0 | 0.4 / 0.4 | 42 / 0 / 0 | 42 / 0 / 0 | 5.0 / 4.9 |
| telemetry_metrics | v1.2.0 | 18 | 0 | 1.7 / 1.4 | 232 / 0 / 0 | 232 / 0 / 0 | 1.3 / 1.3 |
| absinthe | v1.14.2 | 726 | 44 ¹ | 19.3 / 19.4 | 1607 / 0 / 3 | 1607 / 0 / 3 | 21.6 / 20.4 |
| ash | v3.42.1 | 3492 | 0 | 148.4 / 140.3 | 6261 / 0 / 0 | 6261 / 0 / 0 | 181.4 / 181.2 |
| credo | v1.7.19 | 350 | 0 | 13.0 / 13.6 | 1703 / 0 / 58 | 1703 / 0 / 58 | 6.9 / 6.8 |
| dialyxir | 1.4.9 | 83 | 0 | 2.7 / 2.4 | 48 / 24 / 4 | 48 / 24 / 4 | 61.2 / 61.0 |
| livebook | v0.19.13 | 1622 | 1 ¹ | 106.6 / 105.6 | does not start | does not start |  |
| nx ² | v1.1.0 | 120 | 0 | 13.8 / 13.8 | 2935 / 0 / 0 | 2934 / 1 / 0 | 15.6 / 14.5 |
| ex_doc | v0.40.5 | 194 | 0 | 48.4 / 48.5 | 467 / 0 / 0 | 467 / 0 / 0 | 5.9 / 4.0 |
| gettext | v1.1.0 | 135 | 0 | 5.3 / 4.4 | 175 / 0 / 0 | 175 / 0 / 0 | 3.3 / 3.0 |
| swoosh | v1.32.0 | 659 | 0 | 75.7 / 72.5 | 950 / 0 / 44 | 950 / 0 / 44 | 8.7 / 8.3 |
| mox | v1.3.2 | 24 | 0 | 1.5 / 1.3 | 78 / 0 / 0 | 78 / 0 / 0 | 1.8 / 1.6 |
| stream_data | v1.4.0 | 170 | 0 | 6.1 / 5.4 | 172 / 0 / 13 | 172 / 0 / 13 | 3.9 / 3.8 |
| timex | 4.0.0 | 243 | 0 | 17.5 / 16.8 | 762 / 4 / 3 | 762 / 4 / 3 | 4.5 / 4.5 |
| floki | v0.38.5 | 49 | 0 | 8.0 / 9.9 | deps failed | deps failed |  |
| earmark_parser | v1.14.8 | 62 | 0 | 4.5 / 4.5 | deps failed | deps failed |  |
| makeup | v1.2.3 | 38 | 0 | 2.7 / 2.6 | 34 / 0 / 0 | 34 / 0 / 0 | 0.9 / 0.7 |
| castore | v1.0.22 | 9 | 0 | 1.1 / 0.8 | 1 / 0 / 0 | 1 / 0 / 0 | 0.4 / 0.4 |
| cachex | v4.1.1 | 87 | 0 | 2.2 / 1.8 | 214 / 2 / 0 | 214 / 2 / 0 | 51.7 / 49.1 |
| guardian | v2.5.0 | 595 | 0 | 20.4 / 21.0 | 284 / 0 / 0 | 284 / 0 / 0 | 4.5 / 4.3 |
| joken | v2.8.0 | 577 | 0 | 19.8 / 18.4 | 92 / 0 / 0 | 92 / 0 / 0 | 2.1 / 2.1 |
| libcluster | 3.6.1 | 65 | 0 | 4.1 / 3.6 | 200 / 3 / 0 | 200 / 3 / 0 | 25.3 / 24.6 |
| horde | v0.10.0 | 156 | 0 | 6.1 / 5.7 | 103 / 1 / 2 | 103 / 1 / 2 | 55.6 / 54.6 |
| quantum | v3.5.3 | 184 | 0 | 6.1 / 6.0 | 89 / 0 / 0 | 89 / 0 / 0 | 30.2 / 30.0 |
| cowboy | 2.23.0 | 101 | 0 | 29.0 / 28.3 | 5983 / 0 / 49 | 5983 / 0 / 49 | 352.2 / 355.3 |
| cowlib | 2.24.0 | 56 | 0 | 14.9 / 13.1 | 5602 / 0 / 0 | 5602 / 0 / 0 | 28.7 / 28.6 |
| ranch | 2.5.0 | 26 | 0 | 1.9 / 1.6 | 212 / 4 / 0 | 212 / 4 / 0 | 74.2 / 73.6 |
| gun ² | 2.9.0 | 101 | 0 | 29.9 / 30.2 | 966 / 1 / 1 | 965 / 2 / 1 | 197.9 / 189.0 |
| hackney | 4.15.0 | 160 | 0 | 34.4 / 32.8 | 1591 / 0 / 0 | 1591 / 0 / 0 | 168.4 / 164.8 |
| jsx | v3.1.0 | 9 | 0 | 0.6 / 0.6 | 8324 / 2 / 0 | 8324 / 2 / 0 | 26.3 / 26.4 |
| jiffy | 2.1.0 | 9 | 0 | 3.9 / 3.9 | 1588 / 0 / 0 | 1588 / 0 / 0 | 6.6 / 6.8 |
| lager | 3.9.2 | 37 | 0 | 1.6 / 1.5 | 355 / 6 / 0 | 355 / 6 / 0 | 219.1 / 217.8 |
| poolboy | 1.5.2 | 3 | 0 | 0.3 / 0.3 | 20 / 0 / 0 | 20 / 0 / 0 | 17.0 / 16.8 |
| recon | 2.5.6 | 6 | 0 | 0.7 / 0.8 | 34 / 0 / 1 | 34 / 0 / 1 | 4.3 / 4.1 |
| meck | v1.3.0 | 11 | 0 | 0.7 / 0.7 | 204 / 0 / 0 | 204 / 0 / 0 | 9.6 / 8.9 |
| proper ² | v1.5.0 | 26 | 0 | 1.7 / 1.7 | 617 / 1 / 0 | 616 / 2 / 0 | 44.5 / 38.3 |
| gproc | 1.3.0 | 12 | 0 | 1.4 / 1.2 | 119 / 0 / 0 | 119 / 0 / 0 | 6.7 / 6.2 |
