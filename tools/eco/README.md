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

2026-12-30, x86-64, `erl` 29.1.1 with Elixir 1.20.4 against the package of Arinsal 29.1.1-4, side by side on one
machine (times are comparable between the two columns only). 69 projects, 19700 beams. In the first round `erl`
passed 56003 tests and failed 73, Arinsal passed 56033 and failed 45.
**No test failed always on Arinsal and never on `erl`.**

¹ The signatures of an implementation of a protocol, `DBConnection.Query.MyXQL.Query`. Elixir's checker takes them
from the struct if the parallel compiler has loaded it already. Builds with `erl` give both results, too.

² Tests that failed in some of the four rounds:
- Phoenix restarts a server on the same port at once and got `eaddrinuse` in 4 of 4 rounds on `erl` and in
  none on Arinsal. A listener with 20 acceptors, killed and opened again 3000 times, gets it on both: 28 and 40 times on `erl`, 2 and 6
  times on Arinsal. The same error ended `hackney_redirect_tests` in 4 of 4 rounds on `erl`.
- 22 tests of Dialyxir failed in up to 3 of 4 rounds on `erl` and in none on Arinsal.
- `clean_reuse` of hackney failed in 1 of 4 rounds on Arinsal: a request opened a second connection. Alone it passes
  6000 times out of 6000 on both.

`floki` (an NIF in Rust, downloaded) and `earmark_parser` (its `ssl_verify_fun` does not compile on OTP 29)
do not build here, `livebook` downloads `uv` before its tests; the tests of `mint_web_socket` and `rebar3` were not run.

