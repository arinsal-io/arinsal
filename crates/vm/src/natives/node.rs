//! Halt and non-distributed node identity BIFs.
// Port of erts/emulator/beam/bif.c (halt_2) and dist.c (nodes_0/1/2, setnode_2,
// monitor_node_2/3), OTP-29.1.1.

use crate::natives::bif::{badarg_ext, erts_bif_prep_error, erts_bif_prep_trap_ret};
use crate::{ErtsSchedulerData, Process};
use arinsal_beamasm::ProcessHeader;
use arinsal_etf::BigInt;
use arinsal_etf::OwnedTerm;
use arinsal_term::{Term, TermBuilder, exc, global_atoms, pflags};
use std::io::Write;

use crate::node_tables;

/// `EXC_NOTALIVE` (error.h:158): exit code 14 (`notalive`).
// Port of erts/emulator/beam/error.h:158 (EXC_NOTALIVE), OTP-29.1.1.
const EXC_NOTALIVE: u64 = (14 << exc::EXC_OFFSET) | exc::EXC_ERROR;

/// `erlang:halt/2`.
// Port of erts/emulator/beam/bif.c:4309 (halt_2), OTP-29.1.1.
pub(crate) extern "C" fn halt_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let [code, options] = crate::bif_table::bif_args::<2>(reg);
    halt(process, code, options).word()
}

/// `erlang:nodes/0`: `nodes(visible)`.
// Port of erts/emulator/beam/dist.c:6240 (nodes_0), OTP-29.1.1.
pub(crate) extern "C" fn nodes_0(c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    nodes(process, Term::atom(arinsal_term::atoms::VISIBLE), None).word()
}

/// `erlang:nodes/2`.
// Port of erts/emulator/beam/dist.c (nodes_2), OTP-29.1.1.
pub(crate) extern "C" fn nodes_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let [types, options] = crate::bif_table::bif_args::<2>(reg);
    let process = crate::proc_create::raw::process_from_header(c_p);
    nodes(process, types, Some(options)).word()
}

