//! ETS BIFs whose storage and access policy belong to the scheduled runtime.
// Port of erts/emulator/beam/erl_db.c, OTP-29.1.1.

use crate::proc_create::EtsInsert;
use crate::process::Message;
use crate::{Process, VmError};
use arinsal_ets::match_spec::MatchDialect;
use arinsal_ets::match_spec::MatchProgram;
use arinsal_ets::{
    EtsError, Heir, Protection, Table, TableOptions, TableType, Tid, WriteConcurrency,
};
use arinsal_sched::{ERTS_PROC_LOCK_MAIN, ERTS_PROC_LOCK_STATUS, ErtsThrPrgrLaterOp, Pid, RunCtx};
use arinsal_term::{
    HeapAlloc, MagicBin, ProcessHeap, Term, TermBuilder, TermKind, copy_term, global_atoms,
};
use std::collections::HashMap;
use std::ops::ControlFlow;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering as AtomicOrdering};
use std::time::{SystemTime, UNIX_EPOCH};

static ETS_REVERSE_EXPORT: std::sync::OnceLock<arinsal_term::ExportEntry> =
    std::sync::OnceLock::new();

/// Initialize the ETS reverse continuation export.
// Port of erts/emulator/beam/erl_db_tree.c (db_initialize_tree), OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    crate::bif_traps::init_hidden_export(
        &ETS_REVERSE_EXPORT,
        "ets",
        "reverse",
        3,
        crate::bif_table::bif!(crate::natives::erl_db::ets_reverse_3),
    );
}

pub(crate) fn ets_reverse_export() -> &'static arinsal_term::ExportEntry {
    ETS_REVERSE_EXPORT
        .get()
        .expect("ets reverse trap initialized")
}

// Only atoms of the static erts table: interning others here would give them
// indices erts does not (erts creates e.g. `safe_fixed` only when it is used).
pub(crate) static ETS_ATOMS: LazyLock<HashMap<&'static str, arinsal_term::Atom>> =
    LazyLock::new(|| {
        [
            "badarg",
            "system_limit",
            "function_clause",
            "named_table",
            "access",
            "already_exists",
            "badkey",
            "default",
            "not_owner",
            "owner",
            "keypos",
            "position",
            "set",
            "ordered_set",
            "bag",
            "duplicate_bag",
            "private",
            "protected",
            "public",
            "compressed",
            "binary",
            "keypos",
            "read_concurrency",
            "write_concurrency",
            "debug_hash_fixed_number_of_locks",
            "auto",
            "heir",
            "none",
            "decentralized_counters",
            "undefined",
            "nonode@nohost",
            "ok",
            "table",
            "trace",
            "$end_of_table",
            "ETS-TRANSFER",
            "id",
            "name",
            "type",
            "table_type",
            "protection",
            "size",
            "memory",
            "node",
            "true",
            "false",
        ]
        .into_iter()
        .map(|name| (name, global_atoms().intern(name).expect("built-in atom")))
        .collect()
    });

/// `p->flags & F_ETS_SUPER_USER` of the calling process (db_get_table_aux).
#[inline(always)]
pub(crate) fn ets_super_user(process: &Process) -> bool {
    process
        .heap
        .has_flag(arinsal_term::pflags::F_ETS_SUPER_USER)
}

#[inline]
fn boolean_term(value: bool) -> Term {
    Term::atom(if value {
        arinsal_term::atoms::TRUE
    } else {
        arinsal_term::atoms::FALSE
    })
}

/// A BIF that sends or traps was called without a scheduler context; the direct path never
/// routes those, so this only guards the invariant.
fn needs_context() -> VmError {
    VmError::Unsupported("ETS BIF needs the scheduler context".into())
}

/// Initialize a table, link it on the caller's scheduler and owner lists, and publish its name.
// Port of erts/emulator/beam/erl_db.c (ets_new_2), OTP-29.1.1.
pub(crate) fn ets_new_2(
    process: &mut Process,
    esdp: &arinsal_sched::ErtsSchedulerData<Process>,
    name: Term,
    mut options: Term,
) -> Result<Term, VmError> {
    use arinsal_term::atoms;
    let rt = process.runtime.ok_or_else(badarg)?;
    let caller_pid = process.self_pid().ok_or_else(badarg)?;
    let mut opts = TableOptions {
        name: name.as_atom().ok_or_else(badarg)?,
        named_table: false,
        table_type: TableType::Set,
        keypos: 1,
        protection: Protection::Protected,
        owner: caller_pid.to_term().ok_or_else(badarg)?,
        heir: None,
        read_concurrency: false,
        write_concurrency: WriteConcurrency::Disabled,
        decentralized_counters: false,
        compressed: false,
    };
    let mut decentralized_counters = None;
    let mut heir = None;
    while let Some((option, tail)) = list_next(options) {
        match option.as_atom() {
            Some(atoms::NAMED_TABLE) => opts.named_table = true,
            Some(atoms::SET | atoms::PROTECTED) => {}
            Some(atoms::ORDERED_SET) => {
                opts.table_type = TableType::OrderedSet;
                opts.decentralized_counters = true;
            }
            Some(atoms::BAG) => opts.table_type = TableType::Bag,
            Some(atoms::DUPLICATE_BAG) => opts.table_type = TableType::DuplicateBag,
            Some(atoms::PRIVATE) => opts.protection = Protection::Private,
            Some(atoms::PUBLIC) => opts.protection = Protection::Public,
            Some(atoms::COMPRESSED) => opts.compressed = true,
            _ => {
                let pair = tuple_items(option).ok_or_else(badarg)?;
                match pair.as_slice() {
                    [key, value] if key.as_atom() == ETS_ATOMS.get("keypos").copied() => {
                        opts.keypos = position(*value)
                            .filter(|position| *position > 0)
                            .ok_or_else(badarg)?;
                    }
                    [key, value] if key.as_atom() == ETS_ATOMS.get("read_concurrency").copied() => {
                        opts.read_concurrency = boolean(*value)?;
                    }
                    [key, value]
                        if key.as_atom() == ETS_ATOMS.get("write_concurrency").copied() =>
                    {
                        opts.write_concurrency = match value.as_atom() {
                            Some(atoms::TRUE) => {
                                if opts.table_type != TableType::OrderedSet {
                                    opts.decentralized_counters = false;
                                }
                                WriteConcurrency::Enabled
                            }
                            Some(atoms::FALSE) => WriteConcurrency::Disabled,
                            Some(atom) if Some(atom) == ETS_ATOMS.get("auto").copied() => {
                                opts.decentralized_counters = true;
                                WriteConcurrency::Auto
                            }
                            _ => {
                                let fixed = tuple_items(*value).ok_or_else(badarg)?;
                                let [option, count] = fixed.as_slice() else {
                                    return Err(badarg());
                                };
                                if option.as_atom()
                                    != ETS_ATOMS.get("debug_hash_fixed_number_of_locks").copied()
                                {
                                    return Err(badarg());
                                }
                                let count = count
                                    .as_small()
                                    .filter(|count| (1..=32_768).contains(count))
                                    .ok_or_else(badarg)?
                                    as usize;
                                opts.decentralized_counters = true;
                                // erl_db_hash.c rounds the lock array down to a power of two.
                                WriteConcurrency::Fixed(
                                    1 << (usize::BITS - 1 - count.leading_zeros()),
                                )
                            }
                        };
                        // Port of erl_db.c (ets_new_2) and erl_db_util.h (DB_LOCK_FREE),
                        // OTP-29.1.1. One normal scheduler selects the unfine-locked table.
                        if esdp.scheduler_count() == 1 {
                            opts.write_concurrency = WriteConcurrency::Disabled;
                        }
                    }
                    [key, value] if key.as_atom() == ETS_ATOMS.get("heir").copied() => {
                        heir = if *value == Term::atom(atoms::NONE) {
                            None
                        } else {
                            Some((Pid::from_term(*value).ok_or_else(badarg)?, *value, None))
                        };
                    }
                    [key, value, gift] if key.as_atom() == ETS_ATOMS.get("heir").copied() => {
                        heir = Some((
                            Pid::from_term(*value).ok_or_else(badarg)?,
                            *value,
                            Some(*gift),
                        ));
                    }
                    [key, value]
                        if key.as_atom() == ETS_ATOMS.get("decentralized_counters").copied() =>
                    {
                        decentralized_counters = Some(boolean(*value)?);
                    }
                    _ => return Err(badarg()),
                }
            }
        }
        options = tail;
    }
    if options != Term::NIL {
        return Err(badarg());
    }
    if let Some(enabled) = decentralized_counters {
        opts.decentralized_counters = enabled;
    }
    if let Some((heir_pid, pid, gift)) = heir
        && let Some(started_interval) = rt.scheduler()?.heir_started_interval(heir_pid)
    {
        opts.heir = Some(Heir {
            started_interval,
            pid,
            data: gift.unwrap_or(Term::atom(atoms::UNDEFINED)),
            transfer: gift.is_some(),
        });
    }

    let data = arinsal_sched::erts_sched_registers(esdp);
    let mut state = data.ets_all.borrow_mut();
    let refn = esdp.erts_sched_make_ref_in_array();
    let tid = RunCtx::with_current(esdp, |ctx| {
        let tid = rt.ets.write().unwrap().create_with_magic_ref_numbers(
            &data.ets_tables,
            &mut state.tab,
            opts,
            refn,
            |table, save| {
                with_owned_tables(ctx, ERTS_PROC_LOCK_MAIN, caller_pid, 0, |first| {
                    if save {
                        arinsal_ets::Db::save_owned_table(first, table)
                    } else {
                        arinsal_ets::Db::delete_owned_table(first, table)
                    }
                })
                .expect("the creating process holds MAIN and is alive")
            },
        )?;
        ctx.exit_flags()
            .fetch_or(arinsal_sched::proc_flags::USING_DB, AtomicOrdering::Relaxed);
        Ok(tid)
    })
    .expect("ets:new runs in the process scheduler slice")
    .map_err(|error| match error {
        EtsError::NameTaken => badarg_cause(&mut process.heap, "already_exists"),
        error => err(&mut process.heap, error),
    })?;
    if opts.named_table {
        Ok(name)
    } else {
        Ok(tid.to_term(&mut arinsal_term::ProcessHeapHandle(&mut process.heap)))
    }
}

/// The target MAIN lock precedes `db_lock`; `ets_give_away_3` then takes each owner STATUS lock
/// while changing the intrusive owner list.
// Port of erts/emulator/beam/erl_db.c (ets_give_away_3), OTP-29.1.1.
pub(crate) fn ets_give_away(
    process: &mut Process,
    ctx: &mut RunCtx<'_, Process>,
    target: Term,
    new_owner: Term,
    gift: Term,
) -> Result<Term, VmError> {
    let runtime = process.runtime.ok_or_else(badarg)?;
    let caller = direct_caller(process).ok_or_else(badarg)?;
    let caller_pid = ctx.pid();
    let group = ctx.esdp().no() - 1;
    let give = |process: &mut Process, recipient: Option<&mut RunCtx<'_, Process>>| {
        with_table(process, target, |shared, name, process| {
            let mut table = shared.write();
            let access = db_check_access(shared, &table, process, name, true);
            if access == Err(EtsError::Busy) {
                continue_busy_table(process, &mut table, group);
            }
            access?;
            let recipient = recipient.ok_or(EtsError::BadArg)?;
            if table.options.owner != caller {
                return Err(EtsError::BadArgCause("not_owner"));
            }
            if new_owner == caller {
                return Err(EtsError::BadArgCause("owner"));
            }
            let to = recipient.pid();
            transfer_owned_table_locked(
                runtime,
                recipient,
                shared,
                table,
                (caller_pid, 0),
                (to, new_owner, None),
                None,
            )?;
            send_ets_transfer_message(recipient, shared, caller, gift)?;
            Ok(Term::atom(arinsal_term::atoms::TRUE))
        })
    };
    let result = if let Some(to) = Pid::from_term(new_owner) {
        match ctx.erts_pid2proc_opt(
            ERTS_PROC_LOCK_MAIN,
            to,
            ERTS_PROC_LOCK_MAIN,
            0,
            |_, recipient| give(process, Some(recipient)),
        ) {
            Ok(result) => result,
            Err(_) => give(process, None),
        }
    } else {
        give(process, None)
    };
    result.map_err(|error| err(&mut process.heap, error))
}

