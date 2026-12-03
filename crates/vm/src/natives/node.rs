//! Halt and non-distributed node identity BIFs.
// Port of erts/emulator/beam/bif.c (halt_2) and dist.c (nodes_0/1/2, setnode_2,
// monitor_node_2/3), OTP-29.1.1.

use crate::process::Message;
use crate::{Process, Vm, VmError};
use arinsal_beamasm::ProcessHeader;
use arinsal_etf::BigInt;
use arinsal_etf::OwnedTerm;
use arinsal_sched::{ErtsSchedulerData, RunCtx};
use arinsal_term::{Term, TermBuilder, global_atoms, pflags};
use std::io::Write;

use crate::node_tables;

/// `erlang:halt/2`.
// Port of erts/emulator/beam/bif.c:4309 (halt_2), OTP-29.1.1.
pub(crate) extern "C" fn halt_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    crate::natives::bif::bif_sched::<2>(c_p, reg, i, |_vm, process, ctx, [code, options]| {
        halt(process, ctx, code, options)
    })
}

/// `erlang:nodes/0`: `nodes(visible)`.
// Port of erts/emulator/beam/dist.c:6240 (nodes_0), OTP-29.1.1.
pub(crate) extern "C" fn nodes_0(c_p: *mut ProcessHeader, _reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    crate::natives::bif::bif_ret(
        c_p,
        i,
        nodes(process, Term::atom(arinsal_term::atoms::VISIBLE), None),
    )
}

/// `erlang:nodes/2`.
// Port of erts/emulator/beam/dist.c (nodes_2), OTP-29.1.1.
pub(crate) extern "C" fn nodes_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let [types, options] = crate::bif_table::bif_args::<2>(reg);
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    crate::natives::bif::bif_ret(c_p, i, nodes(process, types, Some(options)))
}

