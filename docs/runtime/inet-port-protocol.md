# Inet port protocol

Arinsal runs OTP's shipped `prim_inet`, `inet`, and `gen_tcp` BEAM modules. Four runtime changes reduce the cost of the same inet port protocol. The driver accepts the same iodata and caller tag bytes. It returns the same terms, preserves mailbox order, and reports the same port trace events.

## Immediate driver replies

OTP 29.1.1 validates and sizes the driver's term specification in `io.c:driver_deliver_term`. It builds the term on the receiver's young heap under MAIN when possible, or in a heap fragment. `erl_message.c:erts_queue_message` publishes the message to the outer signal queue. A later `erl_proc_sig_queue.c:erts_proc_sig_fetch__` moves messages into the private queue when no intervening signal or receive trace requires the middle queue.

Arinsal validates the specification once in `port/io/drv_term.rs:deliver_term`. The current inet port can use the private queue when its recipient is the executing process. `erl_message/raw.rs:deliver_immediate_inet` takes MAIN and MSGQ, verifies that no older signals can be overtaken, and builds through the existing on-heap factory. It appends the same message node and fields to the private queue. An off-heap receiver, pending signals, buffered senders, receive or port send tracing, a long-queue monitor, heap pressure, or another executor uses ordinary driver delivery. The port BIF still processes signals before it returns.

`inet_caller_tags_traces_and_mailbox_order_match_erts` checks both process mailbox modes, existing messages, linked exits, monitor DOWNs, selective receive, heap pressure, and process and port tracing. `inet_stack_io_and_scheduled_reply_match_erts` uses an asynchronous command on a parallel port. `inet_delayed_replies_keep_the_caller_tag` also exercises output and timer callbacks.

## Caller references

OTP's `external.c:term_to_binary_2` encodes the caller tag. `inet_drv.c:init_caller_iov` copies it into storage owned by the driver descriptor. `inet_reply_finish` passes the bytes to the driver's `ERL_DRV_EXT2TERM` operation, which validates the external term and decodes it into a reply.

Arinsal's `natives/external.rs:term_to_binary_2` specializes the canonical `[local]` encoding of an ordinary reference. `inet_drv.rs:init_caller_iov` validates the complete header, local hash, and reference form before keeping its three numbers inline. The descriptor owns the numbers for the lifetime of a queued send. `send_inet_reply` builds an ordinary reference from them in the same reply factory used for message delivery. Generic tags use the driver's owned ETF and regular decoder. Async receive, accept, and connect retain their distinct inet operation IDs.

`inet_delayed_replies_keep_the_caller_tag` stops fd selection to keep a command queued, changes a socket option, resumes output, and matches the reply against the original monitor reference. It checks timeout and close notifications. `inet_caller_tags_traces_and_mailbox_order_match_erts` checks generic terms, creator PID words in aliases, magic-reference ownership, and the original encoded command visible to tracing.

## Port monitors

OTP's `erl_monitor_link.c:erts_monitor_create` allocates the paired monitor halves as one reference-counted object. The process owns the origin tree under MAIN and the port owns the target list under its lock. `io.c:port_demonitor` removes the target under the port lock and releases both ownership counts together when both halves are present.

Arinsal uses the same ownership and list/tree updates. `monitor_link/raw.rs:create_monitor` uses a 64-block scheduler-preferred pool for short untagged port monitors, then the monitor allocator when the pool has no block. `destroy_monitor` returns a pooled block to its owning scheduler through the existing cross-scheduler free list. `port/io/drv_sig/exit.rs:port_demonitor` performs the paired release during immediate and scheduled execution.

`inet_port_monitor_pool_survives_cross_scheduler_release` keeps more monitors live on one scheduler than fit in the pool, removes monitors from a second scheduler, and checks the port DOWNs when their owner exits. `inet_caller_tags_traces_and_mailbox_order_match_erts` also checks an explicit port close while monitored.

## Call buffers

OTP's `io.c:erts_port_output` scans iodata and makes a driver binary for copied bytes. `erts_port_control` pins aligned bitstrings and uses temporary storage for immediate iodata. `try_imm_drv_call` acquires the port lock and releases caller MAIN before the callback. `finalize_imm_drv_call` runs the epilogue and reacquires MAIN.

Arinsal preserves that call sequence. `drv/port_task/raw.rs:OutputvBuf` can store one completely copied TCP segment of up to 128 bytes on the call stack. Tracing or scheduling materializes an owned driver binary before the vector escapes. A driver queue copies an unowned segment before retaining it. `port/io/drv_sig/control/raw.rs:ControlData::get` uses 64 stack bytes for short immediate iodata. Larger and scheduled controls take the existing owned-storage path, and aligned binaries keep their existing pinning behavior.

`inet_stack_io_and_scheduled_reply_match_erts` sends control and command iodata over the stack limits and verifies queued bytes after the sending process exits. `inet_delayed_replies_keep_the_caller_tag` checks a small copied segment that the driver retains in its output queue. `inet_caller_tags_traces_and_mailbox_order_match_erts` checks `erlang:trace(Port, true, [send, 'receive', ports])` and the traced command bytes.

## Measured gains

A loopback `gen_tcp:send/2` + `gen_tcp:recv/2` pair of 64 bytes costs 9,369 user instructions, down from 20,023 before these changes and 18,805 on OTP 29.1.1. Its median time dropped from 5,484 ns to 4,488 ns.

Three rotated runs of 160,000 loopback pairs used 64-byte payloads and one normal scheduler. Each cell gives median user and kernel instructions per pair after subtracting the empty loop.

| Receive mode | OTP 29.1.1 user / kernel | Before user / kernel | Arinsal with these changes user / kernel |
|---|---:|---:|---:|
| Passive | 18,605.30 / 42,819.40 | 19,208.60 / 42,763.46 | 9,447.69 / 42,611.87 |
| Active once | 18,327.93 / 68,420.56 | 18,938.91 / 68,739.07 | 13,415.58 / 68,279.87 |
| Active true | 18,817.36 / 47,027.63 | 19,147.06 / 47,182.24 | 12,506.15 / 47,148.85 |

Measured one at a time on the passive pair, the mechanisms save about 5,800 user instructions (private queue
delivery), 2,300 (inline caller references), 1,500 (call buffers) and 200 (pooled monitors). Their effects overlap.

On Supavisor (PostgreSQL pooler, 64 clients, transaction mode) total instructions per transaction fell from
249.7k to 241.0k (OTP 29.1.1: 248.3k).