// Port of erts/emulator/beam/erl_db.c (send_ets_transfer_message), OTP-29.1.1.
fn send_ets_transfer_message(
    recipient: &RunCtx<'_, Process>,
    table: &arinsal_ets::TableLock,
    caller: Term,
    gift: Term,
) -> Result<(), EtsError> {
    let named = table.options().named_table;
    let words = 5 + if named { 0 } else { 3 } + arinsal_term::size_object(gift);
    let mut heap = arinsal_term::message::MessageHeapBlock::with_words(words);
    let tid = if named {
        Term::atom(table.name())
    } else {
        table.tid().to_term(&mut heap)
    };
    let gift = copy_term(gift, &mut heap)?;
    let message = TermBuilder::new(&mut heap).tuple(&[
        Term::atom(arinsal_term::atoms::ETS_TRANSFER),
        tid,
        caller,
        gift,
    ])?;
    arinsal_sched::erts_send_message(
        recipient.esdp(),
        caller,
        recipient.pid(),
        Message::from_heap_block(message, heap),
    )
    .map_err(|_| EtsError::BadArg)
}

/// `BIF_ERROR(BIF_P, BADARG)`.
pub(crate) fn badarg() -> VmError {
    VmError::Freason(arinsal_term::exc::EXC_BADARG)
}
/// `p->fvalue = EXI_*` of `db_get_table_aux` / `handle_lacking_permission`; the local
/// `freason__` is `BADARG | EXF_HAS_EXT_INFO`, which `db_bif_fail` stores in `p->freason`.
// Port of erts/emulator/beam/erl_db.c (`db_get_table_aux`, `handle_lacking_permission`), OTP-29.1.1.
pub(crate) fn badarg_cause(heap: &mut ProcessHeap, cause: &'static str) -> VmError {
    let cause = *ETS_ATOMS.get(cause).expect("ETS error cause atom");
    heap.abi.exc.fvalue = crate::native_hooks::raw(Term::atom(cause));
    VmError::Freason(arinsal_term::exc::EXC_BADARG | arinsal_term::exc::EXF_HAS_EXT_INFO)
}

/// `BIF_ERROR(BIF_P, SYSTEM_LIMIT)` (`DB_ERROR_SYSRES`).
pub(crate) fn system_limit() -> VmError {
    VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT)
}
pub(crate) fn binary_info_err(heap: &mut ProcessHeap, error: EtsError) -> VmError {
    match error {
        EtsError::Term(arinsal_term::TermError::SystemLimit) => system_limit(),
        error => err(heap, error),
    }
}
/// `is_list(arg2) && CDR(arg2) != NIL`: a list for `ets_insert_2_list_driver`.
pub(crate) fn is_list_insert(objects: Term) -> bool {
    list_next(objects).is_some_and(|(_, tail)| tail != Term::NIL)
}
fn list_next(term: Term) -> Option<(Term, Term)> {
    // SAFETY: every caller keeps the source list on the active process heap while traversing it.
    unsafe { term.cons_ref() }
}
pub(crate) fn list(term: Term) -> Option<Vec<Term>> {
    let mut result = Vec::new();
    let mut tail = term;
    while tail.classify() == TermKind::List {
        let (head, next) = list_next(tail)?;
        result.push(head);
        tail = next;
    }
    (tail == Term::NIL).then_some(result)
}
pub(crate) fn info_item_name(term: Term) -> Option<&'static str> {
    let atom = term.as_atom()?;
    [
        "id",
        "name",
        "type",
        "keypos",
        "protection",
        "owner",
        "heir",
        "size",
        "memory",
        "stats",
        "node",
        "named_table",
        "read_concurrency",
        "write_concurrency",
        "decentralized_counters",
        "compressed",
        "binary",
        "fixed",
        "safe_fixed",
        "safe_fixed_monotonic_time",
    ]
    .into_iter()
    .find(|name| global_atoms().text(atom) == Some(*name))
}
pub(crate) fn end_of_table(term: Term) -> bool {
    term.as_atom() == ETS_ATOMS.get("$end_of_table").copied()
}
fn boolean(term: Term) -> Result<bool, VmError> {
    match term.as_atom() {
        Some(value) if value == arinsal_term::atoms::TRUE => Ok(true),
        Some(value) if value == arinsal_term::atoms::FALSE => Ok(false),
        _ => Err(badarg()),
    }
}
pub(crate) fn err(heap: &mut ProcessHeap, error: EtsError) -> VmError {
    match error {
        EtsError::NoTable => badarg_cause(heap, "id"),
        EtsError::BadArgCause(cause) => badarg_cause(heap, cause),
        EtsError::BadArg | EtsError::NameTaken => badarg(),
        EtsError::Unsupported(_) => badarg(),
        // Port of erts/emulator/beam/erl_db.c: the BIF traps and runs again.
        EtsError::Busy => VmError::Yield,
        // Port of erts/emulator/beam/erl_db.c (DB_ERROR_SYSRES -> SYSTEM_LIMIT), OTP-29.1.1.
        EtsError::Term(arinsal_term::TermError::SystemLimit) => system_limit(),
        EtsError::Term(_) => badarg(),
    }
}

pub(crate) enum ResolveFail {
    /// Not an atom and not an ETS table reference.
    BadType,
    /// Atom or table reference that does not name a live table.
    Missing,
}

/// Run `body` on the `ERTS_PSD_ETS_OWNED_TABLES` head of process `pid` (`c_p` or another
/// one) with that process's ERTS_PROC_LOCK_STATUS held, and store the head back: the lock and
/// slot erl_db.c save_owned_table / delete_owned_table / GET_OWNED_TABLE use. The table's
/// intrusive owner links are protected by STATUS directly, as `DbTable.common.owned` is.
// Port of erts/emulator/beam/erl_db.c:628-680 (save_owned_table, delete_owned_table:
// erts_proc_lock(p, ERTS_PROC_LOCK_STATUS), erts_psd_get/erts_psd_set), OTP-29.1.1.
pub(crate) fn with_owned_tables<R>(
    ctx: &mut RunCtx<'_, crate::Process>,
    c_p_have_locks: arinsal_sched::ErtsProcLocks,
    pid: Pid,
    flags: u32,
    body: impl FnOnce(&mut Option<arinsal_ets::OwnedTable>) -> R,
) -> Result<R, arinsal_sched::Pid2ProcError> {
    use crate::proc_create::raw::{
        ERTS_PSD_ETS_OWNED_TABLES, erts_psd_get_word, erts_psd_set_word,
    };
    ctx.erts_pid2proc_opt(c_p_have_locks, pid, ERTS_PROC_LOCK_STATUS, flags, |_, p| {
        let psd = p
            .erts_psd(ERTS_PSD_ETS_OWNED_TABLES)
            .expect("VM processes have process-specific data");
        // erts stores the `DbTable *` head itself; null means no owned tables.
        let word = erts_psd_get_word(psd, ERTS_PSD_ETS_OWNED_TABLES);
        let mut first = crate::raw::ets::owned_table_from_word(word);
        let result = body(&mut first);
        erts_psd_set_word(
            psd,
            ERTS_PSD_ETS_OWNED_TABLES,
            first.map_or(0, |table| table.address()),
        );
        result
    })
}

/// Unlink the owner list after `db_free_table_continue`, then release the table after thread
/// progress.
// Port of erts/emulator/beam/erl_db.c (`free_table_continue`, `delete_owned_table`,
// `table_dec_refc`, `schedule_free_dbtable`), OTP-29.1.1.
pub(crate) fn finish_free_table(
    ctx: &mut RunCtx<'_, crate::Process>,
    c_p_have_locks: arinsal_sched::ErtsProcLocks,
    deleting: arinsal_ets::DeletingTable,
    owner: Pid,
    flags: u32,
) {
    with_owned_tables(ctx, c_p_have_locks, owner, flags, |first| {
        arinsal_ets::Db::delete_deleting_table(first, &deleting)
    })
    .expect("a deleting ETS table's owner stays in the process table")
    .expect("a deleting ETS table stays linked until free_table_continue completes");
    let (data, later_op) = deleting.into_later_op();
    ctx.erts_schedule_thr_prgr_later_op(
        arinsal_ets::raw::free_dbtable_after_thread_progress,
        data,
        later_op,
    );
}

/// Run on the current process's fixation PSD while it is executing its BIF or exit callback.
pub(crate) fn with_current_fixed_tables<R>(
    process: &mut Process,
    body: impl FnOnce(&mut arinsal_ets::raw::ProcessFixations, &mut Process) -> R,
) -> R {
    use crate::proc_create::raw::{
        ERTS_PSD_ETS_FIXED_TABLES, erts_psd_get_word, erts_psd_set_word,
    };
    let word = erts_psd_get_word(&process.psd, ERTS_PSD_ETS_FIXED_TABLES);
    let mut fixations = crate::raw::ets::process_fixations_from_word(word);
    let result = body(&mut fixations, process);
    erts_psd_set_word(&process.psd, ERTS_PSD_ETS_FIXED_TABLES, fixations.word());
    result
}

/// Finish `free_fixations_op` after table deletion removed the table-side tree nodes.
// Port of erts/emulator/beam/erl_db.c (`free_fixations_op`) and erl_process.c
// (`erts_schedule_ets_free_fixation`), OTP-29.1.1.
pub(crate) fn free_table_fixations(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    current: Pid,
    fixations: Vec<arinsal_ets::raw::DetachedFixation>,
) -> Result<usize, VmError> {
    let mut work = 0;
    for fixation in fixations {
        let pid = Pid::from_term(fixation.pid).expect("DbFixation stores a local process id");
        if pid == current {
            with_current_fixed_tables(process, |process_fixations, _| {
                assert!(process_fixations.remove_address(fixation.address));
            });
        } else {
            crate::signals::submit_ets_free_fixation(ctx, pid, fixation.address)?;
        }
        work += 1;
    }
    Ok(work)
}

/// Move `tid` from `from`'s owned-table list to `to`'s and make `to` its owner:
/// `delete_owned_table(from, tb); tb->common.owner = to_pid; save_owned_table(to_proc, tb)`.
/// The recipient main lock spans both owner-list changes, the owner field update, and the
/// transfer message, as in `ets_give_away_3` and `give_away_to_heir`.
// Port of erts/emulator/beam/erl_db.c:3127-3130 (ets_give_away_3) and :4913-4916
// (give_table_to_heir), OTP-29.1.1.
pub(crate) fn move_owned_table(
    runtime: &crate::process::Runtime,
    ctx: &mut RunCtx<'_, crate::Process>,
    c_p_have_locks: arinsal_sched::ErtsProcLocks,
    tid: &Tid,
    source: (Pid, u32),
    target: (Pid, Option<Term>),
    expected_heir: Option<arinsal_ets::Heir>,
) -> Result<(), EtsError> {
    let (to, message) = target;
    let to_term = to.to_term().ok_or(EtsError::BadArg)?;
    tid.with_table_lock(|table_lock| {
        if let Some(expected_heir) = expected_heir {
            // Port of erl_db.c::give_away_to_heir: it starts under db_lock, try-locks recipient MAIN,
            // and drops db_lock before waiting for MAIN. The blocking branch reacquires db_lock and
            // checks owner/heir again before touching either STATUS list.
            let table = tid.lock_write()?;
            let try_move = ctx.erts_pid2proc_opt(
                c_p_have_locks,
                to,
                arinsal_sched::ERTS_PROC_LOCK_MAIN,
                arinsal_sched::ERTS_P2P_FLG_TRY_LOCK,
                move |_, locked| {
                    transfer_owned_table_locked(
                        runtime,
                        locked,
                        table_lock,
                        table,
                        source,
                        (to, to_term, message),
                        Some(expected_heir),
                    )
                },
            );
            match try_move {
                Ok(result) => result?,
                Err(arinsal_sched::Pid2ProcError::Busy) => {
                    ctx.erts_pid2proc_opt(
                        c_p_have_locks,
                        to,
                        arinsal_sched::ERTS_PROC_LOCK_MAIN,
                        0,
                        |_, locked| {
                            let table = tid.lock_write()?;
                            transfer_owned_table_locked(
                                runtime,
                                locked,
                                table_lock,
                                table,
                                source,
                                (to, to_term, message),
                                Some(expected_heir),
                            )
                        },
                    )
                    .map_err(|_| EtsError::BadArg)??;
                }
                Err(_) => return Err(EtsError::BadArg),
            }
        } else {
            ctx.erts_pid2proc_opt(
                c_p_have_locks,
                to,
                arinsal_sched::ERTS_PROC_LOCK_MAIN,
                0,
                |_, locked| {
                    let table = tid.lock_write()?;
                    transfer_owned_table_locked(
                        runtime,
                        locked,
                        table_lock,
                        table,
                        source,
                        (to, to_term, message),
                        None,
                    )
                },
            )
            .map_err(|_| EtsError::BadArg)??;
        }
        Ok(())
    })
    .ok_or(EtsError::NoTable)?
}

