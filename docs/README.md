# Arinsal documentation

Reference documentation for Arinsal, for users and contributors.

## Contents

- Getting started
  - [Installation](install.md)
- Releases
  - [What Arinsal replaces](scope.md)
  - [Versioning](versions.md)
  - [Compatibility status](status.md)
- Benchmarks
  - [Library function benchmarks](benchmarks/README.md)
- Runtime optimisations beyond OTP
  - [In-place map updates](runtime/maps-in-place-update.md)
  - [The empty map literal](runtime/empty-map-literal.md)
  - [Tier-2 JIT](runtime/tier2-jit.md)
  - [Flat copy-out for ETS rows](runtime/ets-flat-copy.md)
  - [ETS lookups without the table lock](runtime/ets-lock-free-reads.md)
  - [Inet port protocol](runtime/inet-port-protocol.md)
  - [Building binaries from byte lists](runtime/byte-list-building.md)
  - [Slot pair moves in the x86 JIT](runtime/jit-slot-pair-moves.md)
  - [Appending to a binary in the JIT](runtime/binary-append.md)
  - [Finding a key in a small map](runtime/map-lookup.md)
  - [Merging large maps word by word](runtime/map-merge.md)
  - [Finding an atom by its name](runtime/atom-lookup.md)
  - [Large integers to decimal text](runtime/integer-to-text.md)
  - [Short binaries to integers](runtime/decode-unsigned.md)
  - [UTF-8 binaries to lists](runtime/utf8-to-list.md)
  - [Searching a binary for a short pattern](runtime/binary-search.md)
  - [Waking a process next to its waker](runtime/wake-affinity.md)
  - [Signals their sender acts on itself](runtime/direct-signals.md)
  - [The input event of an idle port](runtime/port-input-slot.md)
  - [Immediate port calls](runtime/immediate-port-calls.md)
  - [A TCP send as one operation](runtime/inet-send.md)
  - [The hash of a local external term](runtime/local-external-hash.md)
  - [The hash and the comparison of a table key](runtime/table-key-hash.md)
  - [Calls to a module and function known at run time](runtime/dynamic-apply.md)
  - [Thread-specific pointers](runtime/thread-local-words.md)
  - [Mutexes](runtime/mutexes.md)
  - [Timers of `receive ... after`](runtime/receive-timers.md)
  - [Leaving a `receive` with an empty queue](runtime/receive-returns.md)
  - [Thread progress on demand](runtime/thread-progress.md)
  - [Giving memory back in batches](runtime/batched-aux-work.md)
  - [Periodic duties of a scheduler](runtime/scheduler-duties.md)
  - [Receiving and switching with fewer process locks](runtime/process-locks.md)
  - [Copying a message in one pass](runtime/one-pass-message-copy.md)
  - [Freed blocks kept for the next allocation](runtime/block-cache.md)
  - [Rare branches out of the way](runtime/cold-paths.md)
  - [Memory a node does not use](runtime/resident-memory.md)
- Contributing
  - [Development setup and testing](contributing/testing.md)
