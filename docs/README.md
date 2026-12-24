# Arinsal documentation

Reference documentation for Arinsal, for users and contributors.

## Contents

- Getting started
  - [Installation](install.md)
- Releases
  - [What Arinsal replaces](scope.md)
  - [Versioning](versions.md)
  - [Compatibility status](status.md)
  - [29.1.1-2](releases/29.1.1-2.md)
- Benchmarks
  - [Library function benchmarks](benchmarks/README.md) and their [results](benchmarks/results.md)
- What the runtime does faster than OTP, and how. Each page tells what OTP does, what Arinsal does instead, what stays the same, and what it brings.
  - Maps, ETS and persistent_term
    - [In-place map updates](runtime/maps-in-place-update.md): a proof at load time that nobody sees the old map, and one word per process
    - [ETS lookups without the table lock](runtime/ets-lock-free-reads.md): row versions and deferred freeing
    - [Short ETS rows](runtime/ets-flat-copy.md): rows without pointers are copied as a block
    - [The hash and the comparison of a table key](runtime/table-key-hash.md): the state of the hash in registers, hash bits beside pointers
    - [Finding a key in a small map](runtime/map-lookup.md): four keys per turn
    - [Merging large maps word by word](runtime/map-merge.md): no loads that wait for stores
    - [The empty map literal](runtime/empty-map-literal.md): one empty map per node
  - Processes and messages
    - [Signals their sender acts on itself](runtime/direct-signals.md): no queue when the receiver only waits
    - [Copying a message in one pass](runtime/one-pass-message-copy.md): copy first, size afterwards
    - [Receiving and switching with fewer process locks](runtime/process-locks.md): one state word answers what locks were taken for
    - [Waking a process next to its waker](runtime/wake-affinity.md): the message stays in one core's cache
    - [Timers of `receive ... after`](runtime/receive-timers.md): timers stay in the wheel and are used again
    - [Leaving a `receive` with an empty queue](runtime/receive-returns.md): calls and returns in balance for the processor
  - Sockets and ports
    - [A TCP send as one operation](runtime/inet-send.md): no monitor, header and reply message
    - [Immediate port calls](runtime/immediate-port-calls.md): less work around the driver, data gathered in one walk
    - [Inet port protocol](runtime/inet-port-protocol.md): replies, references and buffers without allocation
    - [The input event of an idle port](runtime/port-input-slot.md): one word instead of a queued task
  - Binaries, lists and text
    - [Lists to binaries, `lists:reverse` and moving lists](runtime/byte-list-building.md): adjacent cells in blocks of eight, one walk over iodata
    - [Searching a binary for a short pattern](runtime/binary-search.md): 32 positions at once
    - [UTF-8 binaries to lists](runtime/utf8-to-list.md): check and build in one walk
    - [Large integers to decimal text](runtime/integer-to-text.md): multiplication by a reciprocal, eight digits at once
    - [Short binaries to integers](runtime/decode-unsigned.md): two loads that overlap
    - [Finding an atom by its name](runtime/atom-lookup.md): an index with open addressing, read without a lock
    - [The hash of a local external term](runtime/local-external-hash.md): one multiplication per block
  - Generated code
    - [Tier-2 JIT](runtime/tier2-jit.md): hot loops compiled again from SSA form, with types, registers and side exits
    - [Slot pair moves in the x86 JIT](runtime/jit-slot-pair-moves.md): word moves instead of loads that wait
    - [Appending to a binary in the JIT](runtime/binary-append.md): the common case without a runtime call
    - [Calls to a module and function known at run time](runtime/dynamic-apply.md): a cache per scheduler that never goes stale
  - Schedulers and memory
    - [Periodic duties of a scheduler](runtime/scheduler-duties.md): by work done, not by switches
    - [Giving memory back in batches](runtime/batched-aux-work.md): once per time slice
    - [Thread progress on demand](runtime/thread-progress.md): the shared clock moves only when somebody waits
    - [Mutexes](runtime/mutexes.md): one futex word, a short spin before sleeping
    - [Thread-specific pointers](runtime/thread-local-words.md): one load instead of a library call
    - [Freed blocks kept for the next allocation](runtime/block-cache.md): free lists by exact size
    - [Memory a node does not use](runtime/resident-memory.md): pages only for what is stored, idle ones given back
    - [Rare branches out of the way](runtime/cold-paths.md): code laid out for the instruction cache, build with a profile
- Contributing
  - [Development setup and testing](contributing/testing.md)
