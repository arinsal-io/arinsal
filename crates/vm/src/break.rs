//! The system information printers of break.c: the `info` and `loaded` reports that the break
//! menu, `erlang:system_info(info | loaded)` and the crash dump write.
// Port of erts/emulator/beam/break.c (info, code_size, loaded, dump_attributes,
// erts_print_base64), OTP-29.1.1.

use std::io::Write;

use crate::erl_printf::{erts_print, erts_printf_buf, erts_println, erts_putc};

/// `info(to, to_arg)`: general system information.
// Port of erts/emulator/beam/break.c (info), OTP-29.1.1.
pub(crate) fn info(to: &mut impl Write) {
    erts_memory(to);
    arinsal_term::global_atoms().atom_info(to);
    crate::module::module_info(to);
    crate::export::export_info(to);
    crate::register::register_info(to);
    crate::erl_fun::erts_fun_info(to);
    arinsal_term::erts_node_table_info(to);
    crate::node_tables::erts_dist_table_info(to);
    crate::natives::erl_alloc::erts_allocated_areas_print(to);
    crate::natives::erl_alloc::alloc_info::erts_allocator_info(to);
}

/// `erts_memory(&to, to_arg, NULL, THE_NON_VALUE)`: the `=memory` section, every kind.
// Port of erts/emulator/beam/erl_alloc.c (erts_memory, the print_to_p branch), OTP-29.1.1.
fn erts_memory(to: &mut impl Write) {
    erts_printf_buf(to, b"=memory\n");
    for (name, bytes) in crate::natives::erl_alloc::memory_values() {
        erts_println!(to, "{name}: {bytes}");
    }
}

/// `code_size(modi)`: the instance's code length plus its literal area.
// Port of erts/emulator/beam/break.c (code_size), OTP-29.1.1.
fn code_size(modi: Option<&crate::module::ModuleInstance>) -> usize {
    let Some(modi) = modi else {
        return 0;
    };
    let mut size = modi.code_length();
    if modi.code_hdr() != 0 {
        size += crate::code_ix::raw::code_header_literal_area_bytes(modi.code_hdr());
    }
    size
}

fn code_length(modi: Option<&crate::module::ModuleInstance>) -> usize {
    modi.map_or(0, crate::module::ModuleInstance::code_length)
}

/// `loaded(to, to_arg)`: code totals, then one line per module (interactive) or one `=mod`
/// section per module (crash dump).
// Port of erts/emulator/beam/break.c (loaded), OTP-29.1.1.
pub(crate) fn loaded(to: &mut impl Write) {
    let code_ix = crate::code_ix::erts_active_code_ix();
    let crash_dumping = crate::erl_crash_dump::erts_is_crash_dumping();
    let _old_code_guard = (!crash_dumping).then(|| crate::module::erts_rlock_old_code(code_ix));

    // "Calculate and print totals."
    let (mut cur, mut old) = (0, 0);
    for modp in crate::module::modules(code_ix) {
        cur += code_size(modp.curr());
        old += code_size(modp.old());
    }
    erts_println!(to, "Current code: {cur}");
    erts_println!(to, "Old code: {old}");

    // "Print one line per module."
    for modp in crate::module::modules(code_ix) {
        if code_length(modp.curr()) == 0 && code_length(modp.old()) == 0 {
            continue;
        }
        let name = arinsal_term::Term::atom(modp.module);
        if !crash_dumping {
            // "Interactive dump; keep it brief."
            crate::erl_printf::erts_print_term(to, name, -1);
            erts_print!(to, " {}", code_size(modp.curr()));
            if code_length(modp.old()) != 0 {
                erts_print!(to, " ({} old)", code_size(modp.old()));
            }
            erts_printf_buf(to, b"\n");
        } else {
            // "To crash dump; make it parseable."
            erts_printf_buf(to, b"=mod:");
            crate::erl_printf::erts_print_term(to, name, -1);
            erts_printf_buf(to, b"\n");
            erts_println!(to, "Current size: {}", code_size(modp.curr()));
            if let Some(curr) = modp.curr().filter(|curr| curr.code_hdr() != 0) {
                dump_code_attributes(to, curr.code_hdr(), "Current");
            }
            if let Some(old) = modp.old().filter(|old| old.code_length() != 0) {
                erts_println!(to, "Old size: {}", code_size(Some(old)));
                dump_code_attributes(to, old.code_hdr(), "Old");
            }
        }
    }
}