fn setnode(
    process: &mut Process,
    esdp: &ErtsSchedulerData,
    name_term: Term,
    creation_term: Term,
) -> Term {
    // Port of erts/emulator/beam/dist.c:4978 (setnode_2), OTP-29.1.1.
    let Some(creation_value) = owned(creation_term) else {
        return erts_bif_prep_error(process, exc::EXC_BADARG);
    };
    let Some(mut creation) = (match &creation_value {
        OwnedTerm::Int(value) if (0..=u32::MAX as i64).contains(value) => Some(*value as u32),
        OwnedTerm::BigInt(value) => value.to_u64().and_then(|n| u32::try_from(n).ok()),
        _ => None,
    }) else {
        return erts_bif_prep_error(process, exc::EXC_BADARG);
    };
    let Some(sysname) = name_term.as_atom() else {
        return erts_bif_prep_error(process, exc::EXC_BADARG);
    };
    let Some(name) = global_atoms().text(sysname) else {
        return erts_bif_prep_error(process, exc::EXC_BADARG);
    };
    if name == "nonode@nohost" || node_tables::is_alive() || !node_tables::is_node_name(name) {
        return erts_bif_prep_error(process, exc::EXC_BADARG);
    }
    let runtime = process.runtime;
    let Some(net_kernel) = crate::register::whereis_proc_str("net_kernel") else {
        return erts_bif_prep_error(process, exc::EXC_BADARG);
    };
    let Ok(scheduler) = runtime.scheduler() else {
        return erts_bif_prep_error(process, exc::EXC_UNDEF);
    };
    // erts_thr_progress_block() .. erts_thr_progress_unblock() (dist.c:5018,5058): no managed
    // thread reads the node identity while it changes.
    let mut success = false;
    let mut events = Vec::new();
    let Some(me) = process.self_pid() else {
        return erts_bif_prep_error(process, exc::EXC_BADARG);
    };
    esdp.with_thread_progress_blocked(|| {
        let exiting = scheduler
            .with_proc_state(net_kernel, |state| {
                state.load(std::sync::atomic::Ordering::Acquire) & crate::psflg::EXITING != 0
            })
            .unwrap_or(true);
        // `net_kernel->flags` with net_kernel's locks held (dist.c:5043-5046): the caller's own
        // flags when net_kernel calls, else net_kernel's under its main lock (free while thread
        // progress is blocked).
        // `!ERTS_PROC_IS_EXITING(net_kernel) && !ERTS_PROC_GET_DIST_ENTRY(net_kernel)`.
        let mut set_distribution = |target: &mut Process| {
            if exiting
                || crate::proc_create::raw::erts_psd_get::<node_tables::DistEntry>(
                    &target.psd,
                    crate::proc_create::raw::ERTS_PSD_DIST_ENTRY,
                )
                .is_some()
            {
                return false;
            }
            // Port of dist.c:5024-5035 (setnode_2): avoid reusing a creation while external
            // identifiers for that incarnation still exist.
            loop {
                creation = creation.max(4);
                match arinsal_term::find_node_refc(sysname, creation) {
                    None | Some(0) => break,
                    Some(_) => creation = creation.wrapping_add(1),
                }
            }
            node_tables::inc_no_nodes();
            node_tables::set_this_node(name.to_owned(), creation);
            node_tables::set_alive(true);
            events =
                node_tables::NodeTables::nodes_monitor_events("nodeup", name, u32::MAX, true, None);
            // F_DISTRIBUTION: the exit of net_kernel runs erts_do_net_exits (dist.c:5045) on
            // its dist entry, the new erts_this_dist_entry.
            target.heap.set_flag(pflags::F_DISTRIBUTION, true);
            crate::proc_create::raw::erts_psd_set_dist_entry(
                &mut target.psd,
                crate::proc_create::raw::ERTS_PSD_DIST_ENTRY,
                node_tables::erts_this_dist_entry(),
            );
            true
        };
        success = if net_kernel == me {
            set_distribution(process)
        } else {
            scheduler
                .try_with_task(net_kernel, |task| set_distribution(task))
                .unwrap_or(false)
        };
        if success {
            let _ = crate::dist::send_nodes_monitor_events(std::mem::take(&mut events));
        }
    });
    if !success {
        return erts_bif_prep_error(process, exc::EXC_BADARG);
    }
    Term::atom(arinsal_term::atoms::TRUE)
}

pub(crate) fn node(term: Term) -> Option<Term> {
    // Port of erts/emulator/beam/dist.c:6217 (node/1), OTP-29.1.1.
    let identity = term.identity()?;
    let name = match identity {
        arinsal_term::Identity::Pid { node, .. }
        | arinsal_term::Identity::Port { node, .. }
        | arinsal_term::Identity::Ref { node, .. } => node,
    };
    if name == arinsal_term::atoms::NONAME {
        // A local pid carries the placeholder node; the local node name is published as an
        // atom word by `setnode/2`, so no table lock or name copy is needed.
        return Some(local_node_term());
    }
    Some(Term::atom(name))
}

