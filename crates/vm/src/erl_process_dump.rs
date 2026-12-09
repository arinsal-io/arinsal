// Port of erts/emulator/beam/erl_process_dump.c (erts_process_memory), OTP-29.1.1.
//! The memory a process occupies, as `process_info(P, memory)` and the process dump report it.

/// `erts_process_memory(p, include_sigs_in_transit)`: bytes of the process structure, its
/// links and monitors (unless it is exiting), its heaps, its message queue, a grown `arg_reg`,
/// its PSD, its saved calls buffer and its dictionary. Without `include_sigs_in_transit` only
/// the inner queue is counted: `process_info(P, memory)` has `ERTS_PI_FLAG_NEED_MSGQ`, which
/// moves the middle queue there first. With it (break.c print_process_info) the outer queue is
/// fetched and every signal of the inner and middle queues is counted.
// Port of erts/emulator/beam/erl_process_dump.c:117 (erts_process_memory), OTP-29.1.1.
pub(crate) fn erts_process_memory(p: &mut crate::CP<'_>, include_sigs_in_transit: bool) -> usize {
    let word = std::mem::size_of::<arinsal_term::Term>();
    let mut size = crate::Process::ALLOCATION_SIZE;
    if !crate::raw::dirty_shadow::process_is_exiting(p.process()) {
        size += p
            .process()
            .links()
            .iter()
            .map(|link| link.size())
            .sum::<usize>();
        size += p
            .process()
            .monitors()
            .iter()
            .map(|mon| mon.size())
            .sum::<usize>();
        size += p
            .process()
            .lt_monitors()
            .iter()
            .map(|mon| mon.size())
            .sum::<usize>();
    }
    // `(p->heap_sz + p->mbuf_sz)`, the abandoned heap's replacement, and the old heap.
    size += (p.heap().heap_size_words() + p.heap().abi.mbuf_sz) * word;
    if p.heap().has_abandoned_heap() {
        size += p.heap().capacity_words() * word;
    }
    size += p.heap().old_heap_words() * word;
    if !include_sigs_in_transit {
        // "Size of message queue!"
        size += p.msgq().memory_bytes();
    } else {
        // "Size of message queue plus size of all signals in transit to the process!"
        if crate::proc_create::raw::signal_flags(p.as_ptr()) & crate::receive::FS_FLUSHING_SIGS == 0
            || crate::erl_crash_dump::erts_is_crash_dumping()
        {
            crate::proc_create::raw::fetch_signals(p);
        }
        let word = std::mem::size_of::<arinsal_term::Term>();
        let msg_bytes = crate::OwnedSignal::<crate::Event>::ERTS_MESSAGE_BYTES;
        let mut sigs = 0;
        crate::SigContRef::<crate::Event>::new(&p.heap().abi.sig_qs).foreach_sig_privqs(|mp| {
            sigs += msg_bytes;
            if crate::RecvMarker::is_marker_node(mp.cast())
                || arinsal_term::message::sigtag::is_signal(crate::OwnedSignal::tag_of(mp))
            {
                sigs += crate::process::erts_proc_sig_signal_size(mp);
            } else {
                sigs += crate::erl_process::sig_queue::erts_msg_attached_data_size(mp) * word;
            }
        });
        size += sigs;
    }
    size += p.process().arg_reg_bytes();
    if !p
        .process()
        .psd()
        .load(std::sync::atomic::Ordering::Acquire)
        .is_null()
    {
        size += std::mem::size_of::<crate::proc_create::raw::ErtsPSD>();
    }
    size += crate::trace::saved_calls_bytes(p.process());
    // erts_dicts_mem_size(p).
    size += p
        .process()
        .dictionary()
        .as_ref()
        .map_or(0, |dict| dict.memory_bytes());
    size
}

/// Whether the stack word `raw` is a continuation pointer (`is_CP(x)`): a native return
/// address, the `beam_normal_exit` return of a process's first call, or a trace frame's return.
fn stack_word_is_cp(raw: usize) -> bool {
    arinsal_term::is_cp(raw as u64)
        || raw == crate::beam_jit_main::beam_normal_exit().addr()
        || crate::trace::TraceFrameKind::of(raw).is_some()
}

/// `stack_trace_dump(to, to_arg, sp)`: the return address in slot `sp`, if it holds one.
// Port of erts/emulator/beam/erl_process_dump.c (stack_trace_dump), OTP-29.1.1.
fn stack_trace_dump(to: &mut impl std::io::Write, p: &crate::Process, index: usize) {
    let Some(word) = p.stack_get(index) else {
        return;
    };
    let raw = word.tagged_word() as usize;
    if stack_word_is_cp(raw) {
        let sp = (p.heap.heap_cursor().1 as usize).wrapping_add(index * 8);
        // `%p` is the zero-padded pointer; `0x%X` prints the CP as an `unsigned int`.
        let _ = write!(to, "{sp:#018x}:SReturn addr 0x{:X} (", raw as u32);
        crate::natives::proc::print_function_from_pc(to, raw);
        let _ = to.write_all(b")\n");
    }
}