/// The `<which> attributes:` and `<which> compilation info:` lines of one code header.
fn dump_code_attributes(to: &mut impl Write, code_hdr: usize, which: &str) {
    let chunks = crate::code_ix::raw::code_header_chunks(code_hdr);
    if let Some((attr, _)) = chunks.attr {
        erts_print!(to, "{which} attributes: ");
        dump_attributes(to, attr);
    }
    if let Some((compile, _)) = chunks.compile {
        erts_print!(to, "{which} compilation info: ");
        dump_attributes(to, compile);
    }
}

/// `dump_attributes(to, to_arg, ptr, size)`.
// Port of erts/emulator/beam/break.c (dump_attributes), OTP-29.1.1.
fn dump_attributes(to: &mut impl Write, bytes: &[u8]) {
    erts_print_base64(to, bytes);
    erts_printf_buf(to, b"\n");
}

/// `erts_print_base64(to, to_arg, src, size)`: standard base64 with `=` padding.
// Port of erts/emulator/beam/break.c (erts_print_base64), OTP-29.1.1.
pub(crate) fn erts_print_base64(to: &mut impl Write, src: &[u8]) {
    const BASE64_CHARS: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let (chunks, remainder) = src.as_chunks::<3>();
    for src in chunks {
        erts_putc(to, BASE64_CHARS[usize::from(src[0] >> 2)]);
        erts_putc(
            to,
            BASE64_CHARS[usize::from(((src[0] & 0x03) << 4) | (src[1] >> 4))],
        );
        erts_putc(
            to,
            BASE64_CHARS[usize::from(((src[1] & 0x0f) << 2) | (src[2] >> 6))],
        );
        erts_putc(to, BASE64_CHARS[usize::from(src[2] & 0x3f)]);
    }
    match *remainder {
        [a] => {
            erts_putc(to, BASE64_CHARS[usize::from(a >> 2)]);
            erts_putc(to, BASE64_CHARS[usize::from((a & 0x03) << 4)]);
            erts_printf_buf(to, b"==");
        }
        [a, b] => {
            erts_putc(to, BASE64_CHARS[usize::from(a >> 2)]);
            erts_putc(to, BASE64_CHARS[usize::from(((a & 0x03) << 4) | (b >> 4))]);
            erts_putc(to, BASE64_CHARS[usize::from((b & 0x0f) << 2)]);
            erts_putc(to, b'=');
        }
        _ => {}
    }
}

/// `%T` with the default print budget of `erts_print`.
fn print_t(to: &mut (impl Write + ?Sized), term: arinsal_term::Term) {
    crate::erl_printf::erts_print_term(to, term, -1);
}

/// `port_info(to, to_arg)`: every port of the port table.
// Port of erts/emulator/beam/break.c (port_info), OTP-29.1.1.
fn port_info(to: &mut impl Write) {
    crate::port::port_tab_for_each(|p| crate::port::io::print_port_info(p, to));
}

/// `process_info(to, to_arg)`: every process of the process table that has a heap, the FREE
/// processes still in the run queues and dist entries, then every port.
// Port of erts/emulator/beam/break.c (process_info), OTP-29.1.1.
pub(crate) fn process_info(to: &mut impl Write) {
    use crate::erl_process::psflg;

    let (current, free) = crate::erl_process::sched_data_key::erts_get_scheduler_data(|esdp| {
        (esdp.current_process(), esdp.free_process())
    })
    .unwrap_or((None, None));
    crate::erl_process::erts_pix2proc_foreach(|p| {
        // "Do not include processes with no heap, they are most likely just created and has
        // invalid data".
        if p.heap.abi.i.addr() != 0 && !p.heap.abi.heap.is_null() {
            let ptr = p.ptr();
            let is = |q: Option<crate::erl_process::ProcPtr>| {
                q.is_some_and(|q| q.as_non_null() == ptr.as_non_null())
            };
            let locks = if is(current) || is(free) {
                crate::process_lock::ERTS_PROC_LOCK_MAIN
            } else {
                0
            };
            print_process_info(to, ptr, locks);
        }
    });

    // "Look for FREE processes in the run-queues and dist entries. These have been removed
    // from the ptab but we still want them in the crash dump for debugging."
    for rq in crate::erl_process::run_queue::raw::aligned_run_queues() {
        rq.procs.foreach_blocked(|p| {
            if p.process().proc_state().read_acqb().intersects(psflg::FREE) {
                print_process_info(to, p, 0);
            }
        });
    }

    // "Then check all dist entries".
    crate::dist::erts_dist_print_procs_suspended_on_de(to);

    port_info(to);
}