fn nodes(process: &mut Process, types: Term, options: Option<Term>) -> Term {
    // Port of erts/emulator/beam/dist.c:6279 (nodes), OTP-29.1.1.
    let mut want_visible = false;
    let mut want_hidden = false;
    let mut want_known = false;
    let mut want_this = false;
    let mut add_type = |name: &str| -> bool {
        match name {
            "visible" => want_visible = true,
            "hidden" => want_hidden = true,
            "known" => want_known = true,
            "connected" => {
                want_visible = true;
                want_hidden = true;
            }
            "this" => want_this = true,
            _ => return false,
        }
        true
    };
    if let Some(atom) = types.as_atom() {
        let Some(name) = global_atoms().text(atom) else {
            return erts_bif_prep_error(process, exc::EXC_BADARG);
        };
        if !add_type(name) {
            return erts_bif_prep_error(process, exc::EXC_BADARG);
        }
    } else {
        let mut list = types;
        while list != Term::NIL {
            let Ok(cell) = arinsal_term::raw::Cons::try_from(list) else {
                return erts_bif_prep_error(process, exc::EXC_BADARG);
            };
            let Some(name) = cell.head().as_atom().and_then(|a| global_atoms().text(a)) else {
                return erts_bif_prep_error(process, exc::EXC_BADARG);
            };
            if !add_type(name) {
                return erts_bif_prep_error(process, exc::EXC_BADARG);
            }
            list = cell.tail();
        }
    }
    if want_known {
        want_visible = true;
        want_hidden = true;
        want_this = true;
    }
    let mut connection_id = false;
    let mut node_type = false;
    if let Some(options) = options {
        let Some(OwnedTerm::Map(ref entries)) = owned(options) else {
            return erts_bif_prep_error(process, exc::EXC_BADARG);
        };
        for (key, value) in entries {
            match (key, value) {
                (OwnedTerm::Atom(name), OwnedTerm::Atom(value))
                    if name == "connection_id" && (value == "true" || value == "false") =>
                {
                    connection_id = value == "true";
                }
                (OwnedTerm::Atom(name), OwnedTerm::Atom(value))
                    if name == "node_type" && (value == "true" || value == "false") =>
                {
                    node_type = value == "true";
                }
                _ => return erts_bif_prep_error(process, exc::EXC_BADARG),
            }
        }
    }
    let tables = node_tables::lock();
    // erts allocates one temporary ErtsNodeInfo array after counting the matching entries.
    // The local node table does not keep per-kind counters, so reserve its maximum scan size
    // before the single pass instead of growing the temporary array as matches are found.
    let dist_entries = node_tables::dist_entries();
    let mut entries = Vec::with_capacity(dist_entries.len() + usize::from(want_this));
    if want_this {
        entries.push((
            crate::node_tables::this_node().0.to_owned(),
            node_tables::NodeKind::This,
            None,
        ));
    }
    for (_, dep) in dist_entries {
        let entry = dep.lock();
        if entry.name == crate::node_tables::this_node().0 {
            continue;
        }
        if !entry.connected {
            if want_known {
                entries.push((entry.name.clone(), node_tables::NodeKind::Known, None));
            }
            continue;
        }
        let kind = if entry.visible {
            node_tables::NodeKind::Visible
        } else {
            node_tables::NodeKind::Hidden
        };
        if (kind == node_tables::NodeKind::Visible && want_visible)
            || (kind == node_tables::NodeKind::Hidden && want_hidden)
        {
            entries.push((entry.name.clone(), kind, Some(entry.connection_id)));
        }
    }
    drop(tables);
    if want_known {
        for (sysname, _creation) in arinsal_term::node_table_entries() {
            let Some(name) = global_atoms().text(sysname) else {
                continue;
            };
            if name != "nonode@nohost" && !entries.iter().any(|(known, _, _)| known == name) {
                entries.push((name.to_owned(), node_tables::NodeKind::Known, None));
            }
        }
    }
    if entries.is_empty() {
        return Term::NIL;
    }
    let built = {
        let mut heap = crate::ProcessHeapHandle(&mut process.heap);
        let mut builder = TermBuilder::new(&mut heap);
        let mut result = Vec::with_capacity(entries.len());
        for (name, kind, cid) in entries {
            let node = Term::atom(global_atoms().intern(&name).unwrap());
            if options.is_none() {
                result.push(node);
                continue;
            }
            let mut pairs = Vec::new();
            if connection_id {
                pairs.push((
                    Term::atom(arinsal_term::atoms::CONNECTION_ID),
                    cid.map(|value| {
                        Term::small(i64::from(value))
                            .unwrap_or_else(|| Term::atom(arinsal_term::atoms::UNDEFINED))
                    })
                    .unwrap_or_else(|| Term::atom(arinsal_term::atoms::UNDEFINED)),
                ));
            }
            if node_type {
                let value = match kind {
                    node_tables::NodeKind::This => "this",
                    node_tables::NodeKind::Visible => "visible",
                    node_tables::NodeKind::Hidden => "hidden",
                    node_tables::NodeKind::Known => "known",
                };
                pairs.push((
                    Term::atom(arinsal_term::atoms::NODE_TYPE),
                    crate::atom_cache::put(value),
                ));
            }
            let mut random = || crate::erts_sched_local_random(0);
            let Ok(info) = builder.flatmap_from_pairs_with_random(&pairs, &mut random) else {
                return erts_bif_prep_error(process, exc::EXC_BADARG);
            };
            let Ok(entry) = builder.tuple(&[node, info]) else {
                return erts_bif_prep_error(process, exc::EXC_BADARG);
            };
            result.push(entry);
        }
        builder.list_from_iter(result).ok()
    };
    built.unwrap_or_else(|| erts_bif_prep_error(process, exc::EXC_BADARG))
}

