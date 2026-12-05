# One process state word (`p->state`)

Ledger: PROC-NATIVE-1 (first part). Reference: OTP-29.1.1 `erts/emulator/beam/erl_process.h`
(ERTS_PSFLG_*), `erl_process.c`, `erl_proc_sig_queue.c`, `erl_bif_info.c`, `erl_message.c`.

## erts

`Process.state` is one `erts_atomic32_t`. Bits 0-5 hold three two-bit priorities
(`ACT_PRIO` 0-1, `USR_PRIO` 2-3, `PRQ_PRIO` 4-5); `ERTS_PSFLG_BIT(n)` is `1 << (6 + n)`:

| n  | flag             | n  | flag              |
|----|------------------|----|-------------------|
| 0-3| IN_PRQ_MAX/HIGH/NORMAL/LOW | 13 | NMSG_SIG_IN_Q |
| 4  | FREE             | 14 | ACTIVE_SYS        |
| 5  | EXITING          | 15 | RUNNING_SYS       |
| 6  | MSG_SIG_IN_Q     | 16 | PROXY             |
| 7  | ACTIVE           | 17 | DELAYED_SYS       |
| 8  | IN_RUNQ          | 18 | OFF_HEAP_MSGQ     |
| 9  | RUNNING          | 19 | SIG_Q             |
| 10 | SUSPENDED        | 20 | DIRTY_CPU_PROC    |
| 11 | GC               | 21 | DIRTY_IO_PROC     |
| 12 | SYS_TASKS        | 22 | DIRTY_ACTIVE_SYS  |
|    |                  | 23 | DIRTY_RUNNING     |
|    |                  | 24 | DIRTY_RUNNING_SYS |

Every change is a cmpxchg loop or an atomic bor/band on the word; `xstate` (a second
`erts_atomic32_t`) holds `ERTS_PXSFLG_IN_*_PRQ_*`, `MAYBE_SELF_SIGS`, the code-permission
handover bits and `PXSFLG_GC`.

## Transition map

"Before" is the tree at `cf7f1d03`; "after" is this change. Arinsal's word is
`Incoming.state` (crates/sched/src/mailbox.rs), reached as `ProcShared.input.state()`,
`RunCtx::proc_state()`, `SignalProbe::proc_state()` and `Scheduler::with_proc_state(pid, f)`.

### Priorities

| erts | before | after |
|---|---|---|
| `erl_create_process` (erl_process.c:12511): `USR_PRIO = ACT_PRIO = so->priority` | `ProcShared.user_priority: AtomicU8` | `Incoming::with_state(psflg::initial(prio))` at process creation (lib.rs `ProcessTable` alloc closure) |
| `ERTS_PSFLGS_GET_ACT_PRIO` | `min(user_priority, sys_priority)` computed on each read | `ProcShared::priority()` = `psflg::act_prio(state)` |
| `ERTS_PSFLGS_GET_USR_PRIO` | `user_priority.load` (8 sites) | `ProcShared::user_priority()` = `psflg::usr_prio(state)` |
| `erts_set_process_priority` (erl_process.c:9456): cmpxchg USR_PRIO and ACT_PRIO, ACT stays elevated by the sys task qmask | `SignalProbe::set_user_priority` stored `user_priority` | `ProcShared::set_user_priority`: cmpxchg loop on the word, ACT = min(new usr, qmask prio) while `SYS_TASKS` |
| `active_sys_enqueue` (erl_process.c:7028): cmpxchg `|= enable_flags (SYS_TASKS) | ACTIVE_SYS`, elevate ACT_PRIO; `sys_task_qs->qmask |= 1 << prio` | `sys_priority.fetch_min` + `active_sys: AtomicBool` | `ProcShared::elevate_sys_task_prio(prio, enable_flags)`: qmask (`sys_priority`) then cmpxchg loop on the word; `deliver_sys_task` passes 0, `RunCtx::set_active_sys` passes `ACTIVE_SYS` |
| `fetch_sys_task` `update_state` (erl_process.c:10712-10776): qmask empty → clear `SYS_TASKS`, ACT = min(USR, remaining qmask) | `sys_priority.store(NO_SYS_PRIORITY)` | `ProcShared::reset_sys_task_prio`: clears qmask, cmpxchg loop recomputing ACT and `SYS_TASKS` (a task queued meanwhile keeps both) |
| `erts_schedule` reads `SYS_TASKS` to run sys tasks (`RUNNING_SYS`) | `sys_priority != NO_SYS_PRIORITY` (2 sites) | `state & SYS_TASKS` |
| `ERTS_PSFLG_ACTIVE_SYS` consumed in `schedule_out_process` | `active_sys: AtomicBool` load + store | load of the word, `fetch_and(!ACTIVE_SYS)` only when set (`schedule_out`) |

