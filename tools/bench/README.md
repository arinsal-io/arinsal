# Benchmarks

Benchmarks that compare Arinsal with ERTS (Erlang/OTP 29.1.1).

- `parity/`: the parity suite; `parity.erl` runs each operation on both
  runtimes and `run.py` compares them.
- `prims/`: process and messaging primitives.
- `timers_cost/`: timer start and cancel cost.
- `mnesia/`, `nif/`, `phoenix_prims_bench.erl`: focused subsystem probes.

Benchmarks against Go and Rust live in
[arinsal-bench](https://github.com/arinsal-io/arinsal-bench).