/// `doit_print_link` / `doit_print_monitor` share `PrintMonitorContext.is_first`.
struct PrintMonitorContext {
    is_first: bool,
}

impl PrintMonitorContext {
    fn prefix(&mut self) -> &'static str {
        if std::mem::take(&mut self.is_first) {
            ""
        } else {
            ", "
        }
    }
}

/// `doit_print_monitor(mon, vpcontext, reds)`.
// Port of erts/emulator/beam/break.c (doit_print_monitor), OTP-29.1.1.
fn doit_print_monitor(
    to: &mut impl Write,
    mon: arinsal_term::monitor_link::MonitorRef<
        '_,
        crate::monitor_link::MonitorInfo,
        crate::proc_create::OriginMonitor,
    >,
    context: &mut PrintMonitorContext,
) {
    use crate::monitor_link::node_type::*;
    let kind = mon.kind();
    if !matches!(
        kind,
        MONITOR_PROC
            | MONITOR_PORT
            | MONITOR_TIME_OFFSET
            | MONITOR_DIST_PROC
            | MONITOR_DIST_PORT
            | MONITOR_RESOURCE
            | MONITOR_NODE
    ) {
        // "ignore other monitors..."
        return;
    }
    let prefix = context.prefix();
    erts_printf_buf(to, prefix.as_bytes());
    if mon.is_target() {
        if kind != MONITOR_RESOURCE {
            erts_printf_buf(to, b"{from,");
            print_t(to, mon.other());
        } else {
            let (module, name) = arinsal_nif::monitored_resource_type(mon);
            erts_printf_buf(to, b"{from,{");
            print_t(to, module);
            erts_printf_buf(to, b",");
            print_t(to, name);
            erts_printf_buf(to, b"}");
        }
    } else if let Some(name) = mon.port_name() {
        // `ERTS_ML_FLG_NAME`: `{to,{Name,Node},Ref}`.
        let node = if matches!(kind, MONITOR_DIST_PROC | MONITOR_DIST_PORT) {
            arinsal_term::Term::atom(arinsal_term::Atom(mon.dist().nodename()))
        } else {
            crate::atom_cache::put(crate::node_tables::this_node().0)
        };
        erts_printf_buf(to, b"{to,{");
        print_t(to, arinsal_term::Term::atom(name));
        erts_printf_buf(to, b",");
        print_t(to, node);
        erts_printf_buf(to, b"}");
    } else {
        erts_printf_buf(to, b"{to,");
        print_t(to, mon.other());
    }
    erts_printf_buf(to, b",");
    print_t(to, mon.reference_term());
    erts_printf_buf(to, b"}");
}