/// Transfer one table while its write lock and the recipient MAIN lock are held.
// Port of erts/emulator/beam/erl_db.c::ets_give_away_3 and ::give_away_to_heir, OTP-29.1.1.
fn transfer_owned_table_locked(
    runtime: &crate::process::Runtime,
    locked: &mut RunCtx<'_, crate::Process>,
    table_lock: &arinsal_ets::TableLock,
    mut table: arinsal_ets::TableWriteGuard<'_, arinsal_ets::Table>,
    source: (Pid, u32),
    target: (Pid, Term, Option<Term>),
    expected_heir: Option<arinsal_ets::Heir>,
) -> Result<(), EtsError> {
    let (from, from_flags) = source;
    let (to, to_term, message) = target;
    let from_term = from.to_term().ok_or(EtsError::BadArg)?;
    if table.options.owner != from_term
        || expected_heir.is_some_and(|expected| {
            table.options.heir.is_none_or(|actual| {
                actual.pid != expected.pid
                    || actual.started_interval != expected.started_interval
                    || actual.transfer != expected.transfer
                    || actual.data != expected.data
            })
        })
    {
        return Err(EtsError::NoTable);
    }
    // db_lock -> source STATUS -> owner update -> target STATUS, with recipient MAIN held.
    with_owned_tables(
        locked,
        arinsal_sched::ERTS_PROC_LOCK_MAIN,
        from,
        from_flags,
        |first| arinsal_ets::Db::delete_owned_table(first, table_lock),
    )
    .map_err(|_| EtsError::BadArg)??;
    if !runtime.publish_proc_flag(to, arinsal_sched::proc_flags::USING_DB) {
        return Err(EtsError::BadArg);
    }
    table.options.owner = to_term;
    with_owned_tables(locked, arinsal_sched::ERTS_PROC_LOCK_MAIN, to, 0, |first| {
        arinsal_ets::Db::save_owned_table(first, table_lock)
    })
    .map_err(|_| EtsError::BadArg)??;
    drop(table);
    if let Some(message) = message {
        let message = Message::copy_from(message).map_err(|_| EtsError::BadArg)?;
        runtime
            .scheduler_arc()
            .map_err(|_| EtsError::BadArg)?
            .send(from_term, to, message)
            .map_err(|_| EtsError::BadArg)?;
    }
    Ok(())
}

pub(crate) enum TableGuard<'a> {
    Read(arinsal_ets::TableReadGuard<'a, arinsal_ets::Table>),
    Write(arinsal_ets::TableWriteGuard<'a, arinsal_ets::Table>),
}

impl std::ops::Deref for TableGuard<'_> {
    type Target = arinsal_ets::Table;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Read(table) => table,
            Self::Write(table) => table,
        }
    }
}

impl std::ops::DerefMut for TableGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Write(table) => table,
            Self::Read(_) => panic!("cannot mutably access a read-locked ETS table"),
        }
    }
}

// Port of erts/emulator/beam/erl_db.c (db_lock read/write modes), OTP-29.1.1.
pub(crate) fn table_guard<'a>(
    registry: &'a arinsal_ets::Db,
    tid: &'a Tid,
    shared: bool,
    heap: &mut ProcessHeap,
) -> Result<TableGuard<'a>, VmError> {
    if shared {
        Ok(TableGuard::Read(
            registry.get_shared(tid).map_err(|error| err(heap, error))?,
        ))
    } else {
        Ok(TableGuard::Write(
            registry.get_mut(tid).map_err(|error| err(heap, error))?,
        ))
    }
}

pub(crate) fn resolve(registry: &arinsal_ets::Db, term: Term) -> Result<Tid, ResolveFail> {
    if Tid::is_reference(term) {
        return match Tid::from_term(term) {
            Some(tid) if registry.shared(&tid).is_ok() => Ok(tid),
            _ => Err(ResolveFail::Missing),
        };
    }
    if let Some(name) = term.as_atom() {
        return registry.whereis(name).ok_or(ResolveFail::Missing);
    }
    Err(ResolveFail::BadType)
}

// Port of erts/emulator/beam/erl_db.c (tid2tab) and :805-910
// (db_get_table_aux), OTP-29.1.1.
pub(crate) fn handle(
    heap: &mut ProcessHeap,
    registry: &arinsal_ets::Db,
    term: Term,
) -> Result<Tid, VmError> {
    resolve(registry, term).map_err(|fail| match fail {
        ResolveFail::BadType => badarg_cause(heap, "type"),
        ResolveFail::Missing => badarg_cause(heap, "id"),
    })
}

/// Resolve the table through its btid or name bucket.
// Port of erts/emulator/beam/erl_db.c (tid2tab, db_get_table_aux), OTP-29.1.1.
#[inline]
fn with_table<R>(
    process: &mut Process,
    target: Term,
    body: impl FnOnce(
        &arinsal_ets::TableLock,
        Option<arinsal_term::Atom>,
        &mut Process,
    ) -> Result<R, EtsError>,
) -> Result<R, EtsError> {
    let (table, name) = if let Some(name) = target.as_atom() {
        let table = crate::raw::ets::name_tab_lookup(name);
        (table.ok_or(EtsError::NoTable)?, Some(name))
    } else {
        (crate::raw::ets::tid2tab(target)?, None)
    };
    table.with(|table| body(table, name, process))
}

// Port of erts/emulator/beam/erl_db.c (DB_BIF_GET_TABLE, db_get_table_aux), OTP-29.1.1.
#[inline]
fn db_get_read_table<R>(
    process: &mut Process,
    target: Term,
    group: usize,
    body: impl FnOnce(&Table, &mut Process) -> Result<R, EtsError>,
) -> Result<R, EtsError> {
    with_table(process, target, move |shared, name, process| {
        let table = shared.read_at(group);
        match db_check_access(shared, &table, process, name, false) {
            Ok(()) => body(&table, process),
            Err(EtsError::Busy) => {
                drop(table);
                continue_busy_table(process, &mut shared.write(), group);
                Err(EtsError::Busy)
            }
            Err(error) => Err(error),
        }
    })
}

// Port of erts/emulator/beam/erl_db.c (DB_BIF_GET_TABLE, db_get_table_aux), OTP-29.1.1.
#[inline]
fn db_get_write_table<R>(
    process: &mut Process,
    target: Term,
    group: usize,
    lock: impl for<'a> FnOnce(&'a arinsal_ets::TableLock, usize) -> TableGuard<'a>,
    body: impl FnOnce(&mut TableGuard<'_>, &mut Process) -> Result<R, EtsError>,
) -> Result<R, EtsError> {
    with_table(process, target, move |shared, name, process| {
        // `DbTable *tb` stays in this frame and the body works on it in place; the guard is
        // dropped here after the body, as `db_unlock(tb, kind)` ends the erts BIF body.
        let mut table = lock(shared, group);
        match db_check_access(shared, &table, process, name, true) {
            Ok(()) => body(&mut table, process),
            Err(EtsError::Busy) => Err(handle_busy_table(process, shared, table, group)),
            Err(error) => Err(error),
        }
    })
}

// Port of erts/emulator/beam/erl_db.c (db_get_table_aux, handle_lacking_permission), OTP-29.1.1.
#[inline(always)]
fn db_check_access(
    shared: &arinsal_ets::TableLock,
    table: &Table,
    process: &Process,
    name: Option<arinsal_term::Atom>,
    write: bool,
) -> Result<(), EtsError> {
    if name.is_some_and(|name| shared.name() != name) {
        return Err(EtsError::NoTable);
    }
    if table.permits_access(write) {
        return Ok(());
    }
    handle_lacking_permission(table, process)
}

// Port of erts/emulator/beam/erl_db.c (handle_lacking_permission), OTP-29.1.1.
#[cold]
fn handle_lacking_permission(table: &Table, process: &Process) -> Result<(), EtsError> {
    if table.is_busy() {
        return Err(EtsError::Busy);
    }
    if table.is_detached() {
        return Err(EtsError::NoTable);
    }
    let caller = direct_caller(process).ok_or(EtsError::BadArg)?;
    if caller != table.options.owner && !ets_super_user(process) {
        return Err(EtsError::BadArgCause("access"));
    }
    Ok(())
}

// Port of erts/emulator/beam/erl_db.c (handle_lacking_permission, DB_BUSY), OTP-29.1.1.
#[cold]
fn handle_busy_table(
    process: &mut Process,
    shared: &arinsal_ets::TableLock,
    table: TableGuard<'_>,
    group: usize,
) -> EtsError {
    match table {
        TableGuard::Read(read) => {
            drop(read);
            continue_busy_table(process, &mut shared.write(), group);
        }
        TableGuard::Write(mut table) => {
            continue_busy_table(process, &mut table, group);
        }
    }
    EtsError::Busy
}

#[inline(always)]
pub(crate) fn allowed(
    table: &arinsal_ets::Table,
    caller: Term,
    super_user: bool,
    write: bool,
) -> bool {
    // Port of erts/emulator/beam/erl_db.c:780-792 (db_get_table_aux: owner, protection, then
    // `p->flags & F_ETS_SUPER_USER`), OTP-29.1.1.
    caller == table.options.owner
        || match table.options.protection {
            Protection::Private => false,
            Protection::Protected => !write,
            Protection::Public => true,
        }
        || super_user
}
/// A one-based element position as erts reads `signed_val(Pos)`; positions below 1
/// become 0 so the table reports `position`.
fn position(term: Term) -> Option<usize> {
    let value = term.as_small()?;
    Some(usize::try_from(value).unwrap_or(0))
}

/// Parse `Op | [Op]` for update_element/update_counter. A malformed entry or an
/// improper tail ends the list with `None`, as the erts verification loop stops there.
fn update_list<T>(
    spec: Term,
    mut parse: impl FnMut(Term) -> Option<T>,
) -> smallvec::SmallVec<[Option<T>; 4]> {
    if spec.classify() == TermKind::Tuple {
        return smallvec::smallvec![parse(spec)];
    }
    let mut parsed = smallvec::SmallVec::new();
    let mut rest = spec;
    while rest != Term::NIL {
        let Some((head, tail)) = list_next(rest) else {
            parsed.push(None);
            break;
        };
        let entry = parse(head);
        let malformed = entry.is_none();
        parsed.push(entry);
        if malformed {
            break;
        }
        rest = tail;
    }
    parsed
}

/// Check the `Default` argument of update_element/4 and update_counter/4.
// Port of erts/emulator/beam/erl_db.c and :1718-1726, OTP-29.1.1.
fn default_object(
    table: &arinsal_ets::Table,
    default: Option<Term>,
) -> Result<Option<Term>, EtsError> {
    let Some(default) = default else {
        return Ok(None);
    };
    match arinsal_term::erl_term::tuple_arity(default) {
        Some(arity) if arity >= table.options.keypos => Ok(Some(default)),
        _ => Err(EtsError::BadArgCause("default")),
    }
}

/// The elements of a tuple argument.
pub(crate) fn tuple_items(term: Term) -> Option<smallvec::SmallVec<[Term; 8]>> {
    // SAFETY: BIF arguments are rooted in the caller's process heap.
    let tuple = unsafe { term.tuple_ref() }?;
    Some(tuple.iter().collect())
}

pub(crate) fn output_list<H: HeapAlloc>(heap: &mut H, items: Vec<Term>) -> Result<Term, VmError> {
    output_list_slice(heap, &items)
}

// Port of erts/emulator/beam/erl_db.c:do_update_counter, OTP-29.1.1: reserve the result list
// once, then fill it in result order while the BIF constructs its return value.
fn output_list_slice<H: HeapAlloc>(heap: &mut H, items: &[Term]) -> Result<Term, VmError> {
    TermBuilder::new(heap)
        .list_from_slice(items)
        .map_err(|_| badarg())
}

/// `c_p->common.id`: the pid term the header already holds, compared with the table owner as
/// erl_db.c's `p->common.id == tb->common.owner` does, with no process-table decode and re-encode.
// Port of erts/emulator/beam/erl_db.c (db_get_table_aux, handle_lacking_permission), OTP-29.1.1.
#[inline(always)]
pub(crate) fn direct_caller(process: &Process) -> Option<Term> {
    let id = process.heap.abi.self_pid;
    (id & 15 == 3).then(|| crate::native_hooks::from_raw(id))
}

/// `ets:lookup/2`.
// Port of erts/emulator/beam/erl_db.c (ets_lookup_2, db_get_table_aux), OTP-29.1.1.
pub(crate) fn ets_lookup_2(
    process: &mut Process,
    target: Term,
    key: Term,
    group: usize,
) -> Result<Term, VmError> {
    let result = db_get_read_table(process, target, group, move |table, process| {
        let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
        table.lookup_list_at(key, group, &mut heap)
    });
    result.map_err(|error| err(&mut process.heap, error))
}

/// `ets:member/2`.
// Port of erts/emulator/beam/erl_db.c (ets_member_2, db_get_table_aux), OTP-29.1.1.
pub(crate) fn ets_member_2(
    process: &mut Process,
    target: Term,
    key: Term,
    group: usize,
) -> Result<Term, VmError> {
    let result = db_get_read_table(process, target, group, move |table, _| {
        Ok(boolean_term(table.member_at(key, group)))
    });
    result.map_err(|error| err(&mut process.heap, error))
}

