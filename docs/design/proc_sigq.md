# `c_p->sig_qs`: the private signal queues at fixed offsets

Ledger: PROC-NATIVE-1 (last part). Reference: OTP-29.1.1 `erl_message.h` (`ErtsSignalPrivQueues`,
`ErtsMessage`), `erl_proc_sig_queue.c` (`erts_proc_sig_receive_helper`), `erl_proc_sig_queue.h`
(`erts_msgq_recv_marker_insert`), `jit/arm/instr_msg.cpp` (`emit_i_loop_rec_shared`).

## erts

`struct process` embeds `ErtsSignalPrivQueues sig_qs` (`first`, `last`, `save`, `mq_len`, `cont`,
`cont_last`, `nmsigs`, `mlenoffs`, `recv_mrk_blk`, `flags`). The JIT compiles in
`offsetof(Process, sig_qs.save)` and `offsetof(ErtsMessage, m[0])`: `i_loop_rec_shared` sets
`F_DELAY_GC`, loads `*c_p->sig_qs.save`, and only when it is NULL calls
`erts_proc_sig_receive_helper(c_p, FCALLS, 0, &TMP_MEM2q, &TMP_MEM3q)`, which fetches and handles
signals in place and returns the reductions it used. `recv_marker_reserve` calls
`erts_msgq_recv_marker_insert`, which fetches the outer queue itself.

## Arinsal

| erts | Arinsal | offset const (`arinsal_vm`) |
|---|---|---|
| `sig_qs.first` | `Process.inbox.entries.first` (`#[repr(C)] MessageQueue` / `MessageQueueList`) | `PROCESS_SIGQ_FIRST_OFFSET` |
| `sig_qs.last` | `...entries.last` | `PROCESS_SIGQ_LAST_OFFSET` |
| `sig_qs.save` | `...entries.save` | `PROCESS_SIGQ_SAVE_OFFSET` |
| `sig_qs.mq_len` | `...entries.len` | `PROCESS_SIGQ_MQ_LEN_OFFSET` |
| `sig_qs.cont` | `Process.sig_cont.first` (`#[repr(C)] SignalQueue`) | `PROCESS_SIGQ_CONT_OFFSET` |
| `offsetof(ErtsMessage, m[0])` | term of `Payload::Message` in `SignalNode<Event<Message>>` | `ERTS_MESSAGE_TERM_OFFSET` |

The arm `i_loop_rec_shared` fragment is built from these constants (`receive_frag::MsgOffsets`) and
has erts' shape; `arinsal_beamasm_receive_helper` is `erts_proc_sig_receive_helper` and reaches the
scheduler data through `c_p` (`with_sched_data`). `recv_marker_reserve` fetches in place. The
former `InlinePeek` option and the `LOOP_REC_FETCH` / `RECV_MARKER_FETCH` exits are gone.

Remaining differences: `cont_last` is a node pointer (`SignalQueue.last`), `nmsigs`/`mlenoffs` are
counts, `recv_mrk_blk` lives in `ProcessCold`, `sig_qs.flags` is `MessageQueue.flags` (u8); the
distributed-message decode check of `i_loop_rec_shared` has no counterpart (external messages are
decoded before they reach the message queue).