### Exit / suspend / message queue mode

| erts | before | after |
|---|---|---|
| `set_self_exiting` (erl_process.c:13485): `change_proc_schedule_state(.., clear SUSPENDED|DIRTY_WORK, set EXITING|ACTIVE)` | `proc_flags::publish(exit_flags, EXITING)`, bit 15 of `exit_flags` | `ctx.proc_state().fetch_or(psflg::EXITING)` (signals.rs exit path; the process runs, so ACTIVE is set) |
| readers of `ERTS_PSFLG_EXITING`: `is_process_alive_1`, `erts_whereis_name`, `enif_is_process_alive`, receive-timeout schedule-in, `erts_process_state2status`, `setnode/2` | `exit_flags & proc_flags::EXITING` (+ a second load of the signal bits in `is_quiet*`) | `state & psflg::EXITING`; `is_quiet*` is now one load of `EXITING | SIG_Q | SIG_IN_Q` as `ERTS_PROC_HAS_INCOMING_SIGNALS` |
| `suspend_process`/`resume_process` (erl_process.c:7235/7306): `ERTS_PSFLG_SUSPENDED` | bit 13 of `exit_flags` | `psflg::SUSPENDED` in the word (suspend.rs `mirror_bit`, `ctx_suspended`, `suspended_bit`, `sync_reply`; proc.rs busy tests) |
| `erl_create_process` / `erts_change_message_queue_management`: `ERTS_PSFLG_OFF_HEAP_MSGQ`; `erts_alloc_message_heap_state` reads it | bit 28 of `exit_flags` | `psflg::OFF_HEAP_MSGQ` in the word (erl_process.rs spawn, receive.rs `set_off_heap_msgq`, lib.rs `receiver_off_heap_msgq`) |

### Already in the word before this change (unchanged)

| erts | Arinsal |
|---|---|
| `check_enqueue_in_prio_queue` (6569): IN_PRQ_*, IN_RUNQ, PRQ_PRIO | `check_enqueue` (lib.rs) |
| `change_proc_schedule_state` (6899) / `schedule_process` (7006): set ACTIVE + enqueue | `RunStateWord::wake`, `schedule_unscheduled`, `queue_new` |
| `schedule_out_process` (6695): clear RUNNING, re-enqueue / dirty enqueue | `RunStateWord::store_from_running`, `yield_running`, `yield_running_dirty` |
| `erts_schedule` dequeue (9990-10100): `psflg_band_mask`, set RUNNING / DIRTY_RUNNING_SYS | `RunStateWord::claim`, `claim_dirty`, `claim_masked` |
| `active_sys_enqueue` higher-priority proxy | `RunStateWord::enqueue_higher` |
| `fin_dirty_enq_s_change` (6532), `clear_proc_dirty_queue_bit` (4288) | `ProcShared::fin_dirty_enq_s_change`, `clear_dirty_queue_bit` (xstate) |
| `enqueue_signals` / `erts_proc_sig_fetch__` / `handle_incoming`: MSG_SIG_IN_Q, NMSG_SIG_IN_Q, SIG_Q | `Incoming` enqueue paths, `Incoming::set_sig_q` |
| `erts_schedule_dirty_sys_execution`: DIRTY_ACTIVE_SYS; dirty NIF/BIF: DIRTY_CPU/IO_PROC, DIRTY_RUNNING | `RunCtx::set_dirty_active_sys`, `schedule_out` dirty branch, dirty run loop |