/// `ets:lookup_element/3`.
// Port of erts/emulator/beam/erl_db.c (ets_lookup_element_3), OTP-29.1.1.
pub(crate) fn ets_lookup_element_3(
    process: &mut Process,
    target: Term,
    key: Term,
    position: Term,
    group: usize,
) -> Result<Term, VmError> {
    lookup_element_result(process, target, key, position, group)
        .map_err(|error| err(&mut process.heap, error))
}

/// `ets:lookup_element/4`.
// Port of erts/emulator/beam/erl_db.c (ets_lookup_element_4), OTP-29.1.1.
pub(crate) fn ets_lookup_element_4(
    process: &mut Process,
    target: Term,
    key: Term,
    position: Term,
    default: Term,
    group: usize,
) -> Result<Term, VmError> {
    match lookup_element_result(process, target, key, position, group) {
        Err(EtsError::BadArgCause("badkey")) => Ok(default),
        result => result.map_err(|error| err(&mut process.heap, error)),
    }
}

fn lookup_element_result(
    process: &mut Process,
    target: Term,
    key: Term,
    position: Term,
    group: usize,
) -> Result<Term, EtsError> {
    db_get_read_table(process, target, group, move |table, process| {
        let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
        lookup_element_locked(table, group, key, position, &mut heap)
    })
}

fn check_table_id(
    shared: &arinsal_ets::TableLock,
    table: &arinsal_ets::Table,
    name: Option<arinsal_term::Atom>,
) -> Result<(), EtsError> {
    if table.is_detached()
        || name.is_some_and(|name| !table.options.named_table || shared.name() != name)
    {
        return Err(EtsError::NoTable);
    }
    Ok(())
}

/// `ets:delete/2` through the table lock and the storage's key-level write lock.
// Port of erts/emulator/beam/erl_db.c (ets_delete_2), OTP-29.1.1.
pub(crate) fn ets_delete_2(
    process: &mut Process,
    target: Term,
    key: Term,
    group: usize,
) -> Result<Term, VmError> {
    let result = db_get_write_table(process, target, group, db_lock_write_rec, |table, _| {
        match table {
            TableGuard::Read(table) => table.delete_key_shared(key),
            TableGuard::Write(table) => table.delete_key(key),
        }
        Ok(Term::atom(arinsal_term::atoms::TRUE))
    });
    result.map_err(|error| err(&mut process.heap, error))
}

// Port of erts/emulator/beam/erl_db.c (db_lock, LCK_WRITE_REC), OTP-29.1.1.
fn db_lock_write_rec(table: &arinsal_ets::TableLock, group: usize) -> TableGuard<'_> {
    if table.options().write_concurrency == WriteConcurrency::Disabled {
        TableGuard::Write(table.write())
    } else {
        TableGuard::Read(table.read_at(group))
    }
}

/// `ets:take/2`.
// Port of erts/emulator/beam/erl_db.c (ets_take_2), OTP-29.1.1.
pub(crate) fn ets_take_2(
    process: &mut Process,
    target: Term,
    key: Term,
    group: usize,
) -> Result<Term, VmError> {
    let values = db_get_write_table(
        process,
        target,
        group,
        |shared, group| {
            if shared.options().write_concurrency != WriteConcurrency::Disabled
                && shared.options().table_type != TableType::OrderedSet
            {
                TableGuard::Read(shared.read_at(group))
            } else {
                TableGuard::Write(shared.write())
            }
        },
        move |table, process| {
            let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
            match table {
                TableGuard::Read(table) => table.take_shared(key, &mut heap),
                TableGuard::Write(table) => table.take_at(key, group, &mut heap),
            }
        },
    )
    .map_err(|error| err(&mut process.heap, error))?;
    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
    output_list(&mut heap, values)
}

/// `ets:insert/2`.
// Port of erts/emulator/beam/erl_db.c (ets_insert_2), OTP-29.1.1.
pub(crate) fn ets_insert_2(
    process: &mut Process,
    target: Term,
    objects: Term,
    group: usize,
) -> Result<Term, VmError> {
    insert_args::<false>(process, target, objects, group)
}

/// `ets:insert_new/2`.
// Port of erts/emulator/beam/erl_db.c (ets_insert_new_2), OTP-29.1.1.
pub(crate) fn ets_insert_new_2(
    process: &mut Process,
    target: Term,
    objects: Term,
    group: usize,
) -> Result<Term, VmError> {
    insert_args::<true>(process, target, objects, group)
}

// Port of erts/emulator/beam/erl_db.c (ets_insert_2, ets_insert_new_2), OTP-29.1.1.
fn insert_args<const NEW: bool>(
    process: &mut Process,
    target: Term,
    objects: Term,
    group: usize,
) -> Result<Term, VmError> {
    let object = list_next(objects).map_or(objects, |(object, _)| object);
    let result = db_get_write_table(
        process,
        target,
        group,
        |shared, group| {
            if shared.options().write_concurrency == WriteConcurrency::Disabled {
                TableGuard::Write(shared.write())
            } else {
                TableGuard::Read(shared.read_at(group))
            }
        },
        move |table, _| {
            if objects == Term::NIL {
                return Ok(boolean_term(true));
            }
            let inserted = match table {
                TableGuard::Read(table) => table.insert_term_shared(object, NEW)?,
                TableGuard::Write(table) => table.insert_term(object, NEW)?,
            };
            Ok(boolean_term(!NEW || inserted))
        },
    );
    result.map_err(|error| err(&mut process.heap, error))
}

/// `ets:insert/2` and `ets:insert_new/2` with a list of two or more objects.
///
/// Port of erts/emulator/beam/erl_db.c (ets_insert_2_list, ets_insert_2_list_driver),
/// OTP-29.1.1. A list that fits the reductions left and is not for a bag goes in directly. Any
/// other list is first copied into table form without the table lock, then locked in and
/// inserted a slice at a time; when it does not finish, the rest is installed in the table, which
/// turns busy so that every other user helps and this process collects the result.
pub(crate) fn insert_list(
    process: &mut Process,
    insert_new: bool,
    target: Term,
    objects: Term,
    state: Option<ListInsertState>,
    group: usize,
) -> Result<ListInsert, VmError> {
    const ITERATIONS_PER_RED: isize = 8;
    let initial = process.heap.abi.fcalls.max(0) as isize;
    let mut loops = initial * ITERATIONS_PER_RED;
    let done = |process: &mut Process, loops: isize, yes: bool| {
        let used = (initial * ITERATIONS_PER_RED - loops) / ITERATIONS_PER_RED;
        bump_direct(process, used);
        Ok(ListInsert::Value(boolean_term(yes)))
    };
    let ListInsertState {
        btid,
        options,
        progress,
    } = match state {
        Some(state) => state,
        // DB_READ_TBL_STRUCT / LCK_NOLOCK_ACCESS: keep btid and the creation options for
        // the check and copy phases, which may yield before taking the table lock.
        None => with_table(process, target, |table, _, _| {
            Ok(ListInsertState {
                btid: table.tid(),
                options: *table.options(),
                progress: EtsInsert::Check {
                    cursor: objects,
                    count: 0,
                },
            })
        })
        .map_err(|error| err(&mut process.heap, error))?,
    };
    let trap = |btid, progress| {
        Ok(ListInsert::Trap(ListInsertState {
            btid,
            options,
            progress,
        }))
    };
    let (mut cursor, mut checked, prepared) = match progress {
        EtsInsert::Check { cursor, count } => (cursor, count, None),
        EtsInsert::Copy { cursor, prepared } => (cursor, 0, Some(prepared)),
        EtsInsert::Global(outcome) => {
            let pending = btid.with_table_lock(|shared| {
                let mut table = shared.write();
                table.has_insert_continuation(&outcome)
                    && !continue_busy_table(process, &mut table, group)
            });
            if pending == Some(true) {
                return trap(btid, EtsInsert::Global(outcome));
            }
            // A helper may have completed the insert before the table was deleted.
            return match outcome.load(AtomicOrdering::Acquire) {
                1 => Ok(ListInsert::Value(boolean_term(true))),
                2 => Ok(ListInsert::Value(boolean_term(false))),
                _ => Err(badarg_cause(&mut process.heap, "id")),
            };
        }
    };
    let check_failure =
        |process: &mut Process, btid, cursor: Term, count: usize| match with_list_insert_table(
            process,
            &btid,
            target,
            group,
            |_, _| Err(badarg()),
        ) {
            Err(VmError::Yield) => trap(btid, EtsInsert::Check { cursor, count }),
            result => result,
        };
    // Port of erts/emulator/beam/erl_db.c (ets_insert_2_list_check), OTP-29.1.1: the
    // check pass advances a saved list cursor, so a trap never rescans its prefix.
    if prepared.is_none() {
        while let Some((object, tail)) = list_next(cursor) {
            // YCF consumes the automatic loop reduction before entering its body and yields
            // at that point when the counter reaches zero.
            loops -= 1;
            if loops <= 0 {
                return trap(
                    btid,
                    EtsInsert::Check {
                        cursor,
                        count: checked,
                    },
                );
            }
            if Table::check_object(&options, object).is_err() {
                return check_failure(process, btid, cursor, checked);
            }
            cursor = tail;
            checked += 1;
        }
        if cursor != Term::NIL {
            return check_failure(process, btid, cursor, checked);
        }
    }
    if prepared.is_none()
        && options.table_type != TableType::Bag
        && options.table_type != TableType::DuplicateBag
        // Port of erts/emulator/beam/erl_db.c (can_insert_without_yield), OTP-29.1.1.
        && checked as isize <= loops
    {
        // Enough reductions to insert straight from the heap.
        let result = with_list_insert_table(process, &btid, target, group, |table, process| {
            let mut check_cursor = objects;
            if insert_new {
                while let Some((object, tail)) = list_next(check_cursor) {
                    loops -= 1;
                    if table
                        .member_object_at(object, group)
                        .map_err(|error| err(&mut process.heap, error))?
                    {
                        return Ok(false);
                    }
                    check_cursor = tail;
                }
            }
            let mut insert_cursor = objects;
            while let Some((object, tail)) = list_next(insert_cursor) {
                // ets_insert_2_list_from_p_heap consumes one iteration before db_put.
                loops -= 1;
                let prepared = Table::prepare_object(&options, object)
                    .map_err(|error| err(&mut process.heap, error))?;
                let extra_reds = table.insert_prepared_counted(prepared);
                loops -= 1 + extra_reds as isize;
                insert_cursor = tail;
            }
            Ok(true)
        });
        return match result {
            Err(VmError::Yield) => trap(
                btid,
                EtsInsert::Check {
                    cursor,
                    count: checked,
                },
            ),
            Err(error) => Err(error),
            Ok(yes) => done(process, loops, yes),
        };
    }
    // erts keeps the table identity alive while copying but releases the global table registry
    // lock. A concurrent delete must be able to detach the table during this yielding phase.
    // Copy the list into table form so that other processes can help.
    let mut prepared = prepared.unwrap_or_else(|| Vec::with_capacity(checked.min(1 << 20)));
    if cursor == Term::NIL && prepared.is_empty() {
        cursor = objects;
    }
    while let Some((object, tail)) = list_next(cursor) {
        // Port of erts/emulator/beam/erl_db.c (ets_insert_2_list_copy_term_list): the
        // generated loop yields before copying the current object when this consumes the slice.
        loops -= 1;
        if loops <= 0 {
            return trap(btid, EtsInsert::Copy { cursor, prepared });
        }
        let object = Table::prepare_object(&options, object)
            .map_err(|error| err(&mut process.heap, error))?;
        prepared.push(object);
        cursor = tail;
    }
    let result = with_list_insert_table(process, &btid, target, group, |table, _| {
        let mut member_cursor = None;
        let mut destroy_copied = false;
        if insert_new {
            for (index, object) in prepared.iter().enumerate() {
                // ets_insert_new_2_dbterm_list_has_member consumes one iteration per object.
                loops -= 1;
                if loops <= 0 {
                    member_cursor = Some(index);
                    break;
                }
                if table.member_prepared_at(object, group) {
                    destroy_copied = true;
                    break;
                }
            }
        }
        let mut pending = std::collections::VecDeque::from(std::mem::take(&mut prepared));
        if destroy_copied {
            // ets_insert_2_list_destroy_copied_dbterms can yield while releasing the copies.
            table.destroy_prepared_batch(&mut pending, &mut loops);
        } else if member_cursor.is_none() {
            table.insert_prepared_batch(&mut pending, &mut loops);
        }
        if pending.is_empty() && loops > 0 {
            return Ok(ControlFlow::Break(!destroy_copied));
        }
        let outcome: arinsal_ets::InsertOutcome = Default::default();
        table.begin_busy_insert_list(
            pending,
            member_cursor,
            destroy_copied,
            std::sync::Arc::clone(&outcome),
        );
        Ok(ControlFlow::Continue(EtsInsert::Global(outcome)))
    });
    match result {
        Err(VmError::Yield) => trap(btid, EtsInsert::Copy { cursor, prepared }),
        Err(error) => Err(error),
        Ok(ControlFlow::Break(yes)) => done(process, loops, yes),
        Ok(ControlFlow::Continue(progress)) => trap(btid, progress),
    }
}