/// `print_process_info(to, to_arg, p, orig_locks)`: the `=proc` section of one process.
/// `orig_locks` is `ERTS_PROC_LOCK_MAIN` when this thread already holds it.
// Port of erts/emulator/beam/break.c (print_process_info), OTP-29.1.1.
pub(crate) fn print_process_info(
    to: &mut impl Write,
    p: crate::erl_process::ProcPtr,
    orig_locks: crate::process_lock::ErtsProcLocks,
) {
    use crate::erl_process::psflg;
    use crate::process_lock::ERTS_PROC_LOCK_MAIN;

    let crash_dumping = crate::erl_crash_dump::erts_is_crash_dumping();
    let process = p.process();

    // "display the PID"
    erts_printf_buf(to, b"=proc:");
    print_t(to, arinsal_term::Term::from(process.pid()));
    erts_printf_buf(to, b"\n");

    // "Display the state"
    erts_printf_buf(to, b"State: ");
    let state = process.proc_state().read_acqb();
    crate::erl_process_dump::erts_dump_process_state(to, state);
    let (garbing, running) = if state.intersects(psflg::GC) {
        (true, true)
    } else {
        (
            false,
            state.intersects(psflg::RUNNING | psflg::DIRTY_RUNNING),
        )
    };
    let exiting = state.intersects(psflg::EXITING);

    // `erts_proc_trylock` while crash dumping ("the process is doing a GC on a dirty-scheduler"
    // when it fails), else `erts_proc_lock`. The guard is `locks & ~orig_locks`.
    let mut main_guard = None;
    let locks = if orig_locks & ERTS_PROC_LOCK_MAIN != 0 {
        debug_assert_eq!(
            orig_locks, ERTS_PROC_LOCK_MAIN,
            "Only main lock should be held"
        );
        orig_locks
    } else if crash_dumping {
        main_guard = process.try_lock_main();
        if main_guard.is_some() {
            ERTS_PROC_LOCK_MAIN
        } else {
            0
        }
    } else {
        main_guard = Some(process.lock_main());
        ERTS_PROC_LOCK_MAIN
    };

    // "If the process is registered as a global process, display the registered name"
    if !exiting && let Some(name) = process.registered_atom() {
        erts_printf_buf(to, b"Name: ");
        print_t(to, arinsal_term::Term::atom(name));
        erts_printf_buf(to, b"\n");
    }

    // "Display the initial function name"
    let print_mfa = |to: &mut dyn Write, module, function, arity| {
        print_t(to, module);
        erts_printf_buf(to, b":");
        print_t(to, function);
        erts_println!(to, "/{arity}");
    };
    // An exiting process has the data of its exit in the word of the module (`p->u.terminate`),
    // as `p->common.u` has no name any more. erts prints the word as a term.
    if !exiting {
        let initial = process.initial_mfa();
        erts_printf_buf(to, b"Spawned as: ");
        print_mfa(to, initial.module, initial.function, initial.arity);
    }

    let current = process.heap.abi.current;
    if !current.is_null() && !(exiting && process.current_is_initial()) {
        let current = crate::natives::raw::code_mfa(current);
        erts_printf_buf(
            to,
            if running {
                b"Last scheduled in for: ".as_slice()
            } else {
                b"Current call: ".as_slice()
            },
        );
        print_mfa(to, current.module, current.function, current.arity);
    }

    erts_printf_buf(to, b"Spawned by: ");
    let parent = process.heap.abi.parent;
    print_t(
        to,
        if parent == arinsal_term::Term::atom(arinsal_term::atoms::UNDEFINED) {
            arinsal_term::Term::NIL
        } else {
            parent
        },
    );
    erts_printf_buf(to, b"\n");

    let len = if locks & ERTS_PROC_LOCK_MAIN != 0 {
        p.with_main_held(|c_p| {
            crate::proc_create::raw::fetch_signals(c_p);
            c_p.heap().abi.sig_qs.mq_len
        })
    } else {
        process.heap.abi.sig_qs.mq_len
    };
    erts_println!(to, "Message queue length: {len}");

    // "display the message queue only if there is anything in it and we can do it safely"
    if !crash_dumping && !garbing && locks & ERTS_PROC_LOCK_MAIN != 0 {
        p.with_main_held(|c_p| {
            let mut msgq = c_p.msgq();
            let mut field = msgq.first_field();
            if msgq.tag_at(field).is_some() {
                erts_printf_buf(to, b"Message queue: [");
                // `ERTS_SIG_IS_NON_MSG(mp)`: of the inner queue only its receive markers;
                // `ERL_MESSAGE_TERM(mp)` of a signal is its tag word.
                while let Some(next) = msgq.next_of(field) {
                    if let Some(marker) = msgq.marker_at(field) {
                        print_t(to, marker.message_term());
                        if msgq.tag_at(next).is_some() {
                            erts_printf_buf(to, b",");
                        }
                    }
                    field = next;
                }
                erts_printf_buf(to, b"]\n");
            }
        });
    }

    erts_println!(
        to,
        "Number of heap fragments: {}",
        process.heap.fragment_count()
    );
    erts_println!(to, "Heap fragment data: {}", process.heap.abi.mbuf_sz);

    if let Some(calls) = crate::trace::saved_calls(process) {
        erts_printf_buf(to, b"Last calls:");
        for call in calls {
            erts_printf_buf(to, b" ");
            match call {
                crate::trace::SavedCall::Send => {
                    erts_printf_buf(to, b"send\n");
                }
                crate::trace::SavedCall::Receive => {
                    erts_printf_buf(to, b"'receive'\n");
                }
                crate::trace::SavedCall::Timeout => {
                    erts_printf_buf(to, b"timeout\n");
                }
                crate::trace::SavedCall::Export(export) => {
                    if let Some((module, function, arity)) = crate::trace::saved_export_mfa(export)
                    {
                        print_t(to, arinsal_term::Term::atom(module));
                        erts_printf_buf(to, b":");
                        print_t(to, arinsal_term::Term::atom(function));
                        erts_println!(to, "/{arity}");
                    }
                }
            }
        }
        erts_printf_buf(to, b"\n");
    }

    // "display the links only if there are any"
    if !exiting
        && (!process.links().is_empty()
            || !process.monitors().is_empty()
            || !process.lt_monitors().is_empty())
    {
        let mut context = PrintMonitorContext { is_first: true };
        erts_printf_buf(to, b"Link list: [");
        for link in process.links().iter() {
            erts_printf_buf(to, context.prefix().as_bytes());
            print_t(to, link.other());
        }
        for mon in process.monitors().iter() {
            doit_print_monitor(to, mon, &mut context);
        }
        for mon in process.lt_monitors().iter() {
            doit_print_monitor(to, mon, &mut context);
        }
        erts_printf_buf(to, b"]\n");
    }

    // "and the dictionary"
    if !crash_dumping
        && !garbing
        && let Some(dictionary) = process.dictionary()
    {
        erts_printf_buf(to, b"Dictionary: ");
        erts_dictionary_dump(to, dictionary);
        erts_printf_buf(to, b"\n");
    }

    // "print the number of reductions etc"
    let heap = &process.heap.abi;
    erts_println!(to, "Reductions: {}", heap.reds);
    erts_println!(to, "Stack+heap: {}", heap.heap_sz);
    let old_words = |end: *mut u64, start: *mut u64| {
        if heap.old_heap.is_null() {
            0
        } else {
            (end as usize - start as usize) / 8
        }
    };
    erts_println!(to, "OldHeap: {}", old_words(heap.old_hend, heap.old_heap));
    erts_println!(
        to,
        "Heap unused: {}",
        (heap.hend as usize - heap.htop as usize) / 8
    );
    erts_println!(
        to,
        "OldHeap unused: {}",
        old_words(heap.old_hend, heap.old_htop)
    );
    erts_println!(to, "BinVHeap: {}", heap.off_heap.overhead);
    erts_println!(to, "OldBinVHeap: {}", heap.bin_old_vheap);
    erts_println!(
        to,
        "BinVHeap unused: {}",
        heap.bin_vheap_sz.wrapping_sub(heap.off_heap.overhead)
    );
    if heap.bin_old_vheap_sz >= heap.bin_old_vheap {
        erts_println!(
            to,
            "OldBinVHeap unused: {}",
            heap.bin_old_vheap_sz - heap.bin_old_vheap
        );
    } else {
        erts_printf_buf(to, b"OldBinVHeap unused: overflow\n");
    }
    let memory = p.with_main_held(|c_p| crate::erl_process_dump::erts_process_memory(c_p, true));
    erts_println!(to, "Memory: {memory}");

    if garbing {
        print_garb_info(to, process);
    }

    if crash_dumping {
        crate::natives::proc::erts_program_counter_info(to, process);
    } else {
        erts_printf_buf(to, b"Stack dump:\n");
        if !garbing {
            crate::natives::proc::erts_stack_dump(to, process);
        }
    }

    // "Display all states"
    erts_printf_buf(to, b"Internal State: ");
    crate::erl_process_dump::erts_dump_extended_process_state(to, state);

    drop(main_guard);
}

