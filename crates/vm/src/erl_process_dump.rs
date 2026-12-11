// Port of erts/emulator/beam/erl_process_dump.c (erts_process_memory), OTP-29.1.1.
//! The memory a process occupies, as `process_info(P, memory)` and the process dump report it,
//! the process state words, and the deep process dump of a crash dump. `erl_term`, `erl_bits`,
//! `heap_dump` and `literals` hold the raw-word constants, the bitstring view and the
//! `heap_dump` and literal sections of `erl_process_dump.c`.

mod erl_bits;
mod erl_term;
mod heap_dump;
mod literals;
mod raw;

use crate::erl_printf::{erts_print, erts_printf_buf, erts_println};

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
                sigs += crate::erl_proc_sig_queue::queues::erts_msg_attached_data_size(mp) * word;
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

/// `stack_trace_dump(to, to_arg, sp)` for the word `x` read from address `sp`.
// Port of erts/emulator/beam/erl_process_dump.c (stack_trace_dump), OTP-29.1.1.
fn stack_trace_dump(to: &mut impl std::io::Write, sp: usize, x: u64) {
    let raw = x as usize;
    if stack_word_is_cp(raw) {
        // `%p` is the zero-padded pointer; `0x%X` prints the CP as an `unsigned int`.
        erts_print!(to, "{sp:#018x}:SReturn addr 0x{:X} (", raw as u32);
        crate::natives::proc::print_function_from_pc(to, raw);
        erts_printf_buf(to, b")\n");
    }
}

/// `for (sp = from; sp < from + words; sp++) stack_trace_dump(to, to_arg, sp)`. The words are
/// read under `ERTS_SYS_TRY_CATCH` (the crash dump reads the stack of a suspended scheduler's
/// process, whose STACK_TOP may be mid-update); the words read before a fault are dumped and
/// the fault is returned.
fn stack_trace_dump_range(
    to: &mut impl std::io::Write,
    from: usize,
    words: usize,
) -> Result<(), crate::sys_signals::ErtsSysCaught> {
    let mut buf = [0u64; 512];
    let buf = &mut buf[..words];
    let result = crate::sys_signals::erts_sys_try_catch_read_words(from, buf);
    let read = match result {
        Ok(()) => words,
        Err((_, read)) => read,
    };
    for (i, &x) in buf[..read].iter().enumerate() {
        stack_trace_dump(to, from + i * WORD, x);
    }
    result.map_err(|(caught, _)| caught)
}

const WORD: usize = std::mem::size_of::<u64>();

/// `erts_limited_stack_trace(to, to_arg, p)`: the return addresses of a short stack, or of
/// its 256 innermost and 256 outermost words.
// Port of erts/emulator/beam/erl_process_dump.c (erts_limited_stack_trace), OTP-29.1.1.
pub(crate) fn erts_limited_stack_trace(
    to: &mut impl std::io::Write,
    p: &crate::Process,
) -> Result<(), crate::sys_signals::ErtsSysCaught> {
    if crate::trace::is_sensitive(p, p.pid()) {
        return Ok(());
    }
    limited_stack_trace(to, p.heap.abi.stop as usize, p.heap.abi.hend as usize)
}

/// The body of `erts_limited_stack_trace` over `STACK_TOP(p)` and `STACK_START(p)`.
// Port of erts/emulator/beam/erl_process_dump.c (erts_limited_stack_trace), OTP-29.1.1.
fn limited_stack_trace(
    to: &mut impl std::io::Write,
    stack_top: usize,
    stack_start: usize,
) -> Result<(), crate::sys_signals::ErtsSysCaught> {
    use crate::sys_signals::erts_sys_is_area_readable;
    if stack_start < stack_top {
        return Ok(());
    }
    let words = (stack_start - stack_top) / WORD;
    if words < 512 {
        if erts_sys_is_area_readable(stack_top, stack_start) {
            stack_trace_dump_range(to, stack_top, words)?;
        } else {
            erts_println!(
                to,
                "Could not read from stack memory: {stack_top:#018x} - {stack_start:#018x}"
            );
        }
    } else {
        let mut sp = stack_top;
        // erts checks only the first 25 words of the 256 it reads.
        if erts_sys_is_area_readable(stack_top, stack_top + 25 * WORD) {
            stack_trace_dump_range(to, stack_top, 256)?;
            sp = stack_top + 256 * WORD;
        } else {
            erts_println!(
                to,
                "Could not read from stack memory: {stack_top:#018x} - {:#018x}",
                stack_top + 256 * WORD
            );
        }

        erts_println!(to, "{sp:#018x}: skipping {} frames", (words - 512) as i32);

        let from = stack_start - 256 * WORD;
        if erts_sys_is_area_readable(from, stack_start) {
            stack_trace_dump_range(to, from, 256)?;
        } else {
            erts_println!(
                to,
                "Could not read from stack memory: {from:#018x} - {stack_start:#018x}"
            );
        }
    }
    Ok(())
}