// Port of erts/emulator/beam/erl_db.c (ets_insert_2_list_lock_tbl,
// db_get_table_or_fail_return), OTP-29.1.1.
fn with_list_insert_table<R>(
    process: &mut Process,
    btid: &Tid,
    target: Term,
    group: usize,
    body: impl FnOnce(&mut Table, &mut Process) -> Result<R, VmError>,
) -> Result<R, VmError> {
    let result = btid
        .with_table_lock(|shared| {
            let mut table = shared.write();
            let access = db_check_access(shared, &table, process, None, true);
            if access == Err(EtsError::Busy) {
                continue_busy_table(process, &mut table, group);
            }
            access?;
            check_table_id(shared, &table, target.as_atom())?;
            Ok(body(&mut table, process))
        })
        .unwrap_or(Err(EtsError::NoTable));
    result.map_err(|error| err(&mut process.heap, error))?
}

/// The btid and local variables saved by `ets_insert_2_list_info` across a yield.
pub(crate) struct ListInsertState {
    btid: Tid,
    options: TableOptions,
    progress: EtsInsert,
}

/// The end of one `ets_insert_2_list_driver` slice: the result, or the state to trap with.
pub(crate) enum ListInsert {
    Value(Term),
    Trap(ListInsertState),
}

fn lookup_element_locked(
    table: &arinsal_ets::Table,
    group: usize,
    key: Term,
    position: Term,
    heap: &mut arinsal_term::ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    // Port of erts/emulator/beam/erl_db.c ets_lookup_element_3: the table is looked up and its
    // access checked before the position is validated.
    let position = usize::try_from(position.as_small().ok_or(EtsError::BadArg)?)
        .map_err(|_| EtsError::BadArg)?;
    if matches!(
        table.options.table_type,
        TableType::Bag | TableType::DuplicateBag
    ) {
        // Port of erts/emulator/beam/erl_db_hash.c (db_get_element_array), OTP-29.1.1.
        table.lookup_element_list_at(key, position, group, heap)
    } else {
        table.lookup_element_one_at(key, position, group, heap)
    }
}

/// `{Key, Objects}` as returned by `db_copy_key_and_objects_hash`.
pub(crate) fn lookup_pair<H: HeapAlloc>(
    heap: &mut H,
    key: Term,
    objects: Vec<Term>,
) -> Result<Term, VmError> {
    let objects = TermBuilder::new(heap)
        .list_from_iter(objects)
        .map_err(|_| badarg())?;
    TermBuilder::new(heap)
        .tuple(&[key, objects])
        .map_err(|_| badarg())
}

struct ProcessMatchContext(Term, Term, Term);
impl arinsal_ets::match_spec::MatchContext for ProcessMatchContext {
    fn self_pid(&self) -> Option<Term> {
        Some(self.0)
    }

    fn trace_control_word(&self) -> Option<Term> {
        Some(self.1)
    }

    fn trace_operation(
        &self,
        name: &str,
        _arguments: &[Term],
    ) -> Result<Term, arinsal_ets::EtsError> {
        match name {
            "get_seq_token" => Ok(self.2),
            "is_seq_trace" => Ok(if self.2 == Term::NIL {
                Term::atom(arinsal_term::atoms::FALSE)
            } else {
                Term::atom(arinsal_term::atoms::TRUE)
            }),
            _ => Err(arinsal_ets::EtsError::BadArg),
        }
    }
}

/// Charge `used` reductions from a BIF that runs from native code, where the live counter is
/// the one in the process header.
///
/// Port of erts/emulator/beam/bif.h, BUMP_REDS, OTP-29.1.1.
pub(crate) fn bump_direct(process: &mut Process, used: isize) {
    let used = used.clamp(0, i32::MAX as isize) as i32;
    let live = process.heap.abi.fcalls.saturating_sub(used).max(0);
    process.heap.abi.fcalls = live;
}

/// Test a table or trace match specification against a term.
// Port of erts/emulator/beam/erl_db_util.c (match_spec_test_3, match_spec_test), OTP-29.1.1.
pub(crate) fn match_spec_test(
    process: &mut Process,
    against: Term,
    specification: Term,
    dialect: Term,
) -> Result<Term, VmError> {
    let dialect = match dialect.as_atom() {
        Some(value) if Some(value) == ETS_ATOMS.get("table").copied() => MatchDialect::Table,
        Some(value) if Some(value) == ETS_ATOMS.get("trace").copied() => MatchDialect::Trace,
        _ => return Err(badarg()),
    };
    let caller_pid = process.self_pid().ok_or_else(badarg)?;
    let caller = caller_pid.to_term().ok_or_else(badarg)?;
    let seq_token = crate::seq_trace::get_token_term(process, caller_pid)?;
    let trace_control_word =
        Term::small(crate::natives::sys::trace_control_word_value(process)).ok_or_else(badarg)?;
    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
    arinsal_ets::match_spec::match_spec_test(
        against,
        specification,
        dialect,
        &mut heap,
        &ProcessMatchContext(caller, trace_control_word, seq_token),
    )
    .map_err(|error| err(&mut *heap.0, error))
}

/// Compile a table match specification into a reference-counted program.
// Port of erts/emulator/beam/erl_db.c (ets_match_spec_compile_1), OTP-29.1.1.
pub(crate) fn ets_match_spec_compile(process: &mut Process, spec: Term) -> Result<Term, VmError> {
    let program = MatchProgram::compile(spec).map_err(|error| err(&mut process.heap, error))?;
    Ok(program.reference(&mut arinsal_term::ProcessHeapHandle(&mut process.heap)))
}

/// Whether a magic reference owns an ETS match program.
// Port of erts/emulator/beam/erl_db.c (ets_is_compiled_ms_1), OTP-29.1.1.
pub(crate) fn ets_is_compiled_ms(value: Term) -> Term {
    boolean_term(MatchProgram::from_reference(value).is_some())
}

/// Run a compiled program, consing each match onto the accumulator and trapping with the tail.
// Port of erts/emulator/beam/erl_db.c (ets_match_spec_run_r_3), OTP-29.1.1.
pub(crate) fn ets_match_spec_run_r(
    process: &mut Process,
    mut objects: Term,
    compiled: Term,
    mut accumulator: Term,
) -> Result<Term, VmError> {
    if objects != Term::NIL && objects.classify() != TermKind::List {
        return Err(badarg());
    }
    let program = MatchProgram::from_reference(compiled).ok_or_else(badarg)?;
    let mut count = 0;
    while let Some((object, tail)) = list_next(objects) {
        if count == crate::process::CONTEXT_REDS as isize {
            bump_direct(process, isize::MAX);
            const BIF: usize = crate::bif_table::bif_index("ets", "match_spec_run_r", 3);
            return Err(VmError::TrapExport(crate::ExportTrap::new(
                crate::bif_table::trap_export(BIF),
                vec![objects, compiled, accumulator],
            )));
        }
        let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
        if let Some(value) = program
            .run(object, &mut heap)
            .map_err(|error| err(&mut *heap.0, error))?
        {
            accumulator = TermBuilder::new(&mut heap).cons(value, accumulator);
        }
        objects = tail;
        count += 1;
    }
    if objects != Term::NIL {
        return Err(badarg());
    }
    bump_direct(process, count);
    Ok(accumulator)
}

/// Help finish the operation a busy table waits for, then trap so that the BIF runs again.
///
/// Port of erts/emulator/beam/erl_db.c (handle_lacking_permission with DB_BUSY):
/// a process that finds the table busy runs the delete_all or list-insert continuation with its
/// own reductions and then retries.
pub(crate) fn help_busy_table(
    process: &mut Process,
    target: Term,
    own_list_insert: bool,
) -> Result<(), VmError> {
    let group = arinsal_sched::erts_proc_sched_data_ref(process, |esdp| esdp.no() - 1)
        .expect("ETS BIF runs on a normal scheduler");
    help_busy_table_at(process, target, own_list_insert, group)
}

fn help_busy_table_at(
    process: &mut Process,
    target: Term,
    own_list_insert: bool,
    group: usize,
) -> Result<(), VmError> {
    let Some(rt) = process.runtime.as_ref() else {
        return Ok(());
    };
    let tid = {
        let registry = rt.ets.read().unwrap();
        match resolve(&registry, target) {
            Ok(tid) if registry.shared(&tid).is_ok_and(|shared| shared.is_busy()) => tid,
            _ => return Ok(()),
        }
    };
    let rt = process.runtime.ok_or_else(badarg)?;
    let finished = {
        let registry = rt.ets.read().unwrap();
        let Ok(shared) = registry.shared(&tid) else {
            return Ok(());
        };
        continue_busy_table(process, &mut shared.write(), group)
    };
    if own_list_insert && finished {
        return Ok(());
    }
    Err(VmError::Yield)
}

// Port of erts/emulator/beam/erl_db.c (handle_lacking_permission,
// ets_insert_2_list_continuation), OTP-29.1.1.
#[cold]
fn continue_busy_table(process: &mut Process, table: &mut Table, group: usize) -> bool {
    let initial = process.heap.abi.fcalls.max(0) as isize;
    let mut reds = initial;
    let finished = table.continue_busy(&mut reds, group);
    bump_direct(process, if finished { initial - reds } else { isize::MAX });
    finished
}

/// `ets:delete/1` and `ets:internal_delete_all/2`: release the storage a slice of reductions
/// at a time. `ets:delete/1` traps to `ets:delete_trap/1` with its state binary,
/// `ets:internal_delete_all/2` to itself with `(Tid, NItems)`.
///
/// Mark a table deleted, detach it under LCK_WRITE, and free it in reduction-bounded slices.
// Port of erts/emulator/beam/erl_db.c (ets_delete_1, free_table_continue), OTP-29.1.1.
pub(crate) fn ets_delete_1(
    process: &mut Process,
    ctx: &mut RunCtx<'_, Process>,
    target: Term,
) -> Result<Term, VmError> {
    let rt = process.runtime.ok_or_else(badarg)?;
    let caller = direct_caller(process).ok_or_else(badarg)?;
    let caller_pid = ctx.pid();
    let initial = process.heap.abi.fcalls.max(0) as isize;
    let mut reds = initial;
    let esdp = ctx.esdp();
    let mut registry = rt.ets.write().unwrap();
    let (mut garbage, fixations, fixation_nodes, deleting) =
        with_table(process, target, |shared, name, process| {
            let mut table = shared.write();
            let access = db_check_access(shared, &table, process, name, true);
            if access == Err(EtsError::Busy) {
                continue_busy_table(process, &mut table, esdp.no() - 1);
            }
            access?;
            table.mark_deleted();
            let owner = Pid::from_term(table.options.owner).expect("a table owner is a local pid");
            if owner != caller_pid {
                with_owned_tables(
                    ctx,
                    ERTS_PROC_LOCK_MAIN,
                    owner,
                    arinsal_sched::ERTS_P2P_FLG_ALLOW_OTHER_X,
                    |first| arinsal_ets::Db::delete_owned_table(first, shared),
                )
                .expect("the owner stays in the process table while its table is locked")
                .expect("the table is linked to its owner");
                ctx.exit_flags()
                    .fetch_or(arinsal_sched::proc_flags::USING_DB, AtomicOrdering::Relaxed);
                table.options.owner = caller;
                with_owned_tables(ctx, ERTS_PROC_LOCK_MAIN, caller_pid, 0, |first| {
                    arinsal_ets::Db::save_owned_table(first, shared)
                })
                .expect("the deleting process is in the process table")
                .expect("the deleting process can link the table");
            }
            Ok(registry.detach_locked(shared, table, |deleting| {
                crate::natives::erl_db::delete_sched_table(esdp, deleting);
            }))
        })
        .map_err(|error| err(&mut process.heap, error))?;
    drop(registry);
    let fixation_work = free_table_fixations(process, ctx, caller_pid, fixation_nodes)?;
    debug_assert_eq!(fixation_work, fixations);
    reds -= fixation_work as isize;
    if !garbage.step(&mut reds) {
        bump_direct(process, isize::MAX);
        let state = crate::natives::erl_db::new_free_state(process, deleting, garbage);
        return Err(VmError::TrapExport(crate::ExportTrap::new(
            crate::natives::erl_db::ets_delete_trap_export(),
            vec![state],
        )));
    }
    finish_free_table(ctx, ERTS_PROC_LOCK_MAIN, deleting, caller_pid, 0);
    bump_direct(process, initial - reds);
    Ok(Term::atom(arinsal_term::atoms::TRUE))
}