fn monitor_node(process: &mut Process, node: Term, enabled: Term, options: Term) -> Term {
    // Port of erts/emulator/beam/dist.c:6468 (monitor_node), OTP-29.1.1.
    use arinsal_term::atoms::{BADOPT, FALSE, TRUE};
    let mut async_connect = true;
    let mut tail = options;
    while let Ok(cell) = arinsal_term::raw::Cons::try_from(tail) {
        if cell.head() != crate::atom_cache::put("allow_passive_connect") {
            return badarg_ext(process, Term::atom(BADOPT));
        }
        async_connect = false;
        tail = cell.tail();
    }
    if tail != Term::NIL {
        return badarg_ext(process, Term::atom(BADOPT));
    }
    let Some(name) = node.as_atom() else {
        return erts_bif_prep_error(process, exc::EXC_BADARG);
    };
    if node != crate::atom_cache::put("nonode@nohost") && !node_tables::is_alive() {
        return erts_bif_prep_error(process, EXC_NOTALIVE);
    }
    match enabled.as_atom() {
        Some(FALSE) => process.monitors.demonitor_node(node),
        Some(TRUE) => {
            let dep = node_tables::find_or_insert_dist_entry_atom(name);
            if node != local_node_term() {
                let prepared =
                    match crate::dist::dsig_prepare_locked(process, &dep, async_connect, true) {
                        Ok(prepared) => prepared,
                        Err(freason) => return erts_bif_prep_error(process, freason),
                    };
                match prepared {
                    Ok(entry)
                        if async_connect || entry.state == node_tables::ConnState::Connected =>
                    {
                        let dist = entry.mld.as_ref().expect("prepared connection owns mld");
                        let caller = process.self_pid().expect("monitor_node has a pid");
                        process.monitors.monitor_node(caller.into(), node, dist);
                    }
                    _ => {
                        let export = crate::export::erts_export_get_or_make_stub(
                            crate::atom_cache::put("erlang")
                                .as_atom()
                                .expect("module atom"),
                            crate::atom_cache::put("dmonitor_node")
                                .as_atom()
                                .expect("function atom"),
                            3,
                        );
                        return erts_bif_prep_trap_ret(process, export, &[node, enabled, options]);
                    }
                }
            }
        }
        _ => return erts_bif_prep_error(process, exc::EXC_BADARG),
    }
    Term::atom(TRUE)
}

fn local_node_term() -> Term {
    // Port of erts/emulator/beam/dist.c:6217 and bif.c (node_0, `erts_this_node->sysname`),
    // OTP-29.1.1: read through `erts_this_node` without the node table lock.
    Term::atom(arinsal_term::this_node().0)
}

/// `erlang:node/0`. The light-BIF pointer calls this; it does not enter the executor.
pub(crate) fn node_0_term() -> Term {
    local_node_term()
}

/// `erlang:nodes/1`.
// Port of erts/emulator/beam/dist.c:6245 (nodes_1), OTP-29.1.1.
pub(crate) extern "C" fn nodes_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let [types] = crate::bif_table::bif_args::<1>(reg);
    nodes(process, types, None).word()
}

