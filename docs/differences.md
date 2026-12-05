# Intentional differences from erts 29.1.1

Arinsal must behave exactly like erts 29.1.1 for every program **except** in the observations listed here. These are internal resource and identity details that OTP itself documents as implementation-specific or exposes only through the undocumented `erts_debug` module. Fixing them to erts' exact values would forbid the architectures chosen in `docs/arch/` (allocation elision in optimized code, lazy process storage, shared immutable data), so they are excluded from the compatibility contract (`docs/plan.md`, "Список навмисних відмінностей").

Tests that check these exact values are recorded as expected differences in `tests/otp/expected.toml` and the e2e manifests (`docs/testing.md`), each pointing to a row below.

| # | Observation | What Arinsal guarantees instead |
|---|---|---|
| D1 | Exact reduction counts (`process_info(P, reductions)`, `statistics(reductions)`, `erlang:bump_reductions/1` effect size, trace timestamps derived from them) | Counts are monotonic and proportional to work; every process is preempted within a bounded amount of work, so fairness and liveness match erts. Exact per-instruction/BIF charges are not reproduced. |
| D2 | Memory sizes: `process_info(P, memory \| heap_size \| total_heap_size \| stack_size \| garbage_collection \| garbage_collection_info)`, `erlang:memory/0,1`, `erts_debug:size/1`, `erts_debug:flat_size/1`, allocator info in `erlang:system_info/1` | Values are real, consistent and monotonic under growth, and the controls work (`min_heap_size`, `max_heap_size` kill/log, `fullsweep_after`, `hibernate`, `garbage_collect/1,2`). Byte-for-byte equality with erts is not provided; optimized code may avoid allocating terms that never escape. |
| D3 | GC timing: *when* a process collects, how many collections happen, GC trace event contents | Collections happen at safepoints; `garbage_collect/1,2` and `max_heap_size` semantics hold. |
| D4 | Term sharing identity: `erts_debug:same/2`, sharing-preserving copy behaviour, whether two terms (from `ets:lookup`, messages, `persistent_term`) share memory | Value semantics are identical: terms are immutable, `=:=`/`==`, hashing, ordering, ETF and NIF access are unchanged. Arinsal may share immutable data where erts copies. |
| D5 | Scheduler identity and layout: `erlang:system_info(scheduler_id)`, scheduler/dirty scheduler counts defaults, run-queue lengths, `scheduler_wall_time` details | Configured counts (`+S`, `+SDcpu`, …) are respected; defaults follow the machine. |
| D7 | `erlang:system_info(system_version)` text (the shell banner) | Carries `[arinsal <version>]` in place of `[source]`, so it is visible which runtime runs. `otp_release`, `version` (`17.1`, the ERTS release Arinsal maps) and every other numeric key are identical to erts. |
| D6 | `erts_debug` internals not listed above (`disassemble`, `df`, `get_internal_state`, `set_internal_state`, instruction counts, BEAM-asm details), `erlang:system_info(emu_flavor)` / `emu_type` values, crash-dump file format | Documented where implemented; not part of the contract. |

Everything else — results, exceptions (class, reason, stack trace frames and locations), message ordering, signal semantics, links/monitors, timers, ETS semantics, code loading and purging, tracing of calls/messages/processes, distribution protocol, NIF/driver ABI, ETF — must match erts exactly.

Adding a row requires a supervisor decision and a reason tied to a measured performance need.
