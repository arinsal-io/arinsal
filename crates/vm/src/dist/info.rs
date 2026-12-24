//! Text output of the distribution state: connections, monitors, links, nodes and the
//! processes suspended on a connection.
//!
//! Port of erts/emulator/beam/dist.c (info_dist_entry, distribution_info,
//! erts_dist_print_procs_suspended_on_de) and erl_node_tables.c (erts_print_node_info),
//! OTP-29.1.1.

use crate::monitor_link::MonLnkDist;
use crate::node_tables;
use arinsal_term::Term;

/// `info_dist_entry(to, arg, dep, visible, connected)`: one entry of `distribution_info`.
// Port of erts/emulator/beam/dist.c (info_dist_entry), OTP-29.1.1.
fn info_dist_entry(
    to: &mut impl std::io::Write,
    dep: &node_tables::DistEntry,
    visible: bool,
    connected: bool,
) -> libc::c_int {
    use crate::erl_printf::{erts_printf_buf, erts_println, printf_t};
    let header = if visible && connected {
        "=visible_node:"
    } else if connected {
        "=hidden_node:"
    } else {
        "=not_connected:"
    };
    // dist_entry_channel_no(dep): atom_val(dep->sysname).
    erts_println!(to, "{header}{}", dep.sysname.0);
    let sysname = printf_t(Term::atom(dep.sysname), -1);
    let cid = dep.cid();
    if connected && cid == Term::NIL {
        erts_printf_buf(
            to,
            b"Error: Not connected node still registered as connected:",
        );
        erts_printf_buf(to, &sysname);
        erts_printf_buf(to, b"\n");
        return 0;
    }
    if !connected && cid != Term::NIL {
        erts_printf_buf(to, b"Error: Connected node not registered as connected:");
        erts_printf_buf(to, &sysname);
        erts_printf_buf(to, b"\n");
        return 0;
    }
    erts_printf_buf(to, b"Name: ");
    erts_printf_buf(to, &sysname);
    erts_printf_buf(to, b"\n");
    // erts reads `dep->mld` with no lock.
    let mld = dep.rw_unlocked().mld.as_deref();
    if !connected && cid == Term::NIL {
        if mld.is_some() {
            erts_printf_buf(to, b"Error: Got links/monitors to not connected node:");
            erts_printf_buf(to, &sysname);
            erts_printf_buf(to, b"\n");
        }
        return 0;
    }
    erts_printf_buf(to, b"Controller: ");
    erts_printf_buf(to, &printf_t(cid, -1));
    erts_printf_buf(to, b"\n");
    erts_print_node_info(to, dep.sysname);
    if let Some(mld) = mld {
        print_monitor_info(to, mld);
        print_link_info(to, mld);
    }
    0
}

/// `print_monitor_info(to, arg, dep)`: `doit_print_monitor_info` on each monitor half the
/// connection holds.
// Port of erts/emulator/beam/dist.c (print_monitor_info, doit_print_monitor_info), OTP-29.1.1.
fn print_monitor_info(to: &mut impl std::io::Write, mld: &MonLnkDist) {
    use crate::erl_printf::{erts_printf_buf, printf_t};
    use crate::proc_create::{MonitorInfo, OriginMonitor};
    mld.monitors_foreach::<MonitorInfo, OriginMonitor, ()>(|mon| {
        if !mon.is_target() {
            erts_printf_buf(to, b"Remotely monitored by: ");
            erts_printf_buf(to, &printf_t(mon.other(), -1));
            erts_printf_buf(to, b" ");
            erts_printf_buf(to, &printf_t(mon.watcher(), -1));
            erts_printf_buf(to, b"\n");
        } else {
            erts_printf_buf(to, b"Remote monitoring: ");
            erts_printf_buf(to, &printf_t(mon.other(), -1));
            erts_printf_buf(to, b" ");
            match mon.port_name() {
                Some(name) => {
                    erts_printf_buf(to, b"{");
                    erts_printf_buf(to, &printf_t(Term::atom(name), -1));
                    erts_printf_buf(to, b", ");
                    let nodename = arinsal_term::Atom(mon.dist().nodename());
                    erts_printf_buf(to, &printf_t(Term::atom(nodename), -1));
                    erts_printf_buf(to, b"}\n");
                }
                None => {
                    erts_printf_buf(to, &printf_t(mon.target(), -1));
                    erts_printf_buf(to, b"\n");
                }
            }
        }
    });
}