## Still outside the word (remaining deviations)

1. **`ProcShared.active: AtomicBool`** (read by `process_info(_, status)` asked by another
   process). Root cause: a signal to a waiting Arinsal process sets `ACTIVE` (`RunStateWord::wake`),
   where erts sets `ACTIVE_SYS` and runs the process with `RUNNING_SYS` until signal handling
   produces work (`erts_proc_notify_new_sig` → `erts_proc_sys_schedule`). The status reader
   in erl_bif_info.c (ERTS_PI_IX_STATUS) relies on `ACTIVE` being clear for such a run. Porting
   `erts_proc_sys_schedule` / the `RUNNING_SYS` scheduling path removes `active`; then
   `remote_status` becomes `erts_process_state2status(state)` exactly.
2. **`ProcShared.sys_priority: AtomicU8`** is erts' `p->sys_task_qs->qmask` reduced to its lowest
   bit; erts keeps the qmask with the queues under `ERTS_PROC_LOCK_STATUS`. Arinsal's system
   task queues live in the VM (`cold.sys_tasks`), so the mask is kept here. Next step: move
   the queues (`ErtsProcSysTaskQs`) into the process and take the mask from them.
3. **`ProcShared.exit_flags`** still holds the Arinsal-only cleanup bits 0-11 with "done" bits
   16-27 (`proc_flags::publish/finished/resources_to_clean`), plus `HIBERNATED` and
   `DISTRIBUTION`. `F_HIBERNATED` and `F_DISTRIBUTION` are `c_p->flags` bits in erts, not state
   bits (`NativeAbi.flags` is Arinsal's `c_p->flags`, but other processes cannot read it while
   the task cell is held). The cleanup bits stand in for erts' NULL tests in
   `erts_continue_exit_process` (`p->bif_timers`, `F_USING_DB`, `p->common.u.alive.reg`, trace
   flags, ...) driven by the `ERTS_CONTINUE_EXIT_*` phases in `c_p->u.terminate`; the "done"
   half exists because Arinsal registrations happen in global tables without the target's
   locks. Porting the exit state machine with the process-owned resources removes the word.
4. **`exit_resume: AtomicBool`**: erts resumes an exiting process with `erts_resume` (clears
   SUSPENDED, `ACTIVE` re-enqueue). Arinsal's exit waiter sets this flag instead.
5. **`xstate`** is already a separate word as in erts; `ERTS_PXSFLG_MAYBE_SELF_SIGS`,
   the code-permission handover bits and `PXSFLG_GC` are not used yet.
6. **Bits never set**: `GC` (erts sets it around `erts_garbage_collect` for the status
   `garbage_collecting`), `RUNNING_SYS` (see 1), `PROXY` (Arinsal's proxies are `Enqueue::Proxy`
   entries, not proxy process structs), `DELAYED_SYS` (delayed GC tasks while GC is disabled).
   The constants are defined at their erts values.

## Location: c_p-addressable

erts generated code reads `c_p->state` at `offsetof(Process, state)` (x86 `garbage_collect`,
`process_main`, `do_schedule` test `ERTS_PSFLG_EXITING`). In Arinsal `c_p` is the VM `Process`
(`crates/vm/src/proc_create.rs`, `#[repr(C)]`, `heap` first, whose `#[repr(C)]` prefix is
`NativeAbi`). That task lives in the sched process struct, which now has the erts shape:

```
sched::Process<T>      #[repr(C)]                         (proc_ref.rs ProcessBlock.process)
  cell: ProcLock<TaskCell<T>>   #[repr(C)] { data: UnsafeCell<TaskCell<T>>, raw: RawMutex }
          TaskCell<T>           #[repr(C)] { task: MaybeUninit<T>, initialized }
            T = vm::Process     #[repr(C)] { heap: ProcessHeap { abi: NativeAbi, .. }, x, .. }
  shared: ProcShared            { .., input: Incoming { .., state: AtomicU32, .. }, .. }
```