/// `erlang:setnode/2`.
// Port of erts/emulator/beam/dist.c:4978 (setnode_2), OTP-29.1.1.
pub(crate) extern "C" fn setnode_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let [name, creation] = crate::bif_table::bif_args::<2>(reg);
    let process = crate::proc_create::raw::process_from_header(c_p);
    crate::erts_proc_sched_data(process, |process, esdp| {
        setnode(process, esdp, name, creation)
    })
    .expect("a BIF runs on a scheduler (erts_proc_sched_data asserts esdp)")
    .word()
}

/// `erlang:monitor_node/2`.
// Port of erts/emulator/beam/dist.c:6665 (monitor_node_2), OTP-29.1.1.
pub(crate) extern "C" fn monitor_node_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let [node, flag] = crate::bif_table::bif_args::<2>(reg);
    monitor_node(process, node, flag, Term::NIL).word()
}

/// `erlang:monitor_node/3`.
// Port of erts/emulator/beam/dist.c:6657 (monitor_node_3), OTP-29.1.1.
pub(crate) extern "C" fn monitor_node_3(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let [node, flag, options] = crate::bif_table::bif_args::<3>(reg);
    monitor_node(process, node, flag, options).word()
}

fn halt(process: &mut Process, code: Term, options: Term) -> Term {
    // Port of erts/emulator/beam/bif.c:4309 (halt/2), OTP-29.1.1.
    let (flush, flush_timeout) = match halt_options(process, options) {
        Ok(opts) => opts,
        Err(freason) => return erts_bif_prep_error(process, freason),
    };
    let Some(code) = owned(code) else {
        return erts_bif_prep_error(process, exc::EXC_BADARG);
    };
    let mut message = None;
    let status = match &code {
        OwnedTerm::Int(value) if *value >= 0 => (*value as u64 & i32::MAX as u64) as i32,
        OwnedTerm::BigInt(value) if !value.is_negative() => mask_exit_code(value),
        OwnedTerm::Atom(name) if name == "abort" => std::process::abort(),
        OwnedTerm::Nil => {
            message = Some(String::new());
            1
        }
        OwnedTerm::List { elems, tail } if **tail == OwnedTerm::Nil => {
            let mut text = String::new();
            for item in elems {
                let OwnedTerm::Int(value) = item else {
                    return erts_bif_prep_error(process, exc::EXC_BADARG);
                };
                let Ok(value) = u32::try_from(*value) else {
                    return erts_bif_prep_error(process, exc::EXC_BADARG);
                };
                let Some(character) = char::from_u32(value) else {
                    return erts_bif_prep_error(process, exc::EXC_BADARG);
                };
                text.push(character);
                if text.chars().count() > 1023 {
                    return erts_bif_prep_error(process, exc::EXC_BADARG);
                }
            }
            message = Some(text);
            1
        }
        _ => return erts_bif_prep_error(process, exc::EXC_BADARG),
    };

    if let Some(text) = message {
        erts_exit_dump(&text);
    }
    if !flush {
        crate::erts_exit(status);
    }

    let timeout = combined_flush_timeout(flush_timeout);
    let timeout = timeout.map(|ms| (ms, halt_flush_timeout_callback as crate::TimerCallback));
    crate::erts_proc_sched_data_ref(process, |esdp| {
        crate::erts_halt(esdp, status, timeout);
    })
    .expect("halt runs on a scheduler");
    // bif.c:4355-4359: this process waits for the halt to terminate the runtime, suspended,
    // with a dummy trap to its own trap export.
    crate::suspend::suspend_self(process);
    crate::bif_traps::vbump_all_reds(process);
    let undefined = Term::atom(arinsal_term::atoms::UNDEFINED);
    erts_bif_prep_trap_ret(
        process,
        crate::bif_table::trap_export(crate::bif_table::BIF_ERLANG_HALT_2),
        &[undefined, undefined],
    )
}