fn setnode(
    process: &mut Process,
    esdp: &ErtsSchedulerData<Process>,
    name_term: Term,
    creation_term: Term,
) -> Result<Term, VmError> {
    // Port of erts/emulator/beam/dist.c:4978 (setnode_2), OTP-29.1.1.
    let creation_value = owned(creation_term)?;
    let mut creation = match &creation_value {
        OwnedTerm::Int(value) if (0..=u32::MAX as i64).contains(value) => *value as u32,
        OwnedTerm::BigInt(value) => value
            .to_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(badarg)?,
        _ => return Err(badarg()),
    };
    let sysname = name_term.as_atom().ok_or_else(badarg)?;
    let name = global_atoms().text(sysname).ok_or_else(badarg)?;
    if name == "nonode@nohost" || node_tables::is_alive() || !node_tables::is_node_name(name) {
        return Err(badarg());
    }
    let runtime = process.runtime;
    let net_kernel = runtime
        .reg
        .whereis_proc_str("net_kernel")
        .ok_or_else(badarg)?;
    let scheduler = runtime.scheduler()?;
    // erts_thr_progress_block() .. erts_thr_progress_unblock() (dist.c:5018,5058): no managed
    // thread reads the node identity while it changes.
    let mut success = false;
    let mut events = Vec::new();
    let me = process.self_pid().ok_or_else(badarg)?;
    esdp.with_thread_progress_blocked(|| {
        let exiting = scheduler
            .with_proc_state(net_kernel, |state| {
                state.load(std::sync::atomic::Ordering::Acquire) & arinsal_sched::psflg::EXITING
                    != 0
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
            let _ = crate::dist::send_nodes_monitor_events(scheduler, std::mem::take(&mut events));
        }
    });
    if !success {
        return Err(badarg());
    }
    Ok(Term::atom(arinsal_term::atoms::TRUE))
}

pub(crate) fn node(term: Term) -> Result<Term, VmError> {
    // Port of erts/emulator/beam/dist.c:6217 (node/1), OTP-29.1.1.
    let Some(identity) = term.identity() else {
        return Err(badarg());
    };
    let name = match identity {
        arinsal_term::Identity::Pid { node, .. }
        | arinsal_term::Identity::Port { node, .. }
        | arinsal_term::Identity::Ref { node, .. } => node,
    };
    if name == arinsal_term::atoms::NONAME {
        // A local pid carries the placeholder node; the local node name is published as an
        // atom word by `setnode/2`, so no table lock or name copy is needed.
        return Ok(local_node_term());
    }
    Ok(Term::atom(name))
}

fn nodes(process: &mut Process, types: Term, options: Option<Term>) -> Result<Term, VmError> {
    // Port of erts/emulator/beam/dist.c:6279 (nodes), OTP-29.1.1.
    let mut want_visible = false;
    let mut want_hidden = false;
    let mut want_known = false;
    let mut want_this = false;
    let mut add_type = |name: &str| -> Result<(), VmError> {
        match name {
            "visible" => want_visible = true,
            "hidden" => want_hidden = true,
            "known" => want_known = true,
            "connected" => {
                want_visible = true;
                want_hidden = true;
            }
            "this" => want_this = true,
            _ => return Err(badarg()),
        }
        Ok(())
    };
    if let Some(atom) = types.as_atom() {
        add_type(global_atoms().text(atom).ok_or_else(badarg)?)?;
    } else {
        let mut list = types;
        while list != Term::NIL {
            let cell = arinsal_term::raw::Cons::try_from(list).map_err(|_| badarg())?;
            let atom = cell.head().as_atom().ok_or_else(badarg)?;
            add_type(global_atoms().text(atom).ok_or_else(badarg)?)?;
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
        let options = owned(options)?;
        let OwnedTerm::Map(entries) = &options else {
            return Err(badarg());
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
                _ => return Err(badarg()),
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
        return Ok(Term::NIL);
    }
    {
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
            let mut random = || arinsal_sched::erts_sched_local_random(0);
            let info = builder
                .flatmap_from_pairs_with_random(&pairs, &mut random)
                .map_err(|_| badarg())?;
            result.push(builder.tuple(&[node, info]).map_err(|_| badarg())?);
        }
        builder.list_from_iter(result).map_err(|_| badarg())
    }
}

fn monitor_node(
    _vm: &mut Vm,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    node: Term,
    enabled: Term,
    options: Option<Term>,
) -> Result<Term, VmError> {
    // Port of erts/emulator/beam/dist.c:6468 (monitor_node), OTP-29.1.1.
    let OwnedTerm::Atom(name) = &owned(node)? else {
        return Err(badarg());
    };
    let enabled_term = owned(enabled)?;
    let enabled = match &enabled_term {
        OwnedTerm::Atom(value) if value == "true" => true,
        OwnedTerm::Atom(value) if value == "false" => false,
        _ => return Err(badarg()),
    };
    monitor_options(options)?;
    let mut tables = node_tables::lock();
    if name != "nonode@nohost" && !node_tables::is_alive() {
        return Err(notalive());
    }
    let immediate = tables.monitor(ctx.pid(), name.clone(), enabled);
    if enabled {
        // The process monitor tree is non-NULL; exit must walk the node table
        // (dist.c monitor_node, cleared from erts_continue_exit_process).
        if !process
            .runtime
            .publish_proc_flag(ctx.pid(), arinsal_sched::proc_flags::NODE_MON)
        {
            tables.monitor(ctx.pid(), name.clone(), false);
        }
    }
    drop(tables);
    if immediate {
        let mut heap = crate::ProcessHeapHandle(&mut process.heap);
        let mut builder = TermBuilder::new(&mut heap);
        let node = Term::atom(global_atoms().intern(name).unwrap());
        let down = builder
            .tuple(&[Term::atom(arinsal_term::atoms::NODEDOWN), node])
            .map_err(|_| badarg())?;
        ctx.send(ctx.pid(), Message::copy_from(down)?)
            .map_err(|error| VmError::Unsupported(format!("nodedown delivery: {error}")))?;
    }
    Ok(Term::atom(arinsal_term::atoms::TRUE))
}

fn monitor_options(options: Option<Term>) -> Result<(), VmError> {
    let Some(options) = options else {
        return Ok(());
    };
    let options = owned(options)?;
    let OwnedTerm::List { elems, tail } = &options else {
        return Err(badarg());
    };
    if **tail != OwnedTerm::Nil {
        return Err(badarg());
    }
    for option in elems {
        let OwnedTerm::Atom(option) = option else {
            return Err(badarg());
        };
        match option.as_str() {
            "allow_passive_connect" => {}
            _ => return Err(badarg()),
        }
    }
    Ok(())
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
pub(crate) extern "C" fn nodes_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    crate::natives::bif::bif_process(c_p, reg, i, |process, [types]| nodes(process, types, None))
}

/// `erlang:setnode/2`.
// Port of erts/emulator/beam/dist.c:4978 (setnode_2), OTP-29.1.1.
pub(crate) extern "C" fn setnode_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let [name, creation] = crate::bif_table::bif_args::<2>(reg);
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let result = arinsal_sched::erts_proc_sched_data(process, |process, esdp| {
        setnode(process, esdp, name, creation)
    })
    .expect("a BIF runs on a scheduler (erts_proc_sched_data asserts esdp)");
    crate::natives::bif::bif_ret(c_p, i, result)
}

/// `erlang:monitor_node/2`.
// Port of erts/emulator/beam/dist.c:6665 (monitor_node_2), OTP-29.1.1.
pub(crate) extern "C" fn monitor_node_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    crate::natives::bif::bif_sched(c_p, reg, i, |vm, process, ctx, [node, flag]| {
        monitor_node(vm, process, ctx, node, flag, None)
    })
}