/// `erts_dump_process_state(to, to_arg, psflg)`: the status of a state word, in words.
// Port of erts/emulator/beam/erl_process_dump.c (erts_dump_process_state), OTP-29.1.1.
pub(crate) fn erts_dump_process_state(to: &mut impl std::io::Write, psflg: arinsal_term::PsFlg) {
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
    erts_println!(to, "{s}");
}

/// `erts_dump_extended_process_state(to, to_arg, psflg)`: the priorities and every flag of a
/// state word.
// Port of erts/emulator/beam/erl_process_dump.c (erts_dump_extended_process_state),
// OTP-29.1.1.
pub(crate) fn erts_dump_extended_process_state(
    to: &mut impl std::io::Write,
    psflg: arinsal_term::PsFlg,
) {
    use crate::psflg as f;
    const PRIO: [&str; 4] = ["MAX", "HIGH", "NORMAL", "LOW"];
    erts_print!(to, "ACT_PRIO_{} | ", PRIO[f::act_prio(psflg) as usize]);
    erts_print!(to, "USR_PRIO_{} | ", PRIO[f::usr_prio(psflg) as usize]);
    erts_print!(to, "PRQ_PRIO_{}", PRIO[f::prq_prio(psflg) as usize]);

    let mut psflg = (psflg & !(f::ACT_PRIO_MASK | f::USR_PRIO_MASK | f::PRQ_PRIO_MASK)).bits();
    if psflg != 0 {
        erts_printf_buf(to, b" | ");
    }
    const NAMES: [(arinsal_term::PsFlg, &str); 25] = [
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
    while i <= f::DIRTY_RUNNING_SYS.bits().trailing_zeros() && psflg != 0 {
        let chk = 1u32 << i;
        if psflg & chk != 0 {
            match NAMES.iter().find(|(bit, _)| bit.bits() == chk) {
                Some((_, name)) => {
                    erts_printf_buf(to, name.as_bytes());
                }
                None => {
                    erts_print!(to, "UNKNOWN({})", chk as i32);
                }
            }
            if psflg > chk {
                erts_printf_buf(to, b" | ");
            }
            psflg -= chk;
        }
        i += 1;
    }
    erts_printf_buf(to, b"\n");
}

use erl_term::*;

/// The state of one deep process dump: `all_binaries` and `lit_areas` of
/// erl_process_dump.c, `erts_persistent_areas` of erl_bif_persistent.c.
struct DeepDump {
    /// `all_binaries`: the Binaries met so far, chained through `intern.flags`.
    all_binaries: usize,
    /// `lit_areas[0..num_lit_areas]`: the module literal areas, sorted by address, in the array
    /// `erts_dump_lit_areas` preallocated by `erts_init_ranges`.
    lit_areas: &'static mut [usize],
    /// `erts_persistent_areas`, sorted by address.
    persistent_areas: &'static mut [usize],
}

/// `erts_deep_process_dump(to, to_arg)`: the messages, dictionary, stack and heap of every
/// live process, then the persistent terms, the literals they reach and the Binaries.
// Port of erts/emulator/beam/erl_process_dump.c (erts_deep_process_dump), OTP-29.1.1.
pub(crate) fn erts_deep_process_dump(to: &mut impl std::io::Write) {
    use crate::erl_process::psflg;

    let mut dd = DeepDump {
        all_binaries: 0,
        lit_areas: &mut [],
        persistent_areas: &mut [],
    };
    dd.init_literal_areas();
    dd.persistent_areas = arinsal_pterm::global_store().erts_init_persistent_dumping();

    let current =
        crate::erl_process::sched_data_key::erts_get_scheduler_data(|esdp| esdp.current_process())
            .flatten();
    crate::erl_process::erts_pix2proc_foreach(|p| {
        if p.heap.abi.i.addr() == 0 {
            return;
        }
        let state = p.proc_state().read_acqb();
        if state.intersects(psflg::EXITING) {
            return;
        }
        let ptr = p.ptr();
        // "We want to dump the garbing process that caused the dump".
        if state.intersects(psflg::GC)
            && current.is_none_or(|cur| cur.as_non_null() != ptr.as_non_null())
        {
            return;
        }
        dd.dump_process_info(to, ptr);
    });

    dd.dump_persistent_terms(to);
    dd.dump_literals(to);
    dd.dump_binaries(to);
}

type SigNode = std::ptr::NonNull<arinsal_term::message::SignalNode<crate::Event>>;

impl DeepDump {
    /// `dump_process_info(to, to_arg, p)`.
    // Port of erts/emulator/beam/erl_process_dump.c (dump_process_info), OTP-29.1.1.
    fn dump_process_info(&mut self, to: &mut impl std::io::Write, p: crate::erl_process::ProcPtr) {
        let process = p.process();
        if crate::trace::is_sensitive(process, process.pid()) {
            return;
        }
        let pid = crate::erl_printf::printf_t(arinsal_term::Term::from(process.pid()), -1);
        let section = |to: &mut dyn std::io::Write, tag: &[u8]| {
            erts_printf_buf(to, tag);
            erts_printf_buf(to, &pid);
            erts_printf_buf(to, b"\n");
        };
        p.with_main_held(|c_p| {
            // `!(p->sig_qs.flags & FS_FLUSHING_SIGS) || ERTS_IS_CRASH_DUMPING`: always true
            // while crash dumping.
            crate::proc_create::raw::fetch_signals(c_p);
            let privqs = crate::SigContRef::<crate::Event>::new(&c_p.heap().abi.sig_qs);
            let has_sigs = privqs.privqs_nonempty();
            if has_sigs {
                section(to, b"=proc_messages:");
                privqs.foreach_sig_privqs(|mp| dump_msg(to, mp));
            }
            let dictionary = c_p.process().dictionary();
            if let Some(pd) = dictionary {
                section(to, b"=proc_dictionary:");
                // erts_deep_dictionary_dump(to, to_arg, p->dictionary, dump_element_nl).
                for t in pd.tuples() {
                    dump_element_nl(to, t.word());
                }
            }

            let abi = &c_p.heap().abi;
            // `p->stop` .. `STACK_START(p)` (`p->hend`).
            let (stop, start) = (abi.stop as usize, abi.hend as usize);
            section(to, b"=proc_stack:");
            let mut yreg = 0;
            for sp in (stop..start).step_by(W) {
                yreg = stack_element_dump(to, sp, yreg);
            }

            section(to, b"=proc_heap:");
            for sp in (stop..start).step_by(W) {
                let term = raw::word(sp);
                if !crate::beam_catches::is_catch(term) && !stack_word_is_cp(term as usize) {
                    self.heap_dump(to, term);
                }
            }

            if has_sigs {
                privqs.foreach_sig_privqs(|mp| self.heap_dump_msg(to, mp));
            }
            if let Some(pd) = dictionary {
                // erts_deep_dictionary_dump(to, to_arg, p->dictionary, heap_dump).
                for t in pd.tuples() {
                    self.heap_dump(to, t.word());
                }
            }
        });
    }

    /// `heap_dump_msg(to, to_arg, mp)`.
    // Port of erts/emulator/beam/erl_process_dump.c (heap_dump_msg), OTP-29.1.1.
    fn heap_dump_msg(&mut self, to: &mut impl std::io::Write, mp: SigNode) {
        if let Some(words) = crate::OwnedSignal::<crate::Event>::message_of(mp) {
            let (mesg, token) = (words.term, words.token);
            if !mesg.is_non_value() {
                self.heap_dump(to, mesg.word());
            }
            self.heap_dump(to, token.word());
        }
    }
}

/// `dump_msg(to, to_arg, mp)`: the message term (or its undecoded external data) and its
/// seq-trace token.
// Port of erts/emulator/beam/erl_process_dump.c (dump_msg), OTP-29.1.1.
fn dump_msg(to: &mut impl std::io::Write, mp: SigNode) {
    // ERTS_SIG_IS_MSG(mp)
    if crate::OwnedSignal::<crate::Event>::message_of(mp).is_none() {
        return;
    }
    let words = crate::OwnedSignal::<crate::Event>::message_words_mut_of(mp);
    if !words.term.is_non_value() {
        // ERTS_SIG_IS_INTERNAL_MSG(mp)
        dump_element(to, words.term.word());
    } else {
        dump_dist_ext(to, words.dist_ext_mut().map(|edep| &**edep));
    }
    erts_printf_buf(to, b":");
    dump_element(to, words.token.word());
    erts_printf_buf(to, b"\n");
}

/// `dump_dist_ext(to, to_arg, edep)`: the atom cache translations, then the external data
/// with its version byte, base64.
// Port of erts/emulator/beam/erl_process_dump.c (dump_dist_ext), OTP-29.1.1.
fn dump_dist_ext(
    to: &mut impl std::io::Write,
    edep: Option<&arinsal_term::dist_ext::ErtsDistExternal<'static>>,
) {
    use arinsal_term::dist_ext::{ERTS_DIST_EXT_ATOM_TRANS_TAB, ERTS_DIST_EXT_DFLAG_HDR};
    let Some(edep) = edep else {
        erts_printf_buf(to, b"D0:E0:");
        return;
    };
    if edep.flags() & ERTS_DIST_EXT_ATOM_TRANS_TAB == 0 {
        erts_printf_buf(to, b"D0:");
    } else {
        let atoms = edep.attab.atoms();
        erts_print!(to, "D{:X}:", atoms.len());
        for &atom in atoms {
            dump_element(to, arinsal_term::Term::atom(atom).word());
        }
    }
    let data = edep.data_array();
    let mut e = data[0].ext();
    let dflag_hdr = edep.flags() & ERTS_DIST_EXT_DFLAG_HDR != 0;
    let sz = e.len() + usize::from(dflag_hdr);
    erts_print!(to, "E{sz:X}:");
    if dflag_hdr {
        let mut sbuf = [VERSION_MAGIC; 3];
        let n = 1 + e.len().min(2);
        sbuf[1..n].copy_from_slice(&e[..n - 1]);
        e = &e[n - 1..];
        crate::r#break::erts_print_base64(to, &sbuf[..n]);
    }
    crate::r#break::erts_print_base64(to, e);
    let frag_id = data[0].frag_id as usize;
    for frag in data.iter().take(frag_id).skip(1) {
        crate::r#break::erts_print_base64(to, frag.ext());
    }
}

/// `dump_element(to, to_arg, x)`: a reference to a heap object, or an immediate.
// Port of erts/emulator/beam/erl_process_dump.c (dump_element), OTP-29.1.1.
fn dump_element(to: &mut impl std::io::Write, x: u64) {
    if is_list(x) {
        erts_print!(to, "H{:X}", x - 1);
    } else if is_boxed(x) {
        erts_print!(to, "H{:X}", x - 2);
    } else if is_immed(x) {
        let t = raw::term(x);
        if let Some(atom) = t.as_atom() {
            let name = arinsal_term::global_atoms().text(atom).unwrap_or_default();
            erts_print!(to, "A{:X}:", name.len());
            erts_printf_buf(to, name.as_bytes());
        } else if t.as_small().is_some() {
            erts_printf_buf(to, b"I");
            erts_printf_buf(to, &crate::erl_printf::printf_t(t, -1));
        } else if t.is_pid() {
            erts_printf_buf(to, b"P");
            erts_printf_buf(to, &crate::erl_printf::printf_t(t, -1));
        } else if t.is_port() {
            dump_port(to, x);
        } else if t == arinsal_term::Term::NIL {
            erts_printf_buf(to, b"N");
        }
    }
}

/// `p<%beu.%b64u>` of `port_channel_no(x)` and `port_number(x)`: channel 0 for this node,
/// the atom index of the node name for another (`dist_entry_channel_no`).
// Port of erts/emulator/beam/erl_node_container_utils.h (port_channel_no, port_number,
// dist_entry_channel_no), OTP-29.1.1.
fn dump_port(to: &mut impl std::io::Write, x: u64) {
    let t = raw::term(x);
    let (channel, number) = match t.as_port() {
        Some(number) => (0, number),
        None => match t.identity() {
            Some(arinsal_term::Identity::Port { node, id, .. }) => {
                let local = node == arinsal_term::this_node().0;
                (if local { 0 } else { node.0 }, id)
            }
            _ => unreachable!("dump_port of a non-port"),
        },
    };
    erts_print!(to, "p<{channel}.{number}>");
}

/// `dump_element_nl(to, to_arg, x)`.
// Port of erts/emulator/beam/erl_process_dump.c (dump_element_nl), OTP-29.1.1.
fn dump_element_nl(to: &mut impl std::io::Write, x: u64) {
    dump_element(to, x);
    erts_printf_buf(to, b"\n");
}

/// `stack_element_dump(to, to_arg, sp, yreg)`: a return address, a catch, or a `y` register.
// Port of erts/emulator/beam/erl_process_dump.c (stack_element_dump), OTP-29.1.1.
fn stack_element_dump(to: &mut impl std::io::Write, sp: usize, mut yreg: usize) -> usize {
    let x = raw::word(sp);
    let cp = stack_word_is_cp(x as usize);
    if cp {
        erts_print!(to, "{sp:#018x}:");
    } else {
        erts_print!(to, "y{yreg}:");
        yreg += 1;
    }
    if cp {
        // `0x%X` prints the CP as an `unsigned int`.
        erts_print!(to, "SReturn addr 0x{:X} (", x as u32);
        crate::natives::proc::print_function_from_pc(to, x as usize);
        erts_printf_buf(to, b")\n");
        yreg = 0;
    } else if crate::beam_catches::is_catch(x) {
        let pc = crate::beam_catches::catch_pc(x);
        erts_print!(to, "SCatch 0x{:X} (", pc as u32);
        crate::natives::proc::print_function_from_pc(to, pc);
        erts_printf_buf(to, b")\n");
    } else {
        dump_element(to, x);
        erts_printf_buf(to, b"\n");
    }
    yreg
}

#[cfg(test)]
mod tests {
    use super::{WORD, limited_stack_trace};
    #[cfg(not(target_vendor = "apple"))]
    use crate::sys_signals::ErtsSysCaught;
    use crate::sys_signals::words_before_unreadable_page;

    /// Word `i` of the fake stack: a CP (4-aligned, outside any code range) every tenth word,
    /// else a small integer.
    fn stack_word(i: usize) -> u64 {
        if i.is_multiple_of(10) {
            0x1000 + (i as u64) * 0x10
        } else {
            ((i as u64) << 4) | 0xf
        }
    }

    fn cp_lines(top: usize, range: std::ops::Range<usize>) -> String {
        range
            .filter(|i| i.is_multiple_of(10))
            .map(|i| {
                format!(
                    "{:#018x}:SReturn addr 0x{:X} (unknown function)\n",
                    top + i * WORD,
                    stack_word(i)
                )
            })
            .collect()
    }

    /// The crash dump's stack walk of a suspended scheduler's process whose STACK_START lies
    /// past mapped memory: a short stack that is not readable is reported, a readable one is
    /// dumped, and a long one whose first 25 words are readable faults inside the
    /// ERTS_SYS_TRY_CATCH read, which returns the words before the fault and the catch.
    /// Only one fault per test process: as in erts, SIGSEGV stays blocked after the longjmp.
    #[test]
    fn crash_dump_limited_stack_trace_catches_sigsegv() {
        let words: Vec<u64> = (0..100).map(stack_word).collect();
        let top = words_before_unreadable_page(&words);
        let guard = top + 100 * WORD;

        // Short and unreadable: erts_sys_is_area_readable refuses it, nothing faults.
        let mut out = Vec::new();
        assert_eq!(limited_stack_trace(&mut out, top, guard + 8 * WORD), Ok(()));
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!(
                "Could not read from stack memory: {top:#018x} - {:#018x}\n",
                guard + 8 * WORD
            )
        );

        // Short and readable: every CP is dumped, the guarded read completes.
        let mut out = Vec::new();
        assert_eq!(limited_stack_trace(&mut out, top, guard), Ok(()));
        assert_eq!(String::from_utf8(out).unwrap(), cp_lines(top, 0..100));

        // STACK_TOP > STACK_START: nothing.
        let mut out = Vec::new();
        assert_eq!(limited_stack_trace(&mut out, guard, top), Ok(()));
        assert!(out.is_empty());

        // Long: words 0..25 pass the readability check, the read of 0..256 faults at 100.
        #[cfg(not(target_vendor = "apple"))]
        {
            let mut out = Vec::new();
            assert_eq!(
                limited_stack_trace(&mut out, top, top + 600 * WORD),
                Err(ErtsSysCaught::Sigsegv)
            );
            assert_eq!(String::from_utf8(out).unwrap(), cp_lines(top, 0..100));
        }
    }
}