So `c_p == &sched::Process<T> == &vm::Process == &NativeAbi`, and the state word is at the
constant `arinsal_sched::process_state_offset::<T>()` from `c_p`
(`vm::PROCESS_STATE_OFFSET`). The task is in an `UnsafeCell` guarded by the process main
lock (`ProcLock`, erts' `p->lock` embedded in `Process`), and the state word is outside that
cell: the running thread's `&mut T` never covers the word that other threads update with
atomics, so the layout is sound in Rust and matches erts' one-struct ownership. The
`parking_lot::Mutex<TaskCell<T>>` it replaces did not guarantee where its data sits, so no
offset from the task to the state word was constant.

Why the layout lives in sched and the offset reaches beamasm through the VM: erts' `Process`
owns both the register prefix and the state word; in Arinsal the struct that owns both is the
sched process block (sched depends on term for `NativeAbi`, the VM on sched). beamasm depends
only on term and already takes runtime process offsets from the VM
(`LightGcOffsets` in `beamasm_integration.rs`); the state offset is a `const` the VM computes from
`sched::process_state_offset::<vm::Process>()` and hands over the same way, so beamasm does not
depend on sched.

## Round 3: `c_p->flags`

erts keeps the per-process `F_*` bits (erl_process.h:1630-1656) in `Uint32 flags` of
`struct process`, changed only by the thread that holds the process main lock (the process
itself, or a signal handler / `setnode` with the lock). Arinsal now has the same single word:
`NativeAbi.flags: u32` at offset `0x60` from `c_p` (`vm::PROCESS_FLAGS_OFFSET`,
`ProcessHeap::FLAGS_OFFSET`), with all `F_*` constants at their erts values in
`arinsal_term::pflags`. Replaced storage:

| was | now |
|---|---|
| `ProcessHeap.gc_enabled` / `force_gc` bytes | `F_DISABLE_GC` / `F_FORCE_GC` |
| `ProcessHeap.heap_grow`, `minor_since_major = fullsweep_after` as request | `F_HEAP_GROW`, `F_NEED_FULLSWEEP` |
| `vm::Process.delay_gc` (+ arm byte store at a hook-supplied offset) | `F_DELAY_GC` (arm `i_loop_rec_shared`: `ldr w; orr; str w` at `PROCESS_FLAGS_OFFSET`, see proc_sigq.md) |
| `vm::Process.trap_exit` | `F_TRAP_EXIT` |
| `vm::Process.hibernated` | `F_HIBERNATED` |
| `SliceWork.hibernate_sched` + sched `proc_flags::HIBERNATED` (cross-thread mirror) | `F_HIBERNATE_SCHED` |
| sched `proc_flags::DISTRIBUTION` | `F_DISTRIBUTION` (setnode writes it under net_kernel's main lock) |
| `ProcFlags.async_dist` (string-keyed table) | `F_ASYNC_DIST` |
| global `ETS_SUPER_USERS` set | `F_ETS_SUPER_USER` |

The light-BIF GC-desired test (`emit_gc_desired_test`) reads the word with `ldr w` and tests
`F_FORCE_GC | F_DISABLE_GC` with one `tst`, as erts' arm `emit_gc_test`.

Still elsewhere (not part of this round): `F_USING_DB` / `F_USING_DDLL` live in the sched
`proc_flags` exit word with the other resource bits (an Arinsal-only "exit must clean" word);
`F_INSLPQUEUE`/`F_TIMO` are the receive-timer state; `F_ABANDONED_HEAP_USE` is implied by the
stored `used` of the abandoned heap; `F_DIRTY_*` are `cold.dirty_gc` / dirty sys tasks;
`F_FRAGMENTED_SEND`, `F_HAVE_BLCKD_(N)MSCHED`, `F_SCHDLR_ONLN_WAITQ`, `F_DELAYED_DEL_PROC`,
`F_DIRTY_CHECK_CLA`, `F_DBG_FORCED_TRAP` have their own state. Moving each into the word is a
follow-up per mechanism (`docs/design/proc_mbuf_list.md` covers `mbuf`).
