# Security policy

## Reporting a vulnerability

Please report vulnerabilities privately through GitHub: open the **Security**
tab of [arinsal-io/arinsal](https://github.com/arinsal-io/arinsal) and choose
**Report a vulnerability** (private vulnerability reporting / security
advisories). Do not open a public issue for a vulnerability.

Include the Arinsal version (`arinsal --version`), the platform, and a minimal
reproduction if you have one. Reports about memory safety (crashes, corrupted
terms, out-of-bounds access) in the runtime are in scope, as are bugs in the
bundled NIFs and drivers.

## Supported versions

Only the latest release receives security fixes. See
[Versioning](docs/versions.md) for how releases are numbered.

## About `unsafe`

Arinsal is written in Rust, but it is a language runtime, and a large part of
it uses `unsafe`. As of 2026-12-06 the source-level inventory
(`tools/unsafe_census/census.py`) counts 4408 `unsafe` sites in `crates/`
(blocks, functions, impls, extern declarations and attributes). Most of them
are raw access to term and heap words.

A runtime of this kind needs `unsafe` because:

- **Heap words and garbage collection.** Erlang terms are tagged machine
  words in process heaps. The collector moves them, and the runtime reads and
  writes them through raw pointers.
- **The JIT.** The JIT emits machine code into executable memory and calls it,
  which cannot be expressed in safe Rust.
- **The NIF and driver C ABI.** Loading and calling native libraries compiled
  against the Erlang NIF and driver interfaces crosses a C boundary.
- **Lock-free scheduler structures.** Run queues, signal queues and
  thread-progress tracking use atomic, lock-free data shared between threads.
- **Operating system calls.** Sockets, files, polling, signals and memory
  mapping go through libc.

The count is a ceiling that must not grow without review: the census check
fails when a crate exceeds its recorded maximum. It counts sites, not bugs;
treat it as a measure of the surface that needs auditing.
