# Arinsal documentation

Reference documentation for Arinsal, for users and contributors.

## Getting started

- [Installation](install.md)

## Releases

- [What Arinsal replaces](scope.md)
- [Versioning](versions.md)
- [Compatibility status](status.md)
- [29.1.1-4](releases/29.1.1-4.md)
- [29.1.1-3](releases/29.1.1-3.md)
- [29.1.1-2](releases/29.1.1-2.md)

## Benchmarks

- [Library function benchmarks](benchmarks/README.md) and their [results](benchmarks/results.md)

## Optimisations

Where Arinsal reaches the result of OTP with less work. Each page tells what OTP does and why, how Arinsal does it, what stays the same, what a user can notice, and what it brings.

### Maps, ETS and persistent_term

- [In-place map updates](runtime/maps-in-place-update.md): the map is reused when it is proved that nobody holds the old version; everybody else keeps seeing the old values
- [ETS lookups that do not wait for each other](runtime/ets-lock-free-reads.md): a version in each row shows that a lookup got a whole row; writers lock as in OTP
- [ETS lookups that collect first](runtime/ets-collect-first.md): a row that does not fit on the heap is copied once, after the collection it would cause
- [Short ETS rows](runtime/ets-flat-copy.md): a row whose values each fit in a word is copied as one block, and an `ordered_set` is searched without asking at each node for the type of the key
- [The hash and the comparison of a table key](runtime/table-key-hash.md): the hash values of OTP, computed in registers
- [Finding a key in a map](runtime/map-lookup.md): the maps of OTP, searched so that the processor has less to guess
- [Term comparison](runtime/term-comparison.md): `=:=` and the term order decided without a stack frame where no work stack is needed; the linear search of a small map by a loop for each shape of key
- [Building a large map](runtime/map-building.md): a counting sort by the top bits of the hash in place of a quicksort, and no sort at all for pairs that come from another map
- [Walking a large map](runtime/map-walks.md): the same batches of pairs, made by a loop that follows a pointer and writes each link once
- [Merging large maps word by word](runtime/map-merge.md): the merge of OTP, with loads that do not wait for the stores before them
- [Loops that have a version for arm64](runtime/arm-loops.md): lists of large maps, merges and removals on arm64, where the common loops gain little or lose
- [The empty map literal](runtime/empty-map-literal.md): one empty map per node, shared by everybody

### Processes and messages

- [Signals delivered by their sender](runtime/direct-signals.md): the sender handles a signal for a receiver that is idle; the order is that of the queue
- [Copying a message in one pass](runtime/one-pass-message-copy.md): the size is counted while the message is copied to the receiver's heap
- [Receiving and switching on one state word](runtime/process-locks.md): one atomic word tells whether there is a new signal, so none is missed
- [Waking a process next to its waker](runtime/wake-affinity.md): processes that wake each other in turn gather on one core, the rest spread as in OTP
- [Schedulers that sleep beside waiting work](runtime/sleeping-schedulers.md): a scheduler that goes to sleep can always be found and woken, also with `+sub true`
- [The scheduler that polls for I/O](runtime/polling-scheduler.md): two schedulers that exchange messages do not go to sleep between two of them
- [A look at an empty event queue on macOS](runtime/macos-event-queue.md): a question to the kernel that no longer puts the scheduler to sleep
- [Timers of `receive ... after`](runtime/receive-timers.md): a process uses its timer again; no timeout is early
- [Leaving a `receive` with an empty queue](runtime/receive-returns.md): calls and returns in balance for the processor
- [Calling a NIF](runtime/nif-call.md): the environment stays in place, and only what a NIF used is cleaned up

### Sockets and ports

- [A TCP send with a synchronous answer](runtime/inet-send.md): the result of the write is the return value; the protocol of OTP runs when the answer comes later or somebody traces
- [Immediate port calls](runtime/immediate-port-calls.md): direct and queued calls as in OTP, with less work around the driver
- [Inet port protocol](runtime/inet-port-protocol.md): the messages of OTP; an answer that comes at once goes straight into the caller's mailbox
- [The input event of an idle port](runtime/port-input-slot.md): the event is kept in the port when it has no other work, in the task queue otherwise

### Binaries, lists and text

- [Lists to binaries, binaries to lists, `lists:reverse` and moving lists](runtime/byte-list-building.md): adjacent cells in blocks of eight, one walk over iodata
- [Searching and subtracting lists](runtime/list-walks.md): the results of OTP; a cell is read only after the link that leads to it was checked
- [Searching a binary for a short pattern](runtime/binary-search.md): 32 positions at once
- [UTF-8 binaries to lists](runtime/utf8-to-list.md): check and build in one walk
- [Large integers to decimal text](runtime/integer-to-text.md): multiplication by a reciprocal, eight digits at once
- [Short binaries to integers](runtime/decode-unsigned.md): two loads that overlap
- [Finding an atom by its name](runtime/atom-lookup.md): an index beside the atom table that is read without a lock
- [The hash of a local external term](runtime/local-external-hash.md): finds damaged and foreign binaries with one multiplication per block

### Generated code

- [Tier-2 JIT](runtime/tier2-jit.md): hot loops compiled a second time with known types; the first code stays for everything unusual, and tracing works as in OTP
- [Changing code while it runs](runtime/code-changes.md): the schedulers stand still while a breakpoint, a NIF or an optimised loop is put into a function, as the processor manuals require
- [Slot pair moves in the x86 JIT](runtime/jit-slot-pair-moves.md): values that were just written are moved word by word
- [Appending to a binary in the JIT](runtime/binary-append.md): the steps of the runtime function in generated code
- [Calls to a module and function known at run time](runtime/dynamic-apply.md): each scheduler remembers the entry of a function; new code and traces take effect at once

### Schedulers and memory

- [Periodic duties of a scheduler](runtime/scheduler-duties.md): timers, balancing and housekeeping are looked at by work done
- [Giving memory back in batches](runtime/batched-aux-work.md): once per time slice, and at once when a scheduler is idle
- [Thread progress on demand](runtime/thread-progress.md): the proof that memory can be freed is made when somebody asks for it
- [Every order of a few threads](runtime/thread-orders.md): the parts without locks are run in all orders of two or three threads, with mistakes planted to show that they would be found
- [Mutexes](runtime/mutexes.md): one futex word, a short spin before sleeping
- [Thread-specific pointers](runtime/thread-local-words.md): one load instead of a library call
- [Globals on cache lines of their own](runtime/shared-globals.md): the speed of messages between schedulers no longer depends on the order in which the linker places the data
- [Freed blocks kept for the next allocation](runtime/block-cache.md): up to 16 KB of small blocks by exact size, free in all statistics
- [Large blocks reuse the same memory](runtime/segment-cache.md): free segments that lie side by side become one, so a large heap finds its pages again
- [Memory a node does not use](runtime/resident-memory.md): tables at full size whose pages take memory when they are used
- [Rare branches out of the way](runtime/cold-paths.md): the same code, laid out for the instruction cache; the loops of the match interpreter and of the term decoder, and match specifications that fail in OTP; how the packaged build uses a profile

## Contributing

- [Development setup and testing](contributing/testing.md)