| project | version | beams | differ | build s, erl / Arinsal | passed / failed / skipped, erl | Arinsal | test s, erl / Arinsal |
|---|---|---|---|---|---|---|---|
| phoenix ² | v1.8.19 | 458 | 0 | 13.8 / 10.7 | 1134 / 4 / 33 | 1138 / 0 / 33 | 20.5 / 18.7 |
| phoenix_live_view | v1.2.18 | 763 | 0 | 25.1 / 22.7 | 1593 / 2 / 0 | 1593 / 2 / 0 | 11.1 / 10.1 |
| phoenix_html | v4.4.0 | 28 | 0 | 0.6 / 0.5 | 108 / 0 / 0 | 108 / 0 / 0 | 0.4 / 0.3 |
| phoenix_pubsub | v2.4.1 | 27 | 0 | 0.7 / 0.6 | 141 / 0 / 0 | 141 / 0 / 0 | 25.0 / 24.5 |
| phoenix_template | v1.1.0 | 60 | 0 | 1.4 / 1.1 | 17 / 0 / 0 | 17 / 0 / 0 | 0.3 / 0.2 |
| plug | v1.21.0 | 74 | 0 | 2.1 / 1.7 | 764 / 0 / 0 | 764 / 0 / 0 | 2.0 / 1.6 |
| plug_crypto | v2.2.1 | 12 | 0 | 0.6 / 0.4 | 52 / 0 / 0 | 52 / 0 / 0 | 0.9 / 0.9 |
| plug_cowboy | v2.9.0 | 234 | 0 | 19.3 / 13.6 | 54 / 0 / 0 | 54 / 0 / 0 | 10.7 / 10.6 |
| bandit | 1.16.0 | 884 | 0 | 22.6 / 18.2 | 1120 / 0 / 9 | 1120 / 0 / 9 | 17.8 / 16.8 |
| thousand_island | 1.6.0 | 630 | 0 | 18.3 / 14.8 | 129 / 0 / 0 | 129 / 0 / 0 | 9.7 / 9.3 |
| websock_adapter | 0.7.2 | 751 | 0 | 17.6 / 13.4 | 108 / 0 / 0 | 108 / 0 / 0 | 2.4 / 2.3 |
| ecto | v3.15.0 | 144 | 0 | 3.9 / 2.9 | 1659 / 0 / 0 | 1659 / 0 / 0 | 7.6 / 6.0 |
| ecto_sql | v3.15.0 | 368 | 1 ¹ | 8.7 / 6.7 | 1202 / 0 / 8 | 1202 / 0 / 8 | 10.8 / 8.9 |
| ecto_sqlite3 | v0.27.0 | 538 | 0 | 27.8 / 26.2 | 342 / 1 / 0 | 342 / 1 / 0 | 1.0 / 0.9 |
| db_connection | v2.10.3 | 31 | 0 | 1.0 / 0.8 | 18 / 0 / 0 | 18 / 0 / 0 | 2.8 / 2.8 |
| postgrex | v0.23.1 | 176 | 0 | 4.7 / 3.7 | 476 / 0 / 6 | 476 / 0 / 6 | 10.5 / 9.0 |
| jason | v1.4.5 | 117 | 0 | 2.2 / 1.8 | 445 / 0 / 0 | 445 / 0 / 0 | 0.6 / 0.5 |
| decimal | v3.2.1 | 23 | 0 | 1.1 / 0.9 | 358 / 0 / 53 | 358 / 0 / 53 | 2.0 / 1.7 |
| nimble_options | v1.2.0 | 92 | 0 | 1.6 / 1.3 | 160 / 0 / 0 | 160 / 0 / 0 | 0.4 / 0.3 |
| nimble_parsec | v1.4.2 | 11 | 0 | 0.6 / 0.5 | 160 / 0 / 0 | 160 / 0 / 0 | 1.2 / 1.0 |
| nimble_pool | v1.2.0 | 9 | 0 | 0.6 / 0.4 | 53 / 0 / 0 | 53 / 0 / 0 | 1.8 / 1.7 |
| nimble_csv | v1.3.1 | 11 | 0 | 0.6 / 0.5 | 29 / 0 / 0 | 29 / 0 / 0 | 0.4 / 0.3 |
| gen_stage | v1.3.2 | 18 | 0 | 0.8 / 0.6 | 212 / 0 / 0 | 212 / 0 / 0 | 1.9 / 1.6 |
| flow | v1.2.4 | 28 | 0 | 0.9 / 0.7 | 211 / 0 / 0 | 211 / 0 / 0 | 1.0 / 0.8 |
| broadway | v1.3.1 | 130 | 0 | 2.5 / 2.0 | 136 / 0 / 0 | 136 / 0 / 0 | 4.2 / 3.8 |
| oban | v2.24.3 | 1300 | 0 | 54.0 / 47.0 | 397 / 0 / 167 | 397 / 0 / 167 | 3.3 / 3.0 |
| finch | v0.25.0 | 671 | 0 | 16.3 / 12.7 | 289 / 2 / 1 | 289 / 2 / 1 | 30.4 / 29.8 |
| mint | v1.12.1 | 216 | 0 | 3.7 / 2.9 | 851 / 16 / 22 | 851 / 16 / 22 | 44.3 / 46.0 |
| mint_web_socket | v1.0.6 | 302 | 0 | 15.3 / 11.6 | not run | not run |  |
| req | v0.7.5 | 372 | 0 | 17.2 / 14.2 | 344 / 0 / 54 | 344 / 0 / 54 | 2.5 / 2.5 |
| tesla | v1.23.0 | 821 | 0 | 39.6 / 28.7 | 1379 / 0 / 0 | 1379 / 0 / 0 | 46.0 / 43.8 |
| telemetry | v1.4.3 | 7 | 0 | 0.3 / 0.2 | 42 / 0 / 0 | 42 / 0 / 0 | 4.7 / 4.6 |
| telemetry_metrics | v1.2.0 | 18 | 0 | 0.8 / 0.6 | 232 / 0 / 0 | 232 / 0 / 0 | 0.6 / 0.5 |
| absinthe | v1.14.2 | 726 | 0 | 8.3 / 6.6 | 1607 / 0 / 3 | 1607 / 0 / 3 | 8.9 / 7.2 |
| ash | v3.42.1 | 3492 | 0 | 67.5 / 53.7 | 6261 / 0 / 0 | 6261 / 0 / 0 | 84.6 / 71.5 |
| credo | v1.7.19 | 350 | 0 | 5.1 / 4.2 | 1703 / 0 / 58 | 1703 / 0 / 58 | 2.7 / 2.0 |
| dialyxir ² | 1.4.9 | 83 | 0 | 1.1 / 0.9 | 48 / 24 / 4 | 72 / 0 / 4 | 60.6 / 151.0 |
| livebook | v0.19.13 | 1622 | 0 | 49.9 / 41.6 | does not start | does not start |  |
| nx | v1.1.0 | 120 | 0 | 5.6 / 4.3 | 2935 / 0 / 0 | 2935 / 0 / 0 | 6.8 / 5.8 |
| ex_doc | v0.40.5 | 194 | 0 | 24.6 / 21.9 | 467 / 0 / 0 | 467 / 0 / 0 | 3.0 / 2.3 |
| gettext | v1.1.0 | 135 | 0 | 2.1 / 1.6 | 175 / 0 / 0 | 175 / 0 / 0 | 1.4 / 1.2 |
| swoosh | v1.32.0 | 659 | 0 | 30.8 / 23.0 | 950 / 0 / 44 | 950 / 0 / 44 | 4.0 / 3.7 |
| mox | v1.3.2 | 24 | 0 | 0.6 / 0.5 | 78 / 0 / 0 | 78 / 0 / 0 | 0.8 / 0.7 |
| stream_data | v1.4.0 | 170 | 0 | 2.4 / 1.9 | 172 / 0 / 13 | 172 / 0 / 13 | 1.8 / 1.4 |
| timex | 4.0.0 | 243 | 0 | 7.8 / 6.0 | 762 / 4 / 3 | 762 / 4 / 3 | 2.0 / 1.6 |
| floki | v0.38.5 | 49 | 0 | 9.7 / 7.8 | deps failed | deps failed |  |
| earmark_parser | v1.14.8 | 62 | 0 | 2.1 / 1.6 | deps failed | deps failed |  |
| makeup | v1.2.3 | 38 | 0 | 1.2 / 1.0 | 34 / 0 / 0 | 34 / 0 / 0 | 0.4 / 0.3 |
| castore | v1.0.22 | 9 | 0 | 0.5 / 0.4 | 1 / 0 / 0 | 1 / 0 / 0 | 0.2 / 0.2 |
| cachex | v4.1.1 | 87 | 0 | 1.5 / 1.2 | 214 / 2 / 0 | 214 / 2 / 0 | 46.3 / 44.3 |
| guardian | v2.5.0 | 595 | 0 | 8.4 / 6.7 | 284 / 0 / 0 | 284 / 0 / 0 | 3.0 / 2.8 |
| joken | v2.8.0 | 577 | 0 | 7.8 / 6.3 | 92 / 0 / 0 | 92 / 0 / 0 | 0.9 / 0.8 |
| libcluster | 3.6.1 | 65 | 0 | 1.7 / 1.3 | 200 / 3 / 0 | 200 / 3 / 0 | 21.6 / 20.9 |
| horde | v0.10.0 | 156 | 0 | 2.6 / 2.3 | 103 / 1 / 2 | 103 / 1 / 2 | 48.5 / 47.8 |
| quantum | v3.5.3 | 184 | 0 | 2.6 / 2.2 | 89 / 0 / 0 | 89 / 0 / 0 | 29.6 / 29.5 |
| cowboy | 2.23.0 | 101 | 0 | 16.1 / 12.1 | 5983 / 0 / 49 | 5983 / 0 / 49 | 340.1 / 333.5 |
| cowlib | 2.24.0 | 56 | 0 | 9.1 / 6.7 | 5602 / 0 / 0 | 5602 / 0 / 0 | 24.9 / 22.8 |
| ranch | 2.5.0 | 26 | 0 | 1.1 / 0.9 | 212 / 4 / 0 | 212 / 4 / 0 | 70.8 / 70.1 |
| gun | 2.9.0 | 101 | 0 | 15.7 / 11.8 | 966 / 1 / 1 | 966 / 1 / 1 | 177.0 / 173.9 |
| hackney ² | 4.15.0 | 160 | 0 | 16.5 / 11.3 | 1589 / 0 / 0 | 1591 / 0 / 0 | 135.2 / 127.5 |
| jsx | v3.1.0 | 9 | 0 | 0.4 / 0.3 | 8324 / 2 / 0 | 8324 / 2 / 0 | 25.7 / 25.5 |
| jiffy | 2.1.0 | 9 | 0 | 2.3 / 2.2 | 1588 / 0 / 0 | 1588 / 0 / 0 | 5.7 / 5.5 |
| lager | 3.9.2 | 37 | 0 | 0.7 / 0.6 | 355 / 6 / 0 | 355 / 6 / 0 | 211.6 / 210.2 |
| poolboy | 1.5.2 | 3 | 0 | 0.2 / 0.2 | 20 / 0 / 0 | 20 / 0 / 0 | 16.6 / 16.5 |
| recon | 2.5.6 | 6 | 0 | 0.3 / 0.3 | 34 / 0 / 1 | 34 / 0 / 1 | 3.6 / 3.5 |
| meck | v1.3.0 | 11 | 0 | 0.3 / 0.3 | 204 / 0 / 0 | 204 / 0 / 0 | 5.0 / 4.1 |
| proper | v1.5.0 | 26 | 0 | 1.0 / 0.8 | 617 / 1 / 0 | 617 / 1 / 0 | 26.9 / 18.0 |
| gproc | 1.3.0 | 12 | 0 | 0.6 / 0.4 | 119 / 0 / 0 | 119 / 0 / 0 | 4.1 / 3.5 |
| rebar3 | 3.28.1 | 179 | 0 | 3.4 / 2.8 | not run | not run |  |
