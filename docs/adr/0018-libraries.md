# ADR 0018: Runtime and development libraries

- Status: Accepted
- Date: 2026-09-25

## Context
Library choices must support OTP 29.1.1 behavior and the performance goal of beating Go
and approaching Rust, while limiting memory overhead and runtime coupling. User-visible
byte compatibility matters for ETF, hashes, compression, and numeric formatting.
Dependencies must use permissive licenses; LGPL is excluded from static binaries. Tokio
is allowed only as an optional extension bridge, not as the VM runtime.

## Decision
Use the selections below. “Rejected” records an explicit alternative from the roadmap;
an em dash means none was named. The PCRE2 implementation is OTP's patched source built
with `cc`, and zlib is stock zlib through `libz-sys`.

| Area | Chosen | Rejected | Why |
| --- | --- | --- | --- |
| Global allocator | `mimalloc` | `jemalloc` | Process heaps remain custom; general allocation blocks come from mimalloc. |
| Large memory regions | `memmap2`, `rustix` (`madvise`) | — | Needed for literals and shared terms. |
| Bignums | `num-bigint`, with an `i128` fast path | `malachite` (LGPL-3.0), `rug`/GMP (LGPL) | Permissive licensing; convert heap word arrays for arithmetic. Consider `dashu-int` or custom slice arithmetic if profiling warrants it. |
| Short float formatting | `ryu` | — | Used for `float_to_list([short])` and `~p`. |
| Decimal/scientific float formatting | Custom formatter compatible with `snprintf("%.*e")` | `format!("{:e}")` | Rust exponent spelling differs (`e0` vs `e+00`). |
| Float parsing | `str::parse::<f64>` plus Erlang syntax validator | `lexical` | Standard parsing supplies correct rounding; Erlang syntax needs validation. |
| Hashes | Port OTP C from `utils.c` and `erl_map.c` | General hash crates | `phash2`, map hash, and `erlang:hash` require bit-for-bit compatibility. |
| zlib | `libz-sys` with stock zlib | `flate2` with `zlib-rs` | OTP's `zlib_nif.c` uses low-level APIs including `deflateParams`; stock zlib is selected for matching bytes. |
| zstd | `zstd-sys` | — | Implements the OTP 28+ `zstd` module backend. |
| Regular expressions | OTP-patched PCRE2 built from `ref/otp/erts/emulator/pcre` using `cc` | `pcre2` crate | Retains OTP's version and yielding behavior for long matches. |
| Crypto | OTP 29.1.1 `crypto.so` with OpenSSL 3 | Rewrite | Reuse through the NIF ABI. |
| Scheduler queues and utilities | `crossbeam-deque`, `crossbeam-utils`, `parking_lot` | Tokio, Rayon | Work stealing in the VM scheduler without adopting another runtime. |
| Epoch reclamation | `crossbeam-epoch` | `seize`, `haphazard` | Implements deferred reclamation corresponding to ERTS ThreadProgress; benchmark may justify replacement. |
| Atom/export tables | Append-only arena plus `papaya` | `dashmap` | Atoms are never deleted and indices stay stable; use a lock-free map. |
| Process table | `sharded-slab` | — | Matches generation-tagged pid slots; see ADR 0010. |
| I/O | `mio` (epoll/kqueue) and `rustix` syscalls | Tokio as the foundation | Reactor belongs in the scheduler; `io-uring` is deferred to stage 7. |
| Sockets | `socket2` | — | Supports `prim_socket` and the `inet_drv` protocol implementation. |
| Terminal | `rustix::termios` | `crossterm` | `prim_tty` needs low-level terminal control. |
| Time | `quanta` plus a custom timer wheel | `tokio::time` | Fast monotonic clock plus VM-owned timers. |
| NIF loading | `libloading` | — | Loads existing shared NIF binaries; see ADR 0014. |
| OS signals | `signal-hook` | — | Maps SIGTERM to `init:stop()` and SIGINT to the break menu. |
| VM logging | `tracing`, disabled for zero cost | `log` | Structured instrumentation with no disabled-path overhead. |
| CLI | Custom parser following `erlexec.c` | `clap` | Must match `erl` options such as `+S 4:4`, `-eval`, `-s`, and `-extra`. |
| JIT | `cranelift-codegen`, `cranelift-frontend`, `cranelift-jit` | LLVM, asmjit | Selected for the stage 7 JIT. |
| Test and microbenchmark tools | `proptest`, `insta`, `cargo-fuzz`, `divan` | — | Property tests, disassembly snapshots, fuzzing, and microbenchmarks. |
| Program fuzzing | `erlfuzz` (WhatsApp) | — | Stage 6 compatibility fuzzing. |
| Extension bridge | Optional `tokio` feature in `arinsal_ext/tokio` | — | Enables hyper/tonic/quinn integrations without making Tokio the VM runtime. |

## Consequences
OTP-specific behavior stays anchored to compatible implementations or ports, while the
scheduler and process heaps remain VM-owned. Several choices are stage-specific or
provisional, especially bignums, epoch reclamation, and I/O. Reconsider them only with
compatibility evidence, license review, or benchmarks.

## References
- `docs/roadmap.md` §3 — complete chosen/rejected library table.
- `docs/plan.md` §Architecture, §Memory model, §Acceleration techniques, and §NIF, BIF, ports, and runtime extensions.
- `ref/otp-29/erts/emulator/beam/utils.c`, `ref/otp-29/erts/emulator/beam/erl_map.c`, `ref/otp-29/erts/emulator/nifs/common/zlib_nif.c`, and `ref/otp-29/erts/emulator/pcre/` — OTP-sensitive hash, compression, and regex behavior.
- Related: [ADR 0010](0010-process-table.md), [ADR 0011](0011-epoch-reclamation.md), [ADR 0014](0014-nif-abi.md).
