# Copying a message in one pass

A message is copied from the sender's heap to the receiver's. OTP 29.1.1 walks the term twice: first to find its size, then to copy it into a block of that size.

When the receiver is not running, the sender can use the free part of the receiver's heap. Then the size need not be known beforehand. Arinsal copies the term there directly and moves the heap top past what it wrote.

## When it applies

- The receiver keeps its messages on its heap and its heap can be used by the sender: the same test as in OTP.
- The message consists of tuples, lists, maps with up to 32 keys, numbers, atoms, local pids and ports, and ordinary references.
- It fits in the free words of the heap, takes no more than 256 words, and no more than 64 of its parts wait to be copied at one time.
- The message carries no sequential trace token.

Otherwise the message is sized and then copied, to the heap or to a separate fragment. This is the usual case for messages to a running process and for messages with binaries, funs or large maps. The words a given up first pass has written lie above the heap top and mean nothing.

The limit of 256 words bounds what a pass that is given up can cost.

## What stays the same

The received term, the literals that are shared instead of copied, the order of messages, the reductions a send costs (they depend on the size, which the copy counts), garbage collection, and trace messages. The parts of a message may lie in a different order on the heap, which no function shows.

## Measured effect

Ryzen 7 9700X (Zen 5), "Before" and "After" differ only in this change. The runs were interleaved, medians are given. The machine was shared with other work, so the instruction counts are more reliable than the cycles.

| Workload, one scheduler | Unit | Before | After |
|---|---|---:|---:|
| ping with a list of 100 integers | cycles | 4,865 | 3,769 |
| `gen_server:call/2` | cycles | 2,677 | 2,486 |
| ping with a small tuple | cycles | 1,458 | 1,416 |

The unfavourable case is a message whose last part needs the size, for example a list of 100 integers that ends in a binary. Its first pass is wasted, and a round trip takes 0 to 6 % longer.

Tests: `copies*`, `random_terms`, `reductions`, `hibernated` and `traced` in `crates/vm/tests/process/process_hop_differential.rs` against OTP 29.1.1.
