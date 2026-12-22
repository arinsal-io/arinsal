//! Port information for `port_info/1,2` terms and the crash dump / `system_info(procs)` report:
//! `make_port_info_term`, `print_port_info` and its state and task flag dumps.
// Port of erts/emulator/beam/io.c, OTP-29.1.1.

use super::*;

// Port of erts/emulator/beam/io.c:4768 (make_port_info_term), OTP-29.1.1.
pub(in crate::port) fn make_port_info_term<H: HeapAlloc + ?Sized>(
    mut heap: Option<&mut H>,
    words: &mut usize,
    handle: Port,
    item: Option<Term>,
    registered_name: Option<arinsal_term::Atom>,
) -> Option<Term> {
    if let Some(item) = item {
        let key = global_atoms().text(item.as_atom()?);
        return bld_port_info(heap, words, handle, key, registered_name);
    }
    // erl_port.h (ERTS_PORT_INFO_1_ITEMS): registered_name must come first.
    const ITEMS: [&str; 8] = [
        "registered_name",
        "name",
        "links",
        "id",
        "connected",
        "input",
        "output",
        "os_pid",
    ];
    let start = usize::from(registered_name.is_none());
    let mut values = [Term::NIL; ITEMS.len()];
    for (value, key) in values[start..].iter_mut().zip(&ITEMS[start..]) {
        *value = bld_port_info(heap.as_deref_mut(), words, handle, key, registered_name)?;
    }
    if let Some(heap) = heap {
        Some(TermBuilder::new(heap).list_from_slice(&values[start..]))
    } else {
        *words += 2 * (ITEMS.len() - start);
        Some(Term::NIL)
    }
}

/// Whether port fields may be read without the port lock: the crash dump and the
/// `system_info(procs)` report read them while every managed thread is blocked.
pub(in crate::port) fn erts_port_info_blocked() -> bool {
    crate::erl_crash_dump::erts_is_crash_dumping()
        || arinsal_thr_progress::erts_thr_progress_is_blocking()
}

/// `dump_port_state(to, arg, state)`.
// Port of erts/emulator/beam/io.c (dump_port_state), OTP-29.1.1.
pub(in crate::port) fn dump_port_state(to: &mut impl std::io::Write, state: u32) {
    use crate::drv::*;
    erts_printf_buf(to, b"State:");
    let mut unknown = false;
    let mut delim = ' ';
    let mut rest = state;
    while rest != 0 {
        let chk = rest.isolate_lowest_one();
        rest &= !chk;
        let s = match chk {
            SFLG_CONNECTED => "CONNECTED",
            SFLG_EXITING => "EXITING",
            SFLG_DISTRIBUTION => "DISTR",
            SFLG_BINARY_IO => "BINARY_IO",
            SFLG_SOFT_EOF => "SOFT_EOF",
            SFLG_CLOSING => "CLOSING",
            SFLG_SEND_CLOSED => "SEND_CLOSED",
            SFLG_LINEBUF_IO => "LINEBUF_IO",
            SFLG_FREE => "FREE",
            SFLG_INITIALIZING => "INITIALIZING",
            SFLG_PORT_SPECIFIC_LOCK => "PORT_LOCK",
            SFLG_INVALID => "INVALID",
            SFLG_HALT => "HALT",
            #[cfg(debug_assertions)]
            SFLG_PORT_DEBUG => "DEBUG",
            _ => {
                unknown = true;
                continue;
            }
        };
        erts_print!(to, "{delim}{s}");
        delim = '|';
    }
    if unknown || state == 0 {
        erts_println!(to, "{delim}0x{state:x}");
    } else {
        erts_printf_buf(to, b"\n");
    }
}

/// `dump_port_task_flags(to, arg, p)`.
// Port of erts/emulator/beam/io.c (dump_port_task_flags), OTP-29.1.1.
pub(in crate::port) fn dump_port_task_flags(to: &mut impl std::io::Write, p: Port) {
    use crate::drv::port_task::*;
    let mut flags = p.sched_flags();
    // An event in the port's input slot is a task in erts.
    if flags & PTS_FLG_HAVE_INPUT != 0 {
        flags = (flags & !PTS_FLG_HAVE_INPUT) | PTS_FLG_HAVE_TASKS;
    }
    if flags == 0 {
        return;
    }
    erts_printf_buf(to, b"Task Flags:");
    let mut unknown = 0;
    let mut delim = ' ';
    while flags != 0 {
        let chk = flags.isolate_lowest_one();
        flags &= !chk;
        let s = match chk {
            PTS_FLG_IN_RUNQ => "IN_RUNQ",
            PTS_FLG_EXEC => "EXEC",
            PTS_FLG_HAVE_TASKS => "HAVE_TASKS",
            PTS_FLG_EXIT => "EXIT",
            PTS_FLG_BUSY_PORT => "BUSY_PORT",
            PTS_FLG_BUSY_PORT_Q => "BUSY_Q",
            PTS_FLG_CHK_UNSET_BUSY_PORT_Q => "CHK_UNSET_BUSY_Q",
            PTS_FLG_HAVE_BUSY_TASKS => "BUSY_TASKS",
            PTS_FLG_HAVE_NS_TASKS => "NS_TASKS",
            PTS_FLG_PARALLELISM => "PARALLELISM",
            PTS_FLG_FORCE_SCHED => "FORCE_SCHED",
            PTS_FLG_EXITING => "EXITING",
            PTS_FLG_EXEC_IMM => "EXEC_IMM",
            _ => {
                unknown |= chk;
                continue;
            }
        };
        erts_print!(to, "{delim}{s}");
        delim = '|';
    }
    if unknown != 0 {
        erts_println!(to, "{delim}UNKNOWN(0x{unknown:x})");
    } else {
        erts_printf_buf(to, b"\n");
    }
}