fn halt_options(process: &mut Process, options: Term) -> Result<(bool, Option<u32>), u64> {
    let Some(options) = owned(options) else {
        return Err(exc::EXC_BADARG);
    };
    let (elems, tail) = match &options {
        OwnedTerm::Nil => return Ok((true, None)),
        OwnedTerm::List { elems, tail } => (elems, tail),
        _ => return Err(badopt(process)),
    };
    if **tail != OwnedTerm::Nil {
        return Err(badopt(process));
    }
    let mut flush = true;
    let mut flush_timeout = None;
    for option in elems {
        let OwnedTerm::Tuple(parts) = option else {
            return Err(badopt(process));
        };
        if parts.len() != 2 {
            return Err(badopt(process));
        }
        match (&parts[0], &parts[1]) {
            (OwnedTerm::Atom(name), OwnedTerm::Atom(value))
                if name == "flush" && value == "true" =>
            {
                flush = true
            }
            (OwnedTerm::Atom(name), OwnedTerm::Atom(value))
                if name == "flush" && value == "false" =>
            {
                flush = false
            }
            (OwnedTerm::Atom(name), OwnedTerm::Int(value))
                if name == "flush_timeout" && (0..=u32::MAX as i64).contains(value) =>
            {
                flush_timeout = Some(*value as u32)
            }
            (OwnedTerm::Atom(name), OwnedTerm::BigInt(value)) if name == "flush_timeout" => {
                flush_timeout = Some(
                    value
                        .to_u64()
                        .and_then(|n| u32::try_from(n).ok())
                        .ok_or_else(|| badopt(process))?,
                )
            }
            _ => return Err(badopt(process)),
        }
    }
    Ok((flush, flush_timeout))
}

fn mask_exit_code(value: &BigInt) -> i32 {
    (value.digits().first().copied().unwrap_or(0) as u32 & i32::MAX as u32) as i32
}

fn combined_flush_timeout(option: Option<u32>) -> Option<u64> {
    let command_line = arinsal_args::active_emulator_flags()
        .ignored
        .into_iter()
        .find(|flag| flag.name == "+zhft")
        .and_then(|flag| flag.value)
        .and_then(|value| value.parse::<u64>().ok());
    [command_line, option.map(u64::from)]
        .into_iter()
        .flatten()
        .min()
}

/// `erts_halt_flush_timeout_callback(arg)`.
fn halt_flush_timeout_callback(_arg: usize) {
    // Port of erts/emulator/beam/erl_init.c:2771 (flush-timeout exit), OTP-29.1.1.
    crate::erts_exit(255);
}

/// `erts_exit(ERTS_DUMP_EXIT, ...)`: write the slogan and a crash dump, then end the node.
// Port of erts/emulator/beam/erl_init.c (erts_exit_vv with ERTS_DUMP_EXIT), OTP-29.1.1.
pub(crate) fn erts_exit_dump(text: &(impl AsRef<[u8]> + ?Sized)) -> ! {
    let text = text.as_ref();
    let dump_path =
        write_halt_crash_dump(text).unwrap_or_else(|_| std::path::PathBuf::from("erl_crash.dump"));
    let mut stderr = std::io::stderr().lock();
    let _ = stderr.write_all(text);
    let _ = write!(
        stderr,
        "\r\n\r\nCrash dump is being written to: {}...done\r\n",
        dump_path.display()
    );
    let _ = stderr.flush();
    drop(stderr);
    crate::erts_exit(1)
}

fn write_halt_crash_dump(message: &[u8]) -> std::io::Result<std::path::PathBuf> {
    let path = std::env::var_os("ERL_CRASH_DUMP")
        .filter(|path| !path.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("erl_crash.dump"));
    let mut dump = std::fs::File::create(&path)?;
    // Port of erts/emulator/beam/erl_crash_dump.c (dump header and slogan), OTP-29.1.1.
    dump.write_all(b"=erl_crash_dump:0.5\nSlogan: ")?;
    dump.write_all(message)?;
    dump.write_all(b"\n")?;
    Ok(path)
}

fn owned(term: Term) -> Option<OwnedTerm> {
    arinsal_term::to_owned(term).ok()
}