/// Delete all objects under LCK_WRITE or return the count held by a resumed deletion.
// Port of erts/emulator/beam/erl_db.c (ets_internal_delete_all_2), OTP-29.1.1.
pub(crate) fn ets_internal_delete_all_2(
    process: &mut Process,
    target: Term,
    count: Term,
    group: usize,
) -> Result<Term, VmError> {
    let initial = process.heap.abi.fcalls.max(0) as isize;
    let mut reds = initial;
    let (holder, continued_tid) = db_get_write_table(
        process,
        target,
        group,
        |shared, _| TableGuard::Write(shared.write()),
        |table, process| {
            if count != Term::atom(arinsal_term::atoms::UNDEFINED) {
                return Ok((count, None));
            }
            let TableGuard::Write(table) = table else {
                unreachable!("deleting all objects takes LCK_WRITE");
            };
            let nitems = table.len();
            let mut garbage = table.take_garbage(false);
            let done = table.free_garbage(&mut garbage, &mut reds);
            let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
            let holder = TermBuilder::new(&mut heap).int_from_i128(nitems as i128);
            if done {
                return Ok((holder, None));
            }
            table.begin_busy_delete_all(garbage);
            let tid = if target.as_atom().is_some() {
                table.tid_term(&mut heap)?
            } else {
                target
            };
            Ok((holder, Some(tid)))
        },
    )
    .map_err(|error| err(&mut process.heap, error))?;
    if let Some(tid) = continued_tid {
        bump_direct(process, isize::MAX);
        return Err(VmError::TrapExport(crate::ExportTrap::new(
            crate::bif_table::trap_export(crate::bif_table::BIF_ETS_INTERNAL_DELETE_ALL_2),
            vec![tid, holder],
        )));
    }
    bump_direct(process, initial - reds);
    Ok(holder)
}

/// Fix a table for `caller`, stamping the first fixation with the current times.
///
/// Port of erts/emulator/beam/erl_db.c, fix_table_locked, OTP-29.1.1.
pub(crate) fn fix_table(
    heap: &mut arinsal_term::ProcessHeapHandle<'_>,
    table: &Table,
    caller: Term,
    process_fixations: &mut arinsal_ets::raw::ProcessFixations,
) -> Result<(), VmError> {
    let micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| badarg())?
        .as_micros();
    let system_time = TermBuilder::new(heap)
        .tuple(&[
            Term::small((micros / 1_000_000_000_000) as i64).ok_or_else(badarg)?,
            Term::small(((micros / 1_000_000) % 1_000_000) as i64).ok_or_else(badarg)?,
            Term::small((micros % 1_000_000) as i64).ok_or_else(badarg)?,
        ])
        .map_err(|_| system_limit())?;
    let monotonic_time =
        TermBuilder::new(heap).int_from_i128(arinsal_sched::erl_time_sup::monotonic_time_nanos());
    table
        .fix_table_for_at(caller, system_time, monotonic_time, process_fixations)
        .map_err(|error| err(&mut *heap.0, error))
}

mod select_chunk;

/// `ets:select/1,2,3`, `select_reverse/2,3`, `match/1,2,3`, `match_object/1,2,3` and
/// `select_count/2`: a cycle visits up to 1000 objects, charges a reduction for each and
/// traps as `ets:select_trap/1` (`ets:count_trap/1`) on a hash table and as `ets:select/1`
/// (`ets:count_trap/1`) on an ordered one, until the table is exhausted or, for a chunk, the
/// page is full. A hash table another process may write is fixed while the call is trapped.
/// A chunk of an ordered table always traps to `ets:reverse/3`, which returns the page.
/// `Ok(None)` leaves a call that names one key of an ordered table to the caller.
///
/// Port of erts/emulator/beam/erl_db.c (ets_match_2, ets_match_3, ets_select2, ets_select3,
/// ets_select_trap_1, ets_select1, ets_select_count_2, ets_select_count_1), erl_db_hash.c
/// (match_traverse, match_traverse_continue, the select_chunk_* and select_count_*
/// callbacks, db_select_continue_hash) and erl_db_tree.c (db_select_tree_common,
/// db_select_chunk_tree_common, db_select_continue_tree_common, db_select_count_tree_common,
/// db_select_count_continue_tree_common, ets_select_reverse), OTP-29.1.1.
fn ets_select(
    process: &mut Process,
    target: Term,
    specification: Option<(Term, Option<Term>)>,
    reverse: bool,
    count: bool,
    compile: impl FnOnce(Term) -> Result<Option<MatchProgram>, EtsError>,
) -> Result<Term, VmError> {
    use arinsal_ets::IterSafety;
    use select_chunk::{HashSelectContext, TreeSelectContext};
    let caller_pid = process.self_pid().ok_or_else(badarg)?;
    let caller = caller_pid.to_term().ok_or_else(badarg)?;
    let rt = process.runtime.ok_or_else(badarg)?;
    let items = if specification.is_none() {
        if end_of_table(target) {
            return Ok(Term::atom(arinsal_term::atoms::EOT));
        }
        Some(select_chunk::continuation_items(target)?)
    } else {
        None
    };
    let empty_result = |chunked: bool| -> Result<Term, VmError> {
        if chunked {
            Ok(Term::atom(arinsal_term::atoms::EOT))
        } else if count {
            Term::small(0).ok_or_else(badarg)
        } else {
            Ok(Term::NIL)
        }
    };
    let group = arinsal_sched::erts_proc_sched_data_ref(process, |esdp| esdp.no() - 1)
        .expect("ETS selection runs on a normal scheduler");
    let target = items.as_ref().map_or(target, |items| items[0]);
    let mut unfix = None;
    let result = db_get_read_table(process, target, group, |table, process| {
        Ok((|| {
            let initial = if let Some((spec, limit)) = specification {
                let chunk = match limit {
                    Some(limit) => limit
                        .as_small()
                        .and_then(|n| usize::try_from(n).ok())
                        .filter(|&n| n > 0)
                        .ok_or_else(badarg)?,
                    None => 0,
                };
                let Some(program) = compile(spec).map_err(|error| err(&mut process.heap, error))?
                else {
                    return empty_result(chunk > 0);
                };
                Some((program, chunk))
            } else {
                None
            };
            if table.is_hash() {
                let context = match initial {
                    Some((program, chunk)) => HashSelectContext {
                        slot: None,
                        matches: Term::NIL,
                        got: 0,
                        safety: None,
                        reference: None,
                        program,
                        chunk,
                    },
                    None if count => select_chunk::decode_count(items.as_deref().unwrap())?,
                    None => select_chunk::decode_hash(items.as_deref().unwrap())?,
                };
                let result = db_select_hash(process, table, target, &context, count, caller);
                if context
                    .safety
                    .is_some_and(|safety| safety != IterSafety::Safe)
                    && !matches!(result, Err(VmError::TrapExport(_)))
                {
                    unfix = Some(table.tid());
                }
                result
            } else {
                let context = match initial {
                    Some((program, chunk)) => TreeSelectContext {
                        last_key: None,
                        end_condition: Term::NIL,
                        accum: Term::NIL,
                        got: 0,
                        reference: None,
                        program,
                        chunk,
                        reverse,
                    },
                    None if count => select_chunk::decode_tree_count(items.as_deref().unwrap())?,
                    None => select_chunk::decode_tree(items.as_deref().unwrap())?,
                };
                db_select_tree(process, table, target, &context, count)
            }
        })())
    })
    .map_err(|error| err(&mut process.heap, error))?;
    if let Some(tid) = unfix {
        unfix_table(process, rt, tid, caller);
    }
    result
}

// Port of erts/emulator/beam/erl_db_hash.c (db_select_hash, db_select_continue_hash,
// db_select_count_hash, select_chunk_on_loop_ended, on_simple_trap), OTP-29.1.1.
fn db_select_hash(
    process: &mut Process,
    table: &Table,
    target: Term,
    context: &select_chunk::HashSelectContext,
    count: bool,
    caller: Term,
) -> Result<Term, VmError> {
    use arinsal_ets::{HASH_SELECT_ITERATIONS, IterSafety};

    let program = &context.program;
    let safety = context
        .safety
        .unwrap_or_else(|| table.iteration_safety(caller));
    let local_fix = context.safety.is_none() && safety == IterSafety::Unsafe;
    if local_fix {
        table.local_fix_hash();
    }
    let scan = if count {
        table
            .db_select_count_hash(program, context.slot)
            .map(|(end, counted)| (end, Term::NIL, context.got + counted))
    } else {
        table.db_select_hash(
            program,
            context.slot,
            arinsal_ets::Chunk {
                size: context.chunk,
                held: context.got,
            },
            context.matches,
            &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
        )
    };
    // ets_select2/3 install the process fixation while the local fixation is held.
    let fixed = if context.safety.is_none()
        && safety != IterSafety::Safe
        && scan.as_ref().is_ok_and(|(end, ..)| end.trap_slot.is_some())
    {
        with_current_fixed_tables(process, |fixations, process| {
            let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
            fix_table(&mut heap, table, caller, fixations)
        })
        .map(|()| true)
    } else {
        Ok(false)
    };
    if local_fix {
        table.local_unfix_hash();
    }
    if fixed? {
        let runtime = process.runtime.ok_or_else(badarg)?;
        let pid = process.self_pid().ok_or_else(badarg)?;
        let _ = runtime.publish_proc_flag(pid, arinsal_sched::proc_flags::USING_DB);
    }
    let (end, matches, got) = scan.map_err(|error| err(&mut process.heap, error))?;
    let visited = HASH_SELECT_ITERATIONS - end.iterations_left;
    let eot = Term::atom(arinsal_term::atoms::EOT);
    if let Some(slot) = end.trap_slot {
        bump_direct(process, isize::MAX);
        let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
        let tid = if context.reference.is_none() && target.as_atom().is_some() {
            table
                .tid_term(&mut heap)
                .map_err(|error| err(&mut *heap.0, error))?
        } else {
            target
        };
        let reference = context
            .reference
            .unwrap_or_else(|| program.reference(&mut heap));
        let (continuation, export) = if count {
            let continuation = select_chunk::count_trap_continuation(
                &mut heap, tid, reference, slot, got, safety,
            )?;
            (
                continuation,
                crate::natives::erl_db::ets_count_trap_export(),
            )
        } else {
            let continuation = select_chunk::hash_trap_continuation(
                &mut heap,
                tid,
                reference,
                slot,
                context.chunk,
                (matches, got),
                safety,
            )?;
            (
                continuation,
                crate::natives::erl_db::ets_select_trap_export(),
            )
        };
        return Err(VmError::TrapExport(crate::ExportTrap::new(
            export,
            vec![continuation],
        )));
    }
    if context.chunk != 0 && context.reference.is_none() && visited == 0 {
        return Ok(eot);
    }
    bump_direct(process, visited);
    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
    if count {
        return Ok(TermBuilder::new(&mut heap).int_from_i128(got as i128));
    }
    if context.chunk == 0 {
        return Ok(matches);
    }
    let tid = if context.reference.is_none() && target.as_atom().is_some() {
        table
            .tid_term(&mut heap)
            .map_err(|error| err(&mut *heap.0, error))?
    } else {
        target
    };
    select_chunk::hash_loop_ended(
        &mut heap,
        tid,
        program,
        context.chunk,
        (matches, got),
        end.chunk_slot,
        context.reference,
    )
}

// Port of erts/emulator/beam/erl_db_tree.c (db_select_tree_common, db_select_chunk_tree_common,
// db_select_continue_tree_common, db_select_count_tree_common), OTP-29.1.1.
fn db_select_tree(
    process: &mut Process,
    table: &Table,
    target: Term,
    context: &select_chunk::TreeSelectContext,
    count: bool,
) -> Result<Term, VmError> {
    use arinsal_ets::TREE_SELECT_ITERATIONS;

    let program = &context.program;
    let chunk = context.chunk;
    let backwards = context.reverse != (chunk == 0);
    let (end, accum, got) = if count {
        table
            .db_select_count_tree(program, context.last_key)
            .map(|(end, counted)| (end, Term::NIL, context.got + counted))
    } else {
        table.db_select_tree(
            program,
            backwards,
            context.last_key,
            (chunk, context.got, context.accum),
            &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
        )
    }
    .map_err(|error| err(&mut process.heap, error))?;
    bump_direct(process, TREE_SELECT_ITERATIONS - end.iterations_left);
    let page_full = chunk > 0 && got == chunk;
    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
    let eot = Term::atom(arinsal_term::atoms::EOT);
    let mut continuation = eot;
    if let Some(key) = &end.resume_key
        && (page_full
            || context.reference.is_none()
            || !arinsal_ets::past_end_condition(context.end_condition, backwards, key.term()))
    {
        let bound = if context.reference.is_some() {
            context.end_condition
        } else {
            copy_term(end.end_condition, &mut heap).map_err(|_| badarg())?
        };
        let reference = context
            .reference
            .unwrap_or_else(|| program.reference(&mut heap));
        let (term, export) = if count {
            let term = select_chunk::tree_count_continuation(
                &mut heap, target, reference, key, bound, got,
            )?;
            (term, crate::natives::erl_db::ets_count_trap_export())
        } else {
            let term = select_chunk::tree_continuation(
                &mut heap,
                target,
                reference,
                chunk,
                context.reverse,
                key,
                bound,
                if page_full {
                    (Term::NIL, 0)
                } else {
                    (accum, got)
                },
            )?;
            (
                term,
                crate::bif_table::trap_export(crate::bif_table::BIF_ETS_SELECT_1),
            )
        };
        if !page_full {
            return Err(VmError::TrapExport(crate::ExportTrap::new(
                export,
                vec![term],
            )));
        }
        continuation = term;
    }
    if count {
        return Ok(TermBuilder::new(&mut heap).int_from_i128(got as i128));
    }
    if chunk == 0 {
        return Ok(accum);
    }
    if got == 0 {
        return Ok(eot);
    }
    if end.key_bound {
        return TermBuilder::new(&mut heap)
            .tuple(&[accum, eot])
            .map_err(|_| badarg());
    }
    Err(VmError::TrapExport(crate::ExportTrap::new(
        ets_reverse_export(),
        vec![accum, Term::NIL, continuation],
    )))
}

