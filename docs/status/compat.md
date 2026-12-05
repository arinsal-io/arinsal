# Compatibility status (2026-09-26)

Verified on master (`tmp/shim/erl -> target/debug/arinsal` first on `PATH`):

| Milestone | Command | Result |
|---|---|---|
| OTP boots like `erl` | `arinsal -noshell -eval 'io:format("ok~n"), halt().'` | `ok`, exit 0 |
| Elixir | `elixir -e 'IO.puts 1'`, `Enum`, `Regex`, `Task` | same output as erts |
| Mix on a project | `MIX_ENV=test mix test` in `arinsal-io/arinsal-demo` | 7/7, any seed |
| Elixir compiler on Arinsal | `mix compile --force` in the demo, then `mix test` | compiles, 7/7 |
| New project end to end | `mix new x && cd x && mix test` | 2 passed (1 doctest, 1 test) |

Stage-1 difftest: 79/79. BIF/NIF census coverage (`docs/status/gap.md`): 100% for boot, elixir, iex, mix.

Known issues:
- A fresh `mix new` + `mix test` crashed once in six runs (crash dump); not reproduced since.
- Debug build is slow (boot ~5 s); performance work comes next (`docs/arch/README.md`).
- Open gaps collected during the push (port exit signals delivered as messages, `list_to_pid/port/ref`, trace delivery, `system_flag` not reflected in `system_info`, ETS registry mutex, owner-exit hooks, etc.) are tracked for the review that starts the performance phase.
- Third-party project suites (`docs/testing.md`, layer 6) have not been started.