/// `print_port_info(p, to, arg)`: the `=port` section of a live port.
// Port of erts/emulator/beam/io.c (print_port_info), OTP-29.1.1.
pub(crate) fn print_port_info(p: Port, to: &mut impl std::io::Write) {
    use crate::monitor_link::node_type::MONITOR_RESOURCE;
    let print = |to: &mut dyn std::io::Write, term: Term| {
        erts_printf_buf(to, &crate::erl_printf::printf_t(term, -1));
    };
    let state = p.port_state();
    if state & crate::drv::SFLGS_DEAD != 0 {
        return;
    }
    let locked = p.lock().is_locked() || erts_port_info_blocked();

    erts_printf_buf(to, b"=port:");
    print(to, p.id());
    erts_printf_buf(to, b"\n");
    dump_port_state(to, state);
    dump_port_task_flags(to, p);
    erts_println!(to, "Slot: {}", internal_port_index(p.id()));
    if state & crate::drv::SFLG_CONNECTED != 0 {
        erts_printf_buf(to, b"Connected: ");
        print(to, p.owner_pid().into());
        erts_printf_buf(to, b"\n");
    }

    p.links().with_lc(locked, |links| {
        if !links.is_empty() {
            erts_printf_buf(to, b"Links: ");
            for link in links.iter() {
                // prt_one_lnk
                print(to, link.other());
            }
            erts_printf_buf(to, b"\n");
        }
    });
    let have_monitors = p.monitors().with_lc(locked, |m| !m.is_empty())
        || p.lt_monitors().with_lc(locked, |m| !m.is_empty());
    if have_monitors {
        erts_printf_buf(to, b"Monitors: ");
        // prt_one_monitor
        let prt_one_monitor = |to: &mut dyn std::io::Write,
                               mon: arinsal_term::monitor_link::MonitorRef<
            '_,
            MonitorInfo,
            OriginMonitor,
        >| {
            if mon.kind() == MONITOR_RESOURCE && mon.is_target() {
                erts_print!(to, "({:#018x},", mon.resource().as_ptr() as usize);
            } else {
                erts_printf_buf(to, b"(");
                print(to, mon.other());
                erts_printf_buf(to, b",");
            }
            print(to, mon.reference_term());
            erts_printf_buf(to, b")");
        };
        p.monitors().with_lc(locked, |monitors| {
            for mon in monitors.iter() {
                prt_one_monitor(to, mon);
            }
        });
        p.lt_monitors().with_lc(locked, |monitors| {
            for mon in monitors.iter() {
                prt_one_monitor(to, mon);
            }
        });
        erts_printf_buf(to, b"\n");
    }
    // `p->suspended` is read without `sched.mtx`: every thread that changes it is blocked.
    p.locked_suspended(erts_port_info_blocked(), |suspended| {
        if !suspended.is_empty() {
            erts_printf_buf(to, b"Suspended: ");
            // erts_proclist_dump
            for plp in suspended.iter() {
                print(to, crate::erts_proclist_pid(plp).into());
            }
            erts_printf_buf(to, b"\n");
        }
    });

    if let Some(name) = p.registered_atom() {
        erts_printf_buf(to, b"Registered as: ");
        print(to, Term::atom(name));
        erts_printf_buf(to, b"\n");
    }

    let drv = p.drv_ptr();
    let kind = if drv == crate::drv::io::fd_driver() {
        "Port is UNIX fd not opened by emulator"
    } else if drv == crate::drv::io::spawn_driver() {
        "Port controls external process"
    } else if drv == crate::drv::io::forker_driver() {
        "Port controls forker process"
    } else {
        "Port controls linked-in driver"
    };
    erts_print!(to, "{kind}: ");
    erts_printf_buf(to, p.command_name());
    erts_printf_buf(to, b"\n");
    erts_println!(to, "Input: {}", p.bytes_in());
    erts_println!(to, "Output: {}", p.bytes_out());
    erts_println!(to, "Queue: {}", p.driver_sizeq());
    let port_data = p.f_data().read();
    if port_data != Term::atom(arinsal_term::atoms::UNDEFINED) {
        erts_printf_buf(to, b"Port Data: ");
        print(to, port_data);
        erts_printf_buf(to, b"\n");
    }
}