fn badopt(process: &mut Process) -> u64 {
    // Port of erts/emulator/beam/bif.c:4395 (halt_2): p->fvalue = am_badopt;
    // BIF_ERROR(p, BADARG | EXF_HAS_EXT_INFO).
    process.heap.abi.exc.fvalue = crate::native_hooks::raw(Term::atom(arinsal_term::atoms::BADOPT));
    exc::EXC_BADARG | exc::EXF_HAS_EXT_INFO
}

#[cfg(test)]
mod tests {
    use arinsal_difftest::{CallResult, RefErl};

    const SOURCE: &str = r#"
-module(node_native_diff).
-export([run/0]).
run() ->
    {safe(fun() -> node() end), safe(fun() -> node(self()) end), safe(fun() -> node(make_ref()) end), safe(fun() -> port_node() end),
     safe(fun() -> nodes() end), safe(fun() -> nodes(visible) end), safe(fun() -> nodes(known) end),
     safe(fun() -> nodes([], #{}) end), safe(fun() -> nodes(this, #{}) end),
     safe(fun() -> nodes(this, #{node_type => true}) end),
     safe(fun() -> nodes(this, #{connection_id => true}) end),
     safe(fun() -> nodes(visible, #{connection_id => true}) end), safe(fun() -> erlang:is_alive() end), safe(fun() -> erlang:get_cookie() end), safe(fun() -> erlang:get_cookie(node()) end),
     badarg(fun() -> nodes(foo) end),
     badarg(fun() -> nodes([foo]) end),
     badarg(fun() -> nodes(visible, #{bad => true}) end),
     badarg(fun() -> erlang:halt(-1) end),
     badarg(fun() -> erlang:halt(3, [{unknown, true}]) end),
     badarg(fun() -> erlang:setnode(make_ref(), 0) end),
     badarg(fun() -> erlang:monitor_node(make_ref(), true) end),
     caught(fun() -> erlang:monitor_node('remote@node', true) end),
     badarg(fun() -> erlang:set_cookie(node(), abc) end),
     badarg(fun() -> node(foo) end)}.
port_node() -> P = open_port({spawn, "true"}, []), N = node(P), port_close(P), N.
safe(F) -> try F() catch error:badarg -> badarg end.
badarg(F) -> try F() of _ -> unexpected catch error:badarg -> badarg end.
caught(F) -> try F() of V -> {ok, V} catch error:R -> {error, R} end.
"#;

    #[test]
    fn node_of_a_local_pid_does_not_wait_for_the_node_table_lock() {
        let _node = crate::boot::test_node();
        let pid = arinsal_term::Term::pid(1, 0).expect("pid in range");
        let _ = arinsal_term::this_node();
        let held = crate::node_tables::lock();
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _ = sender.send(super::node(pid).map(|node| node.tagged_word()));
        });
        let answer = receiver.recv_timeout(std::time::Duration::from_secs(5));
        drop(held);
        worker.join().unwrap();
        assert!(
            matches!(answer, Ok(Some(_))),
            "node/1 blocked on the node table lock"
        );
    }

    #[test]
    fn node_distribution_bifs_match_otp_29_on_scheduler() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping node BIF differential test");
            return;
        };
        let beam = reference
            .compile_named("node_native_diff", SOURCE, &[])
            .unwrap();
        reference.load("node_native_diff", &beam).unwrap();
        let expected = reference.call("node_native_diff", "run", &[]);
        let mut vm = crate::boot::test_node();
        crate::fixture_code::load(&mut vm, &beam).unwrap();
        let actual = vm
            .eval_scheduled("node_native_diff", "run", &[], 2)
            .unwrap();
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
    }

    #[test]
    fn nodes_0_table_body_matches_erts() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping nodes/0 table differential");
            return;
        };
        let expected = reference.call("erlang", "nodes", &[]);
        let mut process = crate::Process::new(crate::boot::test_runtime());
        let raw = super::nodes_0(
            std::ptr::from_mut(&mut process).cast(),
            std::ptr::null_mut(),
            0,
        );
        assert_ne!(raw, arinsal_term::THE_NON_VALUE);
        let actual = arinsal_term::to_owned(crate::native_hooks::from_raw(raw)).unwrap();
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
    }
}
