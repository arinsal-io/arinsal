//! Halt and non-distributed node identity BIFs.
// Port of erts/emulator/beam/bif.c (halt_2) and dist.c (nodes_0/1/2, setnode_2,
// monitor_node_2/3), OTP-29.1.1.

use crate::ErtsSchedulerData;
use crate::natives::bif::{badarg_ext, erts_bif_prep_error, erts_bif_prep_trap_ret};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::{Term, TermBuilder, atoms, exc, global_atoms, pflags};
use std::io::Write;

use crate::node_tables;

use arinsal_term::exc::EXC_NOTALIVE;

/// `erlang:halt/2`.
// Port of erts/emulator/beam/bif.c:4309 (halt_2), OTP-29.1.1.
pub(crate) extern "C" fn halt_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let [code, options] = crate::bif_table::bif_args::<2>(reg);
    halt(p, code, options).word()
}

/// `erlang:nodes/0`: `nodes(visible)`.
// Port of erts/emulator/beam/dist.c:6240 (nodes_0), OTP-29.1.1.
pub(crate) extern "C" fn nodes_0(c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    nodes(p, Term::atom(arinsal_term::atoms::VISIBLE), None).word()
}

/// `erlang:nodes/2`.
// Port of erts/emulator/beam/dist.c (nodes_2), OTP-29.1.1.
pub(crate) extern "C" fn nodes_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let [types, options] = crate::bif_table::bif_args::<2>(reg);
    let p = &mut crate::CP::bif_p(c_p);
    nodes(p, types, Some(options)).word()
}