/// `print_garb_info(to, to_arg, p)`: the heap pointers of a process a scheduler is probably
/// collecting concurrently, written only into a crash dump.
// Port of erts/emulator/beam/break.c (print_garb_info), OTP-29.1.1.
fn print_garb_info(to: &mut impl Write, p: &crate::Process) {
    if !crate::erl_crash_dump::erts_is_crash_dumping() {
        return;
    }
    let abi = &p.heap.abi;
    // `%bpX`: the pointer as upper-case hex without a prefix.
    erts_println!(to, "New heap start: {:X}", abi.heap as usize);
    erts_println!(to, "New heap top: {:X}", abi.htop as usize);
    erts_println!(to, "Stack top: {:X}", abi.stop as usize);
    erts_println!(to, "Stack end: {:X}", abi.hend as usize);
    erts_println!(to, "Old heap start: {:X}", abi.old_heap as usize);
    erts_println!(to, "Old heap top: {:X}", abi.old_htop as usize);
    erts_println!(to, "Old heap end: {:X}", abi.old_hend as usize);
}

/// `erts_dictionary_dump(to, to_arg, pd)` of a non-DEBUG build: the dictionary tuples in
/// bucket order as one list.
// Port of erts/emulator/beam/erl_process_dict.c (erts_dictionary_dump), OTP-29.1.1.
fn erts_dictionary_dump(to: &mut impl Write, pd: &crate::natives::erl_process_dict::ProcDict) {
    erts_printf_buf(to, b"[");
    for (written, tuple) in pd.tuples().enumerate() {
        if written != 0 {
            erts_printf_buf(to, b",");
        }
        print_t(to, tuple);
    }
    erts_printf_buf(to, b"]");
}