/// `print_link_info(to, arg, dep)`: `doit_print_link_info` on each link half the connection
/// holds.
// Port of erts/emulator/beam/dist.c (print_link_info, doit_print_link_info), OTP-29.1.1.
fn print_link_info(to: &mut impl std::io::Write, mld: &MonLnkDist) {
    use crate::erl_printf::{erts_printf_buf, printf_t};
    mld.links_foreach(|lnk| {
        erts_printf_buf(to, b"Remote link: ");
        erts_printf_buf(to, &printf_t(lnk.other_half_item(), -1));
        erts_printf_buf(to, b" ");
        erts_printf_buf(to, &printf_t(lnk.other(), -1));
        erts_printf_buf(to, b"\n");
    });
}

/// `erts_print_node_info(to, arg, sysname, NULL, NULL)`: the creations of the node table
/// entries named `sysname`.
// Port of erts/emulator/beam/erl_node_tables.c (erts_print_node_info, print_node), OTP-29.1.1.
fn erts_print_node_info(to: &mut impl std::io::Write, sysname: arinsal_term::Atom) {
    use crate::erl_printf::{erts_print, erts_printf_buf};
    let mut no_sysname = 0;
    for (name, creation) in arinsal_term::node_table_entries() {
        if name == sysname {
            if no_sysname == 0 {
                erts_printf_buf(to, b"Creation:");
            }
            erts_print!(to, " {creation}");
            no_sysname += 1;
        }
    }
    if no_sysname != 0 {
        erts_printf_buf(to, b"\n");
    }
}

/// `distribution_info(to, arg)`: `erlang:system_info(dist)`, the connected, pending and
/// not-connected entries walked on the dist table lists.
// Port of erts/emulator/beam/dist.c (distribution_info), OTP-29.1.1.
pub(crate) fn distribution_info(to: &mut impl std::io::Write) -> libc::c_int {
    use crate::erl_printf::{erts_printf_buf, printf_t};
    use node_tables::DeList;
    let this_dep = node_tables::erts_this_dist_entry();
    let (this, _) = arinsal_term::this_node();
    erts_printf_buf(to, b"=node:");
    erts_printf_buf(to, &printf_t(Term::atom(this), -1));
    erts_printf_buf(to, b"\n");
    if this == arinsal_term::atoms::NONAME {
        erts_printf_buf(to, b"=no_distribution\n");
        return 0;
    }
    // erts walks the lists with no lock: the crash dump and `system_info(dist)` both run with
    // every other managed thread blocked.
    let table = node_tables::erts_dist_table_read(false);
    table.walk(DeList::Visible, |dep| {
        info_dist_entry(to, dep, true, true);
    });
    table.walk(DeList::Hidden, |dep| {
        info_dist_entry(to, dep, false, true);
    });
    table.walk(DeList::Pending, |dep| {
        info_dist_entry(to, dep, false, false);
    });
    table.walk(DeList::NotConnected, |dep| {
        if !std::ptr::eq(this_dep, dep) {
            info_dist_entry(to, dep, false, false);
        }
    });
    0
}

/// `print_suspended_on_de(to, to_arg, dep)`: the processes suspended on the entries of one
/// list that are held by pointer, which are the FREE ones (`!is_internal_pid(curr->u.pid)`).
// Port of erts/emulator/beam/dist.c (print_suspended_on_de), OTP-29.1.1.
fn print_suspended_on_de(
    to: &mut impl std::io::Write,
    tables: &node_tables::DistTables,
    list: node_tables::DeList,
) {
    tables.walk(list, |dep| {
        for curr in dep.out_queue_blocked().suspended.iter() {
            if let crate::erl_process::proc_list::ErtsProcListU::P(p) = &curr.u {
                crate::r#break::print_process_info(to, p.ptr(), 0);
            }
        }
    });
}

/// `erts_dist_print_procs_suspended_on_de(to, to_arg)`: hidden entries, then visible ones,
/// walked with no dist lock: the caller (break.c process_info) blocks thread progress or
/// crash dumps.
// Port of erts/emulator/beam/dist.c (erts_dist_print_procs_suspended_on_de), OTP-29.1.1.
pub(crate) fn erts_dist_print_procs_suspended_on_de(to: &mut impl std::io::Write) {
    let tables = node_tables::erts_dist_table_read(false);
    print_suspended_on_de(to, &tables, node_tables::DeList::Hidden);
    print_suspended_on_de(to, &tables, node_tables::DeList::Visible);
}
