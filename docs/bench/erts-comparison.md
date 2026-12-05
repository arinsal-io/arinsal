# erts vs Arinsal comparison

The Elixir OTP application and its Benchee scenarios are maintained in the standalone [arinsal-demo repository](https://github.com/arinsal-io/arinsal-demo). Each scenario targets one runtime area: maps, lists, binaries, strings, tuples and structs, control flow, processes, ETS, or Jason JSON handling.

## Run

Install the versions in the demo's `.tool-versions` file and fetch its dependencies:

```sh
asdf install
mix deps.get
```

Run the suite once on reference ERTS, then on Arinsal. Mix launches the runtime selected on `PATH`; the `RUNTIME` variable labels the saved Benchee result. The asdf setup in the demo README selects Arinsal. For the reference run, put Erlang/OTP 29.1.1 and Elixir 1.20.4 on `PATH`.

```sh
RUNTIME=erts make compare SUITE=all
RUNTIME=arinsal make compare SUITE=all
```

Use `QUICK=1` for a shorter run or `SUITE=maps` to limit the scenarios. The script compares the Arinsal run with the latest saved erts result. Tables and raw Benchee output go under `bench/out/` in the standalone demo repository.

## Reading the results

- Compare iterations per second and relative standard deviation for each runtime.
- Re-run noisy rows on the same machine and with the same build before drawing conclusions.
- Benchee memory and reduction measurements are not compared: Arinsal and erts expose intentional differences there. Use the external peak-RSS measurements from `tools/bench/compare.py` for process memory.
- The suite measures relative speed; the project performance gate remains the Go comparison in `tools/bench/`.