fn setnode(
    p: &mut crate::CP<'_>,
    esdp: &ErtsSchedulerData,
    name_term: Term,
    creation_term: Term,
) -> Term {
    // Port of erts/emulator/beam/dist.c:4978 (setnode_2), OTP-29.1.1.
    let Some(mut creation) = term_to_uint32(creation_term) else {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    };
    let Some(sysname) = name_term.as_atom() else {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    };
    let Some(name) = global_atoms().text(sysname) else {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    };
    if name == "nonode@nohost" || node_tables::is_alive() || !node_tables::is_node_name(name) {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    }
    let Some(net_kernel) = crate::register::whereis_proc_str("net_kernel") else {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    };
    let Some(scheduler) = crate::erl_process::erts_scheduler_if_started() else {
        return erts_bif_prep_error(p, exc::EXC_UNDEF);
    };
    // erts_thr_progress_block() .. erts_thr_progress_unblock() (dist.c:5018,5058): no managed
    // thread reads the node identity while it changes.
    let mut success = false;
    let Some(me) = p.process().self_pid() else {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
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
        let mut set_distribution = |target: &mut crate::CP<'_>| {
            if exiting
                || crate::proc_create::raw::erts_psd_get::<node_tables::DistEntry>(
                    target.process().psd(),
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
            node_tables::set_this_node(sysname, creation);
            node_tables::set_alive(true);
            // F_DISTRIBUTION: the exit of net_kernel runs erts_do_net_exits (dist.c:5045) on
            // its dist entry, the new erts_this_dist_entry.
            target.heap_mut().set_flag(pflags::F_DISTRIBUTION, true);
            crate::proc_create::raw::erts_psd_set_dist_entry(
                target.psd_mut(),
                crate::proc_create::raw::ERTS_PSD_DIST_ENTRY,
                node_tables::erts_this_dist_entry(),
            );
            true
        };
        success = if net_kernel == me {
            set_distribution(p)
        } else {
            scheduler
                .try_with_task(net_kernel, |task| set_distribution(task))
                .unwrap_or(false)
        };
        if success {
            node_tables::send_nodes_mon_msgs(
                Term::atom(atoms::NODEUP),
                Term::atom(sysname),
                u32::MAX,
                Term::atom(atoms::VISIBLE),
                Term::NIL,
            );
        }
    });
    if !success {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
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

fn nodes(p: &mut crate::CP<'_>, types: Term, options: Option<Term>) -> Term {
    // Port of erts/emulator/beam/dist.c:6279 (nodes), OTP-29.1.1.
    let mut want_visible = false;
    let mut want_hidden = false;
    let mut want_known = false;
    let mut want_this = false;
    let mut add_type = |atom: arinsal_term::Atom| -> bool {
        match atom {
            atoms::VISIBLE => want_visible = true,
            atoms::HIDDEN => want_hidden = true,
            atoms::KNOWN => want_known = true,
            atoms::CONNECTED => {
                want_visible = true;
                want_hidden = true;
            }
            atoms::THIS => want_this = true,
            _ => return false,
        }
        true
    };
    if let Some(atom) = types.as_atom() {
        if !add_type(atom) {
            return erts_bif_prep_error(p, exc::EXC_BADARG);
        }
    } else {
        let mut list = types;
        while list != Term::NIL {
            let Some(cell) = arinsal_term::raw::Cons::list_val(list) else {
                return erts_bif_prep_error(p, exc::EXC_BADARG);
            };
            let Some(atom) = cell.head().as_atom() else {
                return erts_bif_prep_error(p, exc::EXC_BADARG);
            };
            if !add_type(atom) {
                return erts_bif_prep_error(p, exc::EXC_BADARG);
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
        let Ok(map) = arinsal_maps::checked_map(options) else {
            return erts_bif_prep_error(p, exc::EXC_BADARG);
        };
        let mut no_opts = 0;
        if let Some(value) = map.get(Term::atom(atoms::CONNECTION_ID)) {
            match value.as_atom() {
                Some(atoms::TRUE) => connection_id = true,
                Some(atoms::FALSE) => connection_id = false,
                _ => return erts_bif_prep_error(p, exc::EXC_BADARG),
            }
            no_opts += 1;
        }
        if let Some(value) = map.get(Term::atom(atoms::NODE_TYPE)) {
            match value.as_atom() {
                Some(atoms::TRUE) => node_type = true,
                Some(atoms::FALSE) => node_type = false,
                _ => return erts_bif_prep_error(p, exc::EXC_BADARG),
            }
            no_opts += 1;
        }
        if no_opts != map.size() {
            return erts_bif_prep_error(p, exc::EXC_BADARG);
        }
    }
    let tables = node_tables::lock();
    // erts allocates one temporary ErtsNodeInfo array after counting the matching entries.
    // The local node table does not keep per-kind counters, so reserve its maximum scan size
    // before the single pass instead of growing the temporary array as matches are found.
    let dist_entries = node_tables::dist_entries();
    let this_atom = arinsal_term::this_node().0;
    let mut entries = Vec::with_capacity(dist_entries.len() + usize::from(want_this));
    if want_this {
        entries.push((this_atom, node_tables::NodeKind::This, None));
    }
    for (sysname, dep) in dist_entries {
        if sysname == this_atom {
            continue;
        }
        let entry = dep.lock();
        if !entry.connected {
            if want_known {
                entries.push((sysname, node_tables::NodeKind::Known, None));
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
            entries.push((sysname, kind, Some(entry.connection_id)));
        }
    }
    drop(tables);
    if want_known {
        for (sysname, _creation) in arinsal_term::node_table_entries() {
            if sysname != atoms::NONAME && !entries.iter().any(|&(known, _, _)| known == sysname) {
                entries.push((sysname, node_tables::NodeKind::Known, None));
            }
        }
    }
    if entries.is_empty() {
        return Term::NIL;
    }
    let mut heap = crate::ProcessHeapHandle(p.heap_mut());
    let mut builder = TermBuilder::new(&mut heap);
    let mut result = Term::NIL;
    for (sysname, kind, cid) in entries.into_iter().rev() {
        let node = Term::atom(sysname);
        if options.is_none() {
            result = builder.cons(node, result);
            continue;
        }
        let mut pairs = [(Term::NIL, Term::NIL); 2];
        let mut len = 0;
        if connection_id {
            let cid_term = cid.map_or(Term::atom(atoms::UNDEFINED), |value| {
                Term::make_small(i64::from(value))
            });
            pairs[len] = (Term::atom(atoms::CONNECTION_ID), cid_term);
            len += 1;
        }
        if node_type {
            let value = match kind {
                node_tables::NodeKind::This => atoms::THIS,
                node_tables::NodeKind::Visible => atoms::VISIBLE,
                node_tables::NodeKind::Hidden => atoms::HIDDEN,
                node_tables::NodeKind::Known => atoms::KNOWN,
            };
            pairs[len] = (Term::atom(atoms::NODE_TYPE), Term::atom(value));
            len += 1;
        }
        let info = node_tables::bld_info_map(&mut builder, &mut pairs[..len]);
        let entry = builder.tuple2(node, info);
        result = builder.cons(entry, result);
    }
    result
}

fn monitor_node(p: &mut crate::CP<'_>, node: Term, enabled: Term, options: Term) -> Term {
    // Port of erts/emulator/beam/dist.c:6468 (monitor_node), OTP-29.1.1.
    use arinsal_term::atoms::{BADOPT, FALSE, TRUE};
    let mut async_connect = true;
    let mut tail = options;
    while let Some(cell) = arinsal_term::raw::Cons::list_val(tail) {
        if cell.head() != Term::atom(atoms::ALLOW_PASSIVE_CONNECT) {
            return badarg_ext(p, Term::atom(BADOPT));
        }
        async_connect = false;
        tail = cell.tail();
    }
    if tail != Term::NIL {
        return badarg_ext(p, Term::atom(BADOPT));
    }
    let Some(name) = node.as_atom() else {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    };
    if node != Term::atom(atoms::NONAME) && !node_tables::is_alive() {
        return erts_bif_prep_error(p, EXC_NOTALIVE);
    }
    match enabled.as_atom() {
        Some(FALSE) => p.monitors_mut().demonitor_node(node),
        Some(TRUE) => {
            let dep = node_tables::find_or_insert_dist_entry(name);
            if node != local_node_term() {
                // erts_dsig_prepare(&ctx, dep, p, ERTS_PROC_LOCK_MAIN, ERTS_DSP_RLOCK, 0, 0,
                // async_connect).
                let mut ctx = crate::dist::ErtsDSigSendContext::default();
                let (code, entry) = crate::dist::erts_dsig_prepare(
                    &mut ctx,
                    &dep,
                    Some(&mut *p),
                    crate::dist::DspLock::RLock,
                    false,
                    false,
                    async_connect,
                );
                match entry {
                    Some(entry) if async_connect || code == crate::dist::DsigPrep::Connected => {
                        let dist = entry.mld.as_ref().expect("prepared connection owns mld");
                        let caller = p.process().self_pid().expect("monitor_node has a pid");
                        p.monitors_mut().monitor_node(caller.into(), node, dist);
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
                        return erts_bif_prep_trap_ret(p, export, &[node, enabled, options]);
                    }
                }
            }
        }
        _ => return erts_bif_prep_error(p, exc::EXC_BADARG),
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
    let p = &mut crate::CP::bif_p(c_p);
    let [types] = crate::bif_table::bif_args::<1>(reg);
    nodes(p, types, None).word()
}

/// `erlang:setnode/2`.
// Port of erts/emulator/beam/dist.c:4978 (setnode_2), OTP-29.1.1.
pub(crate) extern "C" fn setnode_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let [name, creation] = crate::bif_table::bif_args::<2>(reg);
    let p = &mut crate::CP::bif_p(c_p);
    crate::erts_proc_sched_data(p, |p, esdp| setnode(p, esdp, name, creation))
        .expect("a BIF runs on a scheduler (erts_proc_sched_data asserts esdp)")
        .word()
}

/// `erlang:monitor_node/2`.
// Port of erts/emulator/beam/dist.c:6665 (monitor_node_2), OTP-29.1.1.
pub(crate) extern "C" fn monitor_node_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let [node, flag] = crate::bif_table::bif_args::<2>(reg);
    monitor_node(p, node, flag, Term::NIL).word()
}

/// `erlang:monitor_node/3`.
// Port of erts/emulator/beam/dist.c:6657 (monitor_node_3), OTP-29.1.1.
pub(crate) extern "C" fn monitor_node_3(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let [node, flag, options] = crate::bif_table::bif_args::<3>(reg);
    monitor_node(p, node, flag, options).word()
}

fn halt(p: &mut crate::CP<'_>, code: Term, options: Term) -> Term {
    // Port of erts/emulator/beam/bif.c:4309 (halt/2), OTP-29.1.1.
    let Some((flush, flush_timeout)) = halt_options(p, options) else {
        return Term::NON_VALUE;
    };
    let status = if let Some(masked) = term_to_uint_mask(code) {
        (masked & i32::MAX as u64) as i32
    } else if code == Term::atom(atoms::ABORT) {
        std::process::abort()
    } else if code == Term::NIL || arinsal_term::raw::Cons::list_val(code).is_some() {
        let Ok(text) = halt_slogan(code) else {
            return erts_bif_prep_error(p, exc::EXC_BADARG);
        };
        erts_exit_dump(&text);
    } else {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    };

    if !flush {
        crate::erts_exit(status);
    }

    let timeout = combined_flush_timeout(flush_timeout);
    let timeout = timeout.map(|ms| (ms, halt_flush_timeout_callback as crate::TimerCallback));
    crate::erts_proc_sched_data_ref(p.process(), |esdp| {
        crate::erts_halt(esdp, status, timeout);
    })
    .expect("halt runs on a scheduler");
    // bif.c:4355-4359: this process waits for the halt to terminate the runtime, suspended,
    // with a dummy trap to its own trap export.
    crate::suspend::suspend_self(p);
    crate::bif_traps::vbump_all_reds(p);
    let undefined = Term::atom(atoms::UNDEFINED);
    erts_bif_prep_trap_ret(
        p,
        crate::bif_table::trap_export(crate::bif_table::BIF_ERLANG_HALT_2),
        &[undefined, undefined],
    )
}

/// The option list of `halt/2`; `None` is its `BIF_ERROR`, with `p->freason` already set.
// Port of erts/emulator/beam/bif.c:4316-4344 (halt_2, option parsing), OTP-29.1.1.
fn halt_options(p: &mut crate::CP<'_>, options: Term) -> Option<(bool, Option<u32>)> {
    let mut flush = true;
    let mut flush_timeout = None;
    let mut optlist = options;
    while let Some(cell) = arinsal_term::raw::Cons::list_val(optlist) {
        let Ok(pair) = arinsal_term::raw::Tuple2::try_from(cell.head()) else {
            badopt(p);
            return None;
        };
        let (key, val) = pair.pair();
        match key.as_atom() {
            Some(atoms::FLUSH) => match val.as_atom() {
                Some(atoms::TRUE) => flush = true,
                Some(atoms::FALSE) => flush = false,
                _ => {
                    badopt(p);
                    return None;
                }
            },
            Some(atoms::FLUSH_TIMEOUT) => {
                let Some(timeout) = term_to_uint32(val) else {
                    badopt(p);
                    return None;
                };
                flush_timeout = Some(timeout);
            }
            _ => {
                badopt(p);
                return None;
            }
        }
        optlist = cell.tail();
    }
    if optlist != Term::NIL {
        badopt(p);
        return None;
    }
    Some((flush, flush_timeout))
}

/// `term_to_Uint32` on a 64-bit build: non-negative small integer truncated to `u32`.
// Port of erts/emulator/beam/big.c:3648 (term_to_Uint32), OTP-29.1.1.
fn term_to_uint32(term: Term) -> Option<u32> {
    term.as_small()
        .and_then(|value| (value >= 0).then_some(value as u32))
}

/// `term_to_Uint_mask`: non-negative integer truncated to its low machine word.
// Port of erts/emulator/beam/big.c:3545 (term_to_Uint_mask), OTP-29.1.1.
fn term_to_uint_mask(term: Term) -> Option<u64> {
    if let Some(value) = term.as_small() {
        return u64::try_from(value).ok();
    }
    arinsal_term::raw::with_bignum_digits(term, |digits, negative| {
        (!negative).then(|| digits.first().copied().unwrap_or(0))
    })?
}

/// Decode up to `HALT_MSG_SIZE` Unicode codepoints for `halt/2` crash dump slogans.
/// Returns `Err(())` for invalid lists or codepoints (`-1` in `erts_unicode_list_to_buf`), and
/// truncates at `HALT_MSG_SIZE` codepoints (`-2`), matching `bif.c:4377`.
// Port of erts/emulator/beam/utils.c:2862 (erts_unicode_list_to_buf), OTP-29.1.1.
fn halt_slogan(mut list: Term) -> Result<String, ()> {
    const HALT_MSG_SIZE: usize = 1023;
    let mut text = String::new();
    let mut remaining = HALT_MSG_SIZE;
    loop {
        if list == Term::NIL {
            return Ok(text);
        }
        let cell = arinsal_term::raw::Cons::list_val(list).ok_or(())?;
        if remaining == 0 {
            return Ok(text);
        }
        remaining -= 1;
        let codepoint = cell.head().as_small().ok_or(())?;
        let ch = u32::try_from(codepoint)
            .ok()
            .and_then(char::from_u32)
            .ok_or(())?;
        text.push(ch);
        list = cell.tail();
    }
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

fn badopt(p: &mut crate::CP<'_>) -> Term {
    // Port of erts/emulator/beam/bif.c:4395 (halt_2): p->fvalue = am_badopt;
    // BIF_ERROR(p, BADARG | EXF_HAS_EXT_INFO).
    p.heap_mut().abi.exc.fvalue = crate::native_hooks::raw(Term::atom(arinsal_term::atoms::BADOPT));
    erts_bif_prep_error(p, exc::EXC_BADARG | exc::EXF_HAS_EXT_INFO)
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
     safe(fun() -> nodes(this, #{connection_id => false, node_type => false}) end),
     safe(fun() -> nodes(this, #{connection_id => true, node_type => true}) end),
     safe(fun() -> nodes(visible, #{connection_id => true}) end), safe(fun() -> erlang:is_alive() end), safe(fun() -> erlang:get_cookie() end), safe(fun() -> erlang:get_cookie(node()) end),
     badarg(fun() -> nodes(foo) end),
     badarg(fun() -> nodes([foo]) end),
     badarg(fun() -> nodes(visible, not_a_map) end),
     badarg(fun() -> nodes(visible, #{bad => true}) end),
     badarg(fun() -> nodes(visible, #{connection_id => bad}) end),
     badarg(fun() -> nodes(visible, #{node_type => bad}) end),
     badarg(fun() -> erlang:halt(-1) end),
     badarg(fun() -> erlang:halt(-(1 bsl 100)) end),
     badarg(fun() -> erlang:halt(make_ref()) end),
     badarg(fun() -> erlang:halt([$a | $b]) end),
     badarg(fun() -> erlang:halt([16#D800]) end),
     badarg(fun() -> erlang:halt([16#110000]) end),
     badarg(fun() -> erlang:halt([atom]) end),
     badarg(fun() -> erlang:halt(0, not_a_list) end),
     badarg(fun() -> erlang:halt(0, [{flush, true} | tail]) end),
     badarg(fun() -> erlang:halt(0, [bad]) end),
     badarg(fun() -> erlang:halt(0, [{flush, bad}]) end),
     badarg(fun() -> erlang:halt(0, [{flush, true, extra}]) end),
     badarg(fun() -> erlang:halt(0, [{flush_timeout, -1}]) end),
     badarg(fun() -> erlang:halt(0, [{flush_timeout, 1 bsl 59}]) end),
     badarg(fun() -> erlang:halt(0, [{flush_timeout, 1 bsl 100}]) end),
     badarg(fun() -> erlang:halt(3, [{unknown, true}]) end),
     badarg(fun() -> erlang:setnode(make_ref(), 0) end),
     badarg(fun() -> erlang:setnode('a@b', -1) end),
     badarg(fun() -> erlang:setnode('a@b', 1 bsl 59) end),
     badarg(fun() -> erlang:setnode('a@b', 1 bsl 100) end),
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
        let mut process = crate::boot::test_empty_process();
        let raw = super::nodes_0(
            std::ptr::from_mut::<crate::Process>(&mut process).cast(),
            std::ptr::null_mut(),
            0,
        );
        assert_ne!(raw, arinsal_term::THE_NON_VALUE);
        let actual = arinsal_term::to_owned(crate::native_hooks::from_raw(raw)).unwrap();
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
    }
}