/// `erlang:monitor_node/3`.
// Port of erts/emulator/beam/dist.c:6657 (monitor_node_3), OTP-29.1.1.
pub(crate) extern "C" fn monitor_node_3(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    crate::natives::bif::bif_sched(c_p, reg, i, |vm, process, ctx, [node, flag, options]| {
        monitor_node(vm, process, ctx, node, flag, Some(options))
    })
}

fn notalive() -> VmError {
    // Port of erts/emulator/beam/dist.c:6512 (monitor_node) and error.h:158 (EXC_NOTALIVE).
    VmError::Freason((14 << arinsal_term::exc::EXC_OFFSET) | arinsal_term::exc::EXC_ERROR)
}

fn halt(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    code: Term,
    options: Term,
) -> Result<Term, VmError> {
    // Port of erts/emulator/beam/bif.c:4309 (halt/2), OTP-29.1.1.
    let (flush, flush_timeout) = halt_options(process, options)?;
    let code = owned(code)?;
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
                    return Err(badarg());
                };
                let Ok(value) = u32::try_from(*value) else {
                    return Err(badarg());
                };
                let Some(character) = char::from_u32(value) else {
                    return Err(badarg());
                };
                text.push(character);
                if text.chars().count() > 1023 {
                    return Err(badarg());
                }
            }
            message = Some(text);
            1
        }
        _ => return Err(badarg()),
    };

    if let Some(text) = message {
        erts_exit_dump(&text);
    }
    if !flush {
        crate::erts_exit(status);
    }

    let runtime = process.runtime;
    let timeout = combined_flush_timeout(flush_timeout);
    let timeout = timeout.map(|ms| {
        (
            ms,
            halt_flush_timeout_callback as arinsal_sched::TimerCallback,
        )
    });
    let _ = ctx.begin_halt_with_start(
        status,
        timeout,
        super::nif::notify_halt,
        move |progress| crate::port::halt_reap_ports(runtime, progress),
        move |status| {
            super::nif::execute_late_on_halt();
            arinsal_drv::flush_async_exit();
            super::nif::wait_for_halt_calls();
            flush_stdio();
            crate::erts_exit(status);
        },
    );
    // bif.c:4355-4359: this process waits for the halt to terminate the runtime, suspended,
    // with a dummy trap to its own trap export.
    crate::suspend::suspend_self(process);
    crate::bif_traps::vbump_all_reds(process);
    let undefined = Term::atom(arinsal_term::atoms::UNDEFINED);
    Err(crate::natives::erl_bif_lists::bif_trap(
        crate::bif_table::trap_export(crate::bif_table::BIF_ERLANG_HALT_2),
        vec![undefined, undefined],
    ))
}

fn halt_options(process: &mut Process, options: Term) -> Result<(bool, Option<u32>), VmError> {
    let options = owned(options)?;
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
pub(crate) fn erts_exit_dump(text: &str) -> ! {
    let dump_path =
        write_halt_crash_dump(text).unwrap_or_else(|_| std::path::PathBuf::from("erl_crash.dump"));
    let _ = write!(
        std::io::stderr().lock(),
        "{text}\r\n\r\nCrash dump is being written to: {}...done\r\n",
        dump_path.display()
    );
    let _ = std::io::stderr().flush();
    crate::erts_exit(1)
}

fn write_halt_crash_dump(message: &str) -> std::io::Result<std::path::PathBuf> {
    let path = std::env::var_os("ERL_CRASH_DUMP")
        .filter(|path| !path.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("erl_crash.dump"));
    let mut dump = std::fs::File::create(&path)?;
    // Port of erts/emulator/beam/erl_crash_dump.c (dump header and slogan), OTP-29.1.1.
    writeln!(dump, "=erl_crash_dump:0.5")?;
    writeln!(dump, "Slogan: {message}")?;
    Ok(path)
}

fn owned(term: Term) -> Result<OwnedTerm, VmError> {
    arinsal_term::to_owned(term).map_err(|_| badarg())
}

fn flush_stdio() {
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
}

fn badarg() -> VmError {
    // Port of erts/emulator/beam/dist.c (setnode_2, monitor_node) and bif.c (halt_2):
    // BIF_ERROR(BIF_P, BADARG).
    VmError::Freason(arinsal_term::exc::EXC_BADARG)
}

fn badopt(process: &mut Process) -> VmError {
    // Port of erts/emulator/beam/bif.c:4395 (halt_2): p->fvalue = am_badopt;
    // BIF_ERROR(p, BADARG | EXF_HAS_EXT_INFO).
    process.heap.abi.exc.fvalue = crate::native_hooks::raw(Term::atom(arinsal_term::atoms::BADOPT));
    VmError::Freason(arinsal_term::exc::EXC_BADARG | arinsal_term::exc::EXF_HAS_EXT_INFO)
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
            let _ = sender.send(super::node(pid).map(|node| node.tagged_word()).ok());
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
        vm.load_bytes(&beam).unwrap();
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