/// `erts_limited_stack_trace(to, to_arg, p)`: the return addresses of a short stack, or of
/// its 256 innermost and 256 outermost words.
// Port of erts/emulator/beam/erl_process_dump.c (erts_limited_stack_trace), OTP-29.1.1. The
// stack is the process's own block, so `erts_sys_is_area_readable` holds for every range read.
pub(crate) fn erts_limited_stack_trace(to: &mut impl std::io::Write, p: &crate::Process) {
    if crate::trace::is_sensitive(p, p.pid()) {
        return;
    }
    let words = p.heap.stack_words();
    if words < 512 {
        for index in 0..words {
            stack_trace_dump(to, p, index);
        }
    } else {
        for index in 0..256 {
            stack_trace_dump(to, p, index);
        }
        let sp = (p.heap.heap_cursor().1 as usize).wrapping_add(256 * 8);
        let _ = writeln!(to, "{sp:#018x}: skipping {} frames", words - 512);
        for index in words - 256..words {
            stack_trace_dump(to, p, index);
        }
    }
}

/// `erts_dump_process_state(to, to_arg, psflg)`: the status of a state word, in words.
// Port of erts/emulator/beam/erl_process_dump.c (erts_dump_process_state), OTP-29.1.1.
pub(crate) fn erts_dump_process_state(to: &mut impl std::io::Write, psflg: u32) {
    use arinsal_term::atoms;
    let status = crate::process::erts_process_state2status(psflg);
    let is = |atom| status == arinsal_term::Term::atom(atom);
    let s = if is(atoms::FREE) {
        "Non Existing"
    } else if is(atoms::EXITING) {
        "Exiting"
    } else if is(atoms::GARBAGE_COLLECTING) {
        "Garbing"
    } else if is(atoms::SUSPENDED) {
        "Suspended"
    } else if is(atoms::RUNNING) {
        "Running"
    } else if is(atoms::RUNNABLE) {
        "Scheduled"
    } else if is(atoms::WAITING) {
        "Waiting"
    } else {
        "Undefined"
    };
    let _ = writeln!(to, "{s}");
}

/// `erts_dump_extended_process_state(to, to_arg, psflg)`: the priorities and every flag of a
/// state word.
// Port of erts/emulator/beam/erl_process_dump.c (erts_dump_extended_process_state),
// OTP-29.1.1.
pub(crate) fn erts_dump_extended_process_state(to: &mut impl std::io::Write, psflg: u32) {
    use crate::psflg as f;
    const PRIO: [&str; 4] = ["MAX", "HIGH", "NORMAL", "LOW"];
    let _ = write!(to, "ACT_PRIO_{} | ", PRIO[f::act_prio(psflg) as usize]);
    let _ = write!(to, "USR_PRIO_{} | ", PRIO[f::usr_prio(psflg) as usize]);
    let _ = write!(to, "PRQ_PRIO_{}", PRIO[f::prq_prio(psflg) as usize]);

    let mut psflg = psflg & !(f::ACT_PRIO_MASK | f::USR_PRIO_MASK | f::PRQ_PRIO_MASK);
    if psflg != 0 {
        let _ = to.write_all(b" | ");
    }
    const NAMES: [(u32, &str); 25] = [
        (f::IN_PRQ_MAX, "IN_PRQ_MAX"),
        (f::IN_PRQ_HIGH, "IN_PRQ_HIGH"),
        (f::IN_PRQ_NORMAL, "IN_PRQ_NORMAL"),
        (f::IN_PRQ_LOW, "IN_PRQ_LOW"),
        (f::FREE, "FREE"),
        (f::EXITING, "EXITING"),
        (f::MSG_SIG_IN_Q, "MSG_SIG_IN_Q"),
        (f::ACTIVE, "ACTIVE"),
        (f::IN_RUNQ, "IN_RUNQ"),
        (f::RUNNING, "RUNNING"),
        (f::SUSPENDED, "SUSPENDED"),
        (f::GC, "GC"),
        (f::SYS_TASKS, "SYS_TASKS"),
        (f::NMSG_SIG_IN_Q, "NMSG_SIG_IN_Q"),
        (f::ACTIVE_SYS, "ACTIVE_SYS"),
        (f::RUNNING_SYS, "RUNNING_SYS"),
        (f::PROXY, "PROXY"),
        (f::DELAYED_SYS, "DELAYED_SYS"),
        (f::OFF_HEAP_MSGQ, "OFF_HEAP_MSGQ"),
        (f::SIG_Q, "SIG_Q"),
        (f::DIRTY_CPU_PROC, "DIRTY_CPU_PROC"),
        (f::DIRTY_IO_PROC, "DIRTY_IO_PROC"),
        (f::DIRTY_ACTIVE_SYS, "DIRTY_ACTIVE_SYS"),
        (f::DIRTY_RUNNING, "DIRTY_RUNNING"),
        (f::DIRTY_RUNNING_SYS, "DIRTY_RUNNING_SYS"),
    ];
    // ERTS_PSFLG_MAX: ERTS_PSFLGS_ZERO_BIT_OFFSET + 24.
    let mut i = 0;
    while i <= f::DIRTY_RUNNING_SYS.trailing_zeros() && psflg != 0 {
        let chk = 1u32 << i;
        if psflg & chk != 0 {
            match NAMES.iter().find(|(bit, _)| *bit == chk) {
                Some((_, name)) => {
                    let _ = to.write_all(name.as_bytes());
                }
                None => {
                    let _ = write!(to, "UNKNOWN({})", chk as i32);
                }
            }
            if psflg > chk {
                let _ = to.write_all(b" | ");
            }
            psflg -= chk;
        }
        i += 1;
    }
    let _ = to.write_all(b"\n");
}
