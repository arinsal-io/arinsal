# Copying a message in one pass

A message is copied from the sender's heap to the receiver's, so that the two share nothing that can change or be collected. OTP 29.1.1 walks the term twice: first to find its size, because the block for the copy has to be allocated, then to copy it.

When the receiver is not running, the sender may use the free part of the receiver's heap. OTP does this as well. That memory is there already, so the size need not be known beforehand: Arinsal copies the term to the heap top and counts the words on the way. Then it moves the heap top past the copy.

## What stays the same

The received term, the literals that are shared instead of copied, the order of messages, the reductions a send costs (they depend on the size, which the copy counts), garbage collection, and trace messages. The parts of a message may lie in a different order on the heap, which no function shows.

## When it applies

- The receiver keeps its messages on its heap and its heap can be used by the sender: the same test as in OTP.
- The message consists of tuples, lists, maps with up to 32 keys, numbers, atoms, local pids and ports, and ordinary references.
- It fits in the free words of the heap, takes no more than 256 words, and no more than 64 of its parts wait to be copied at one time.
- The message carries no sequential trace token.

Otherwise the message is sized and then copied, to the heap or to a separate fragment. This is the usual case for messages to a running process and for messages with binaries, funs or large maps.

If a pass finds out on the way that the message is not of this kind, it stops. The heap top has not moved, so what it wrote lies in free memory, and nothing else has changed. The limit of 256 words bounds what such a pass can cost.

## Measured effect

Ryzen 7 9700X (Zen 5), "Before" and "After" differ only in this change. The runs were interleaved, medians are given. The machine was shared with other work, so the instruction counts are more reliable than the cycles.

| Workload, one scheduler | Unit | Before | After |
|---|---|---:|---:|
| ping with a list of 100 integers | cycles | 4,865 | 3,769 |
| `gen_server:call/2` | cycles | 2,677 | 2,486 |
| ping with a small tuple | cycles | 1,458 | 1,416 |

The unfavourable case is a message whose last part needs the size, for example a list of 100 integers that ends in a binary. Its first pass is wasted, and a round trip takes 0 to 6 % longer.

## The sizes of a process with waiting messages

`process_info(Pid, garbage_collection_info)` and the trace events of garbage collections report `mbuf_size`. With an on-heap message queue this includes the data of messages that still wait in blocks of their own, so the queue has to be walked. OTP walks it twice, to size the answer and to build it. The caller holds the lock of the process and takes no message in between, so the sum is the same both times. Arinsal walks the queue once. The answer is the same.

Per call for another process, one scheduler, user mode:

| Messages in the queue | Instructions: OTP 29.1.1 | Arinsal | Cycles: OTP 29.1.1 | Arinsal |
|---:|---:|---:|---:|---:|
| 0 | 5,924 | 2,134 | 1,217 | 369 |
| 10 | 6,144 | 2,268 | 1,254 | 385 |
| 10,000 | 405,002 | 261,476 | 120,347 | 61,217 |

Tests: `crates/vm/tests/gc/gc_info_msgq_differential.rs`.

Tests of the copy: `copies*`, `random_terms`, `reductions`, `hibernated` and `traced` in `crates/vm/tests/process/process_hop_differential.rs` against OTP 29.1.1.