/// Run the OTP hash or ordered `select_delete` / `select_replace` traversal.
// Port of erts/emulator/beam/erl_db.c (ets_internal_select_delete_2,
// ets_select_delete_trap_1, ets_select_replace_2, ets_select_replace_1),
// erl_db_hash.c (db_select_delete_hash, db_select_replace_hash), and erl_db_tree.c
// (db_select_delete_tree_common, db_select_replace_tree_common), OTP-29.1.1.
pub(crate) fn ets_select_modify(
    process: &mut Process,
    target: Term,
    specification: Option<Term>,
    operation: arinsal_ets::SelectModify,
) -> Result<Term, VmError> {
    use arinsal_ets::{IterSafety, ScanPosition, SelectModify};
    let continuing = specification.is_none();
    let continuation_items = if continuing {
        Some(select_chunk::continuation_items(target)?)
    } else {
        None
    };
    let rt = process.runtime.ok_or_else(badarg)?;
    let caller_pid = process.self_pid().ok_or_else(badarg)?;
    let caller = caller_pid.to_term().ok_or_else(badarg)?;
    let target = continuation_items.as_ref().map_or(target, |items| items[0]);
    let group = arinsal_sched::erts_proc_sched_data_ref(process, |esdp| esdp.no() - 1)
        .expect("ETS selection runs on a normal scheduler");
    let result = db_get_write_table(
        process,
        target,
        group,
        |shared, group| {
            if shared.options().is_fine_locked_hash() {
                TableGuard::Read(shared.read_at(group))
            } else {
                TableGuard::Write(shared.write())
            }
        },
        |table, process| {
            Ok((|| {
                if operation == SelectModify::Replace && table.options.table_type == TableType::Bag
                {
                    return Err(badarg_cause(&mut process.heap, "table_type"));
                }

                let hash = table.is_hash();
                let (program, reference, mut total, safety, hash_from, tree_after) =
                    if let Some(items) = continuation_items.as_ref() {
                        if hash {
                            let run = select_chunk::decode_count(items)?;
                            let safety = run.safety.ok_or_else(badarg)?;
                            (run.program, run.reference, run.got, safety, run.slot, None)
                        } else {
                            let run = select_chunk::decode_tree_count(items)?;
                            (
                                run.program,
                                run.reference,
                                run.got,
                                IterSafety::Safe,
                                None,
                                run.last_key.map(|key| (key, run.end_condition)),
                            )
                        }
                    } else {
                        let specification =
                            specification.expect("initial ETS selection has a specification");
                        if specification == Term::NIL {
                            return Term::small(0).ok_or_else(badarg);
                        }
                        let program = MatchProgram::compile(specification)
                            .map_err(|error| err(&mut process.heap, error))?;
                        (
                            program,
                            None,
                            0,
                            if hash {
                                table.iteration_safety(caller)
                            } else {
                                IterSafety::Safe
                            },
                            None,
                            None,
                        )
                    };
                let (trap_position, iterations_left, changed, end_condition, key_bound) = if hash {
                    let fixated_by_me = if continuing {
                        usize::from(
                            table.options.protection == Protection::Public
                                || !arinsal_term::exact_eq(table.options.owner, caller),
                        )
                    } else {
                        usize::from(table.options.write_concurrency != WriteConcurrency::Disabled)
                    };
                    let local_fix = !continuing && safety == IterSafety::Unsafe;
                    if local_fix {
                        table.local_fix_hash();
                    }
                    let cycle = (|| {
                        let scheduler_reductions = if operation == SelectModify::Delete
                            && table.options.decentralized_counters
                        {
                            arinsal_sched::erts_proc_sched_data_ref(process, |esdp| {
                                esdp.reductions()
                            })
                            .unwrap_or_default()
                        } else {
                            0
                        };
                        let (end, changed) = match &mut *table {
                            TableGuard::Read(table) => table.hash_modify_cycle_shared(
                                &program,
                                operation,
                                hash_from,
                                fixated_by_me,
                                scheduler_reductions,
                                total,
                            ),
                            TableGuard::Write(table) => table.hash_modify_cycle(
                                &program,
                                operation,
                                hash_from,
                                fixated_by_me,
                                scheduler_reductions,
                                total,
                            ),
                        }
                        .map_err(|error| err(&mut process.heap, error))?;
                        if end.trap_slot.is_some() && !continuing && safety != IterSafety::Safe {
                            with_current_fixed_tables(process, |process_fixations, process| {
                                let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
                                fix_table(&mut heap, table, caller, process_fixations)
                            })?;
                            let _ = rt
                                .publish_proc_flag(caller_pid, arinsal_sched::proc_flags::USING_DB);
                        }
                        Ok::<_, VmError>((end, changed))
                    })();
                    if local_fix {
                        table.local_unfix_hash();
                    }
                    let (end, changed) = cycle?;
                    (
                        end.trap_slot.map(ScanPosition::Slot),
                        end.iterations_left,
                        changed,
                        Term::NIL,
                        false,
                    )
                } else {
                    let (end, end_condition) = table
                        .tree_modify_cycle(&program, operation, tree_after)
                        .map_err(|error| err(&mut process.heap, error))?;
                    let changed = end.changed;
                    (
                        end.resume_key.map(ScanPosition::After),
                        end.iterations_left,
                        changed,
                        end_condition,
                        end.key_bound,
                    )
                };
                total += changed;
                let used = arinsal_ets::HASH_SELECT_ITERATIONS - iterations_left;
                let charge = if key_bound {
                    0
                } else if operation == SelectModify::Replace {
                    let replaced = if hash { total } else { changed };
                    (used + replaced.min(2000) as isize).min(2000)
                } else {
                    used
                };
                if let Some(position) = trap_position {
                    bump_direct(process, if hash { isize::MAX } else { charge });
                    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
                    // on_simple_trap converts a name using the table already locked by the BIF.
                    let tid_term = if hash && reference.is_none() && target.as_atom().is_some() {
                        table
                            .tid_term(&mut heap)
                            .map_err(|error| err(&mut *heap.0, error))?
                    } else {
                        target
                    };
                    let reference = reference.unwrap_or_else(|| program.reference(&mut heap));
                    let continuation = match position {
                        ScanPosition::Slot(slot) => select_chunk::count_trap_continuation(
                            &mut heap, tid_term, reference, slot, total, safety,
                        )?,
                        ScanPosition::After(key) => {
                            let end = if continuing {
                                end_condition
                            } else {
                                copy_term(end_condition, &mut heap).map_err(|_| badarg())?
                            };
                            select_chunk::tree_count_continuation(
                                &mut heap, tid_term, reference, &key, end, total,
                            )?
                        }
                    };
                    let export = match operation {
                        SelectModify::Delete => {
                            crate::natives::erl_db::ets_select_delete_trap_export()
                        }
                        SelectModify::Replace => crate::natives::erl_db::ets_replace_trap_export(),
                    };
                    return Err(VmError::TrapExport(crate::ExportTrap::new(
                        export,
                        vec![continuation],
                    )));
                }
                bump_direct(process, charge);
                if continuing && hash && safety != IterSafety::Safe {
                    with_current_fixed_tables(process, |process_fixations, _| {
                        unfix_table_locked(table, caller, process_fixations)
                    })
                    .map_err(|error| err(&mut process.heap, error))?;
                }
                Ok(
                    TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
                        .int_from_i128(total as i128),
                )
            })())
        },
    );
    result.map_err(|error| err(&mut process.heap, error))?
}

/// Resume selection with the continuation's table and match program.
// Port of erts/emulator/beam/erl_db.c (ets_select1, ets_select_trap_1, ets_select_count_1), OTP-29.1.1.
pub(crate) fn ets_select1(
    process: &mut Process,
    continuation: Term,
    count: bool,
) -> Result<Term, VmError> {
    ets_select(process, continuation, None, false, count, |spec| {
        MatchProgram::compile(spec).map(Some)
    })
}

/// Start a full or chunked selection.
// Port of erts/emulator/beam/erl_db.c (ets_select2, ets_select3, ets_select_reverse_2/3, ets_select_count_2), OTP-29.1.1.
pub(crate) fn ets_select2(
    process: &mut Process,
    table: Term,
    spec: Term,
    chunk: Option<Term>,
    reverse: bool,
    count: bool,
) -> Result<Term, VmError> {
    ets_select(
        process,
        table,
        Some((spec, chunk)),
        reverse,
        count,
        |spec| {
            if spec == Term::NIL {
                Ok(None)
            } else {
                MatchProgram::compile(spec).map(Some)
            }
        },
    )
}

/// Select pattern bindings or their complete matching objects.
// Port of erts/emulator/beam/erl_db.c (ets_match_2/3, ets_match_object_2/3), OTP-29.1.1.
pub(crate) fn ets_match(
    process: &mut Process,
    table: Term,
    pattern: Term,
    chunk: Option<Term>,
    objects: bool,
) -> Result<Term, VmError> {
    ets_select(
        process,
        table,
        Some((pattern, chunk)),
        false,
        false,
        |pattern| MatchProgram::from_pattern(pattern, objects).map(Some),
    )
}

// Port of erts/emulator/beam/erl_db.c (unfix_table_locked), OTP-29.1.1.
pub(crate) fn unfix_table_locked(
    table: &mut TableGuard<'_>,
    caller: Term,
    process: &mut arinsal_ets::raw::ProcessFixations,
) -> Result<(), EtsError> {
    match table {
        TableGuard::Read(table) => table.unfix_table_for_shared(caller, process),
        TableGuard::Write(table) => {
            table.safe_fixtable_for_at(caller, false, Term::NIL, Term::NIL, process)
        }
    }
}

/// Release the fixation a trapped traversal held.
///
/// Port of erts/emulator/beam/erl_db.c, unfix_table_locked, OTP-29.1.1.
fn unfix_table(process: &mut Process, rt: &crate::process::Runtime, tid: Tid, caller: Term) {
    let registry = rt.ets.read().unwrap();
    let shared = tid.with_table_lock(|table| table.options().is_fine_locked_hash());
    if let Some(shared) = shared
        && let Ok(mut table) = table_guard(&registry, &tid, shared, &mut process.heap)
    {
        let _ = with_current_fixed_tables(process, |process_fixations, _| {
            unfix_table_locked(&mut table, caller, process_fixations)
        });
    }
}

// Port of erl_flxctr.c (`erts_flxctr_read_ctx_bin_dtor`).
arinsal_term::magic_payload!(DecentralizedReadSnapshotInfo => erts_flxctr_read_ctx_bin_dtor);
// Port of erl_flxctr.c (`erts_flxctr_wait_dtor`).
arinsal_term::magic_payload!(ErtsFlxCtrWakeUpLaterInfo => erts_flxctr_wait_dtor);

/// Port of erts/emulator/beam/erl_flxctr.c (`DecentralizedReadSnapshotInfo`), OTP-29.1.1.
struct DecentralizedReadSnapshotInfo {
    later_op: ErtsThrPrgrLaterOp,
    runtime: &'static crate::process::Runtime,
    pid: Pid,
    work: arinsal_ets::flxctr::BegunSnapshot,
    completed: AtomicBool,
    result: [AtomicIsize; arinsal_ets::flxctr::ATOMICS_PER_CACHE_LINE],
    structure_words: usize,
}

impl DecentralizedReadSnapshotInfo {
    fn counters(&self) -> arinsal_ets::CounterValues {
        arinsal_ets::CounterValues {
            size: self.result[arinsal_ets::NITEMS_COUNTER_ID].load(AtomicOrdering::Acquire),
            memory_words: self.structure_words
                + self.result[arinsal_ets::MEM_COUNTER_ID]
                    .load(AtomicOrdering::Acquire)
                    .max(0) as usize,
        }
    }
}

/// Port of erts/emulator/beam/erl_flxctr.c (`ErtsFlxCtrWakeUpLaterInfo`), OTP-29.1.1.
struct ErtsFlxCtrWakeUpLaterInfo {
    later_op: ErtsThrPrgrLaterOp,
    runtime: &'static crate::process::Runtime,
    pid: Pid,
}

/// `erts_flxctr_is_snapshot_result` and `erts_flxctr_get_snapshot_result_after_trap`.
fn snapshot_result_of(term: Term) -> Option<arinsal_ets::CounterValues> {
    term.with_magic_payload::<DecentralizedReadSnapshotInfo, _>(
        DecentralizedReadSnapshotInfo::counters,
    )
}

fn retain_magic_for_later(bin: &MagicBin) -> *mut () {
    std::mem::forget(bin.clone());
    MagicBin::as_ptr(bin) as *mut ()
}

struct NoopHost;

impl arinsal_ets::flxctr::SnapshotHost for NoopHost {
    fn suspend_and_run_later(&mut self, _op: Box<dyn FnOnce() + Send + 'static>) {
        unreachable!("a centralized snapshot does not suspend");
    }
}

/// Port of erts/emulator/beam/erl_flxctr.c:299-318 (snapshot magic bin + later op), OTP-29.1.1.
fn schedule_snapshot_later_op(
    process: &mut Process,
    ctx: Option<&mut RunCtx<'_, crate::Process>>,
    bin: MagicBin,
) -> Result<(), VmError> {
    let Some(ctx) = ctx else {
        return Err(needs_context());
    };
    crate::suspend::suspend_self(process);
    crate::bif_traps::vbump_all_reds(process);
    let lop = crate::code_ix::raw_magic_payload::<DecentralizedReadSnapshotInfo>(&bin)
        .later_op
        .as_list_node();
    let data = retain_magic_for_later(&bin);
    ctx.erts_schedule_thr_prgr_later_op(thr_prg_wake_up_and_count, data, lop);
    Ok(())
}

/// Port of erts/emulator/beam/erl_flxctr.c:154 (`suspend_until_thr_prg`), OTP-29.1.1.
fn suspend_until_thr_prg(
    process: &mut Process,
    ctx: Option<&mut RunCtx<'_, crate::Process>>,
    pid: Pid,
) -> Result<(), VmError> {
    let (Some(runtime), Some(ctx)) = (process.runtime, ctx) else {
        return Err(needs_context());
    };
    let bin = MagicBin::with_erts_payload_size(
        ErtsFlxCtrWakeUpLaterInfo {
            later_op: ErtsThrPrgrLaterOp::new(),
            runtime,
            pid,
        },
        std::mem::size_of::<ErtsFlxCtrWakeUpLaterInfo>(),
    );
    crate::suspend::suspend_self(process);
    crate::bif_traps::vbump_all_reds(process);
    let lop = crate::code_ix::raw_magic_payload::<ErtsFlxCtrWakeUpLaterInfo>(&bin)
        .later_op
        .as_list_node();
    let data = retain_magic_for_later(&bin);
    ctx.erts_schedule_thr_prgr_later_op(thr_prg_wake_up_later, data, lop);
    Ok(())
}

/// Port of erts/emulator/beam/erl_flxctr.c:125 (`thr_prg_wake_up_later`), OTP-29.1.1.
fn thr_prg_wake_up_later(data: *mut ()) {
    let bin = crate::code_ix::magic_from_later_data(data);
    let info = crate::code_ix::raw_magic_payload::<ErtsFlxCtrWakeUpLaterInfo>(&bin);
    crate::natives::code::resume_suspended(info.runtime, info.pid);
}

/// Port of erts/emulator/beam/erl_flxctr.c:75 (`thr_prg_wake_up_and_count`), OTP-29.1.1.
fn thr_prg_wake_up_and_count(data: *mut ()) {
    let bin = crate::code_ix::magic_from_later_data(data);
    let info = crate::code_ix::raw_magic_payload::<DecentralizedReadSnapshotInfo>(&bin);
    if !info.completed.swap(true, AtomicOrdering::AcqRel) {
        let mut values = [0isize; arinsal_ets::flxctr::ATOMICS_PER_CACHE_LINE];
        info.work.complete(&mut values);
        for (slot, value) in info.result.iter().zip(values) {
            slot.store(value, AtomicOrdering::Release);
        }
    }
    crate::natives::code::resume_suspended(info.runtime, info.pid);
}

/// `ets:info/1` and the `size` and `memory` items of `ets:info/2`: the table counters are read
/// as one snapshot. A decentralized table swaps its counter array, suspends the caller until
/// thread progress and traps with the snapshot (`ets_info_1`/`ets_info_2` of erl_db.c);
/// `Ok(None)` leaves every other item to the generic path.
// Port of erts/emulator/beam/erl_db.c (ets_info_1, ets_info_2) and erl_flxctr.c
// (erts_flxctr_snapshot), OTP-29.1.1.
pub(crate) fn info_counters(
    process: &mut Process,
    ctx: Option<&mut RunCtx<'_, crate::Process>>,
    caller_pid: Pid,
    args: &[Term],
) -> Result<Option<Term>, VmError> {
    let rt = process.runtime.ok_or_else(badarg)?;
    let am_memory = ETS_ATOMS.get("memory").copied();
    let key = match args {
        [snapshot, key] => {
            if let Some(counters) = snapshot_result_of(*snapshot) {
                let value = if key.as_atom() == am_memory {
                    counters.memory_words as i128
                } else {
                    counters.size as i128
                };
                // Port of erts/emulator/beam/big.c (erts_make_integer), OTP-29.1.1.
                let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
                return Ok(Some(TermBuilder::new(&mut heap).int_from_i128(value)));
            }
            match info_item_name(*key) {
                Some(name @ ("size" | "memory")) => Some(name),
                _ => return Ok(None),
            }
        }
        _ => None,
    };
    // `ets:info/1` after the trap gets `{Snapshot, Table}`.
    let (table_arg, mut snapshot) = match args {
        [table] => {
            // SAFETY: the argument is in the caller's live process heap.
            match unsafe { table.tuple_ref() } {
                Some(pair) if pair.len() == 2 => {
                    let state = snapshot_result_of(pair.get(0).unwrap());
                    match state {
                        Some(counters) => (pair.get(1).unwrap(), Some(counters)),
                        None => (*table, None),
                    }
                }
                _ => (*table, None),
            }
        }
        [table, _] => (*table, None),
        _ => return Ok(None),
    };
    let registry = rt.ets.read().unwrap();
    let tid = match resolve(&registry, table_arg) {
        Ok(tid) => tid,
        Err(ResolveFail::Missing) => {
            return Ok(Some(Term::atom(arinsal_term::atoms::UNDEFINED)));
        }
        Err(ResolveFail::BadType) => return Err(badarg_cause(&mut process.heap, "type")),
    };
    let table = table_guard(&registry, &tid, true, &mut process.heap)?;
    let schedulers = if key == Some("size") {
        1
    } else {
        rt.scheduler()?.scheduler_count()
    };
    enum TrapKind {
        Wait,
        Snapshot(MagicBin),
    }
    let mut trap_with = None;
    if snapshot.is_none() {
        let counters = table.counters();
        if ctx.is_none() && counters.is_decentralized() {
            // The direct call cannot suspend the process: the scheduler path takes the snapshot.
            return Err(needs_context());
        }
        if !counters.is_decentralized() {
            match counters.snapshot(&mut NoopHost) {
                arinsal_ets::flxctr::SnapshotResult::Done(values) => {
                    snapshot = Some(arinsal_ets::CounterValues {
                        size: values[arinsal_ets::NITEMS_COUNTER_ID],
                        memory_words: table.structure_memory_words_for_schedulers(schedulers)
                            + values[arinsal_ets::MEM_COUNTER_ID].max(0) as usize,
                    });
                }
                _ => return Err(badarg()),
            }
        } else if let Some(work) = counters.try_begin_snapshot() {
            let runtime = process.runtime.ok_or_else(needs_context)?;
            trap_with = Some(TrapKind::Snapshot(MagicBin::with_erts_payload_size(
                DecentralizedReadSnapshotInfo {
                    later_op: ErtsThrPrgrLaterOp::new(),
                    runtime,
                    pid: caller_pid,
                    work,
                    completed: AtomicBool::new(false),
                    result: std::array::from_fn(|_| AtomicIsize::new(0)),
                    structure_words: table.structure_memory_words_for_schedulers(schedulers),
                },
                std::mem::size_of::<DecentralizedReadSnapshotInfo>(),
            )));
        } else {
            trap_with = Some(TrapKind::Wait);
        }
    }
    if let Some(kind) = trap_with {
        // `db_unlock` before the trap.
        drop(table);
        drop(registry);
        let state_term = match &kind {
            TrapKind::Snapshot(bin) => Some(
                TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
                    .magic_ref(bin.clone()),
            ),
            TrapKind::Wait => None,
        };
        match kind {
            TrapKind::Wait => suspend_until_thr_prg(process, ctx, caller_pid)?,
            TrapKind::Snapshot(bin) => {
                schedule_snapshot_later_op(process, ctx, bin)?;
            }
        }
        let trap_args = if args.len() == 2 {
            vec![state_term.unwrap_or(args[0]), args[1]]
        } else if let Some(state) = state_term {
            // Port of erts/emulator/beam/erl_db.c (ets_info_1), OTP-29.1.1.
            let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
            let tuple = TermBuilder::new(&mut heap).tuple2(state, table_arg);
            vec![tuple]
        } else {
            vec![table_arg]
        };
        let bif_number = if args.len() == 2 {
            crate::bif_table::BIF_ETS_INFO_2
        } else {
            crate::bif_table::BIF_ETS_INFO_1
        };
        return Err(VmError::TrapExport(crate::ExportTrap::new(
            crate::bif_table::trap_export(bif_number),
            trap_args,
        )));
    }
    let counters = snapshot.expect("the snapshot is complete");
    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
    let node = Term::atom(arinsal_term::atoms::NONAME);
    let value = match key {
        Some(key) => {
            table.info_item_with_counters(key, node, &mut heap, schedulers, Some(counters))
        }
        None => table.info_list_with_counters(node, &mut heap, schedulers, Some(counters)),
    };
    value
        .map(Some)
        .map_err(|error| err(&mut process.heap, error))
}

/// Apply element replacements inside the table's write-record lock.
// Port of erts/emulator/beam/erl_db.c (do_update_element, ets_update_element_3/4), OTP-29.1.1.
pub(crate) fn ets_update_element(
    process: &mut Process,
    target: Term,
    key: Term,
    operations: Term,
    default: Option<Term>,
    group: usize,
) -> Result<Term, VmError> {
    let result = db_get_write_table(process, target, group, db_lock_write_rec, |table, _| {
        let default = default_object(table, default)?;
        let operations = update_list(operations, |entry| match tuple_items(entry)?.as_slice() {
            [position_term, value] => Some((position(*position_term)?, *value)),
            _ => None,
        });
        match table {
            TableGuard::Read(table) => table.update_element_shared(key, &operations, default),
            TableGuard::Write(table) => table.update_element(key, &operations, default),
        }
    });
    result
        .map(boolean_term)
        .map_err(|error| err(&mut process.heap, error))
}

/// Verify and apply counter operations through the table's write-record lock.
// Port of erts/emulator/beam/erl_db.c (do_update_counter, ets_update_counter_3/4), OTP-29.1.1.
pub(crate) fn ets_update_counter(
    process: &mut Process,
    target: Term,
    key: Term,
    operation: Term,
    default: Option<Term>,
    group: usize,
) -> Result<Term, VmError> {
    let result = db_get_write_table(
        process,
        target,
        group,
        db_lock_write_rec,
        #[inline(always)]
        |table, process| {
            let default = default_object(table, default)?;
            let mut cell = std::mem::MaybeUninit::<[u64; 5]>::uninit();
            let cell = cell.as_mut_ptr().cast::<u64>();
            let (operations, return_list) =
                if operation.as_small().is_some() || operation.bignum_digit_count().is_some() {
                    let position = Term::small((table.options.keypos + 1) as i64)
                        .expect("the counter position is a small integer");
                    let tuple = arinsal_term::tuple2_at(cell.wrapping_add(2), position, operation);
                    (arinsal_term::cons_at(cell, tuple, Term::NIL), false)
                } else if operation.classify() == TermKind::Tuple {
                    (arinsal_term::cons_at(cell, operation, Term::NIL), false)
                } else {
                    (operation, true)
                };
            // HAlloc(p, ...) in do_update_counter: the process heap itself, no handle.
            let heap = &mut process.heap;
            match table {
                TableGuard::Read(table) => {
                    table.update_counter_ops_shared(key, operations, return_list, default, heap)
                }
                TableGuard::Write(table) => {
                    table.update_counter_ops(key, operations, return_list, default, heap)
                }
            }
        },
    );
    result.map_err(|error| err(&mut process.heap, error))
}
