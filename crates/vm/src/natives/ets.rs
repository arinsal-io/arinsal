//! ETS BIFs whose storage and access policy belong to the scheduled runtime.
// Port of erts/emulator/beam/erl_db.c, OTP-29.1.1.

use crate::Process;
pub(crate) use crate::db::TableReadGuard;
use crate::db::{EtsError, Heir, TableWriteGuard};
use crate::process::Message;
use crate::{ERTS_PROC_LOCK_MAIN, ErtsSchedulerData, Pid};
use arinsal_term::{ProcessHeap, Term, TermBuilder, copy_term};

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

/// `p->flags & F_ETS_SUPER_USER` of the calling process (db_get_table_aux).
#[inline(always)]
pub(crate) fn ets_super_user(process: &Process) -> bool {
    process
        .heap
        .has_flag(arinsal_term::pflags::F_ETS_SUPER_USER)
}

#[inline]
pub(crate) fn boolean_term(value: bool) -> Term {
    Term::atom(if value {
        arinsal_term::atoms::TRUE
    } else {
        arinsal_term::atoms::FALSE
    })
}

// Port of erts/emulator/beam/erl_db.c (send_ets_transfer_message), OTP-29.1.1.
pub(crate) fn send_ets_transfer_message(
    esdp: &ErtsSchedulerData,
    recipient: &crate::Process,
    table: &crate::db::DbTable,
    caller: Term,
    gift: Term,
) -> Result<(), EtsError> {
    let named = table.is_named();
    let words = 5 + if named { 0 } else { 3 } + arinsal_term::size_object(gift);
    let mut heap = arinsal_term::message::MessageHeapBlock::with_words(words);
    let tid = if named {
        Term::atom(table.name())
    } else {
        table.tid().to_term(&mut heap)
    };
    let gift = copy_term(gift, &mut heap);
    let message = TermBuilder::new(&mut heap).tuple(&[
        Term::atom(arinsal_term::atoms::ETS_TRANSFER),
        tid,
        caller,
        gift,
    ])?;
    crate::erts_send_message(
        esdp,
        caller,
        recipient.pid(),
        Message::from_heap_block(message, heap),
    )
    .map_err(|_| EtsError::BadArg)
}

/// `p->fvalue = EXI_*` of `db_get_table_aux` / `handle_lacking_permission`; the local
/// `freason__` is `BADARG | EXF_HAS_EXT_INFO`, which `db_bif_fail` stores in `p->freason`.
// Port of erts/emulator/beam/erl_db.c (`db_get_table_aux`, `handle_lacking_permission`), OTP-29.1.1.
pub(crate) fn badarg_cause(heap: &mut ProcessHeap, cause: arinsal_term::Atom) -> u64 {
    heap.abi.exc.fvalue = crate::native_hooks::raw(Term::atom(cause));
    arinsal_term::exc::EXC_BADARG | arinsal_term::exc::EXF_HAS_EXT_INFO
}

/// `p->common.id`.
#[inline(always)]
pub(crate) fn c_p_id(process: &Process) -> Term {
    crate::native_hooks::from_raw(process.heap.abi.self_pid)
}

/// `p->fvalue == EXI_ID`: the lookup in `db_get_table_aux` found no table.
pub(crate) fn fvalue_is_exi_id(heap: &ProcessHeap) -> bool {
    heap.abi.exc.fvalue == crate::native_hooks::raw(Term::atom(arinsal_term::atoms::ID))
}

pub(crate) fn list_next(term: Term) -> Option<(Term, Term)> {
    // SAFETY: every caller keeps the source list on the active process heap while traversing it.
    unsafe { term.cons_ref() }
}
/// `tptr[1]` of an `ets_select` continuation tuple: the table id it continues.
pub(crate) fn select_continuation_tid(continuation: Term) -> Option<Term> {
    arinsal_term::raw::Tuple::try_from(continuation)
        .ok()
        .and_then(|tuple| tuple.get(0))
}
pub(crate) fn end_of_table(term: Term) -> bool {
    term.as_atom() == Some(arinsal_term::atoms::EOT)
}
/// The `freason__` a failed ETS BIF hands to `db_bif_fail`, with `p->fvalue` for its cause.
// Port of erts/emulator/beam/erl_db.c (db_get_table_aux, db_bif_fail, DB_ERROR_*), OTP-29.1.1.
pub(crate) fn db_error_freason(heap: &mut ProcessHeap, error: EtsError) -> u64 {
    match error {
        EtsError::NoTable => badarg_cause(heap, arinsal_term::atoms::ID),
        EtsError::BadArgCause(cause) => badarg_cause(heap, cause),
        EtsError::BadArg | EtsError::NameTaken => arinsal_term::exc::EXC_BADARG,
        // Port of erts/emulator/beam/erl_db.c (`db_get_table` sets `*freason_p = TRAP`), OTP-29.1.1.
        EtsError::Busy => arinsal_term::exc::TRAP,
        // Port of erts/emulator/beam/erl_db.c (DB_ERROR_SYSRES -> SYSTEM_LIMIT), OTP-29.1.1.
        EtsError::SystemLimit => arinsal_term::exc::EXC_SYSTEM_LIMIT,
    }
}

/// Run `body` on the `ERTS_PSD_ETS_OWNED_TABLES` head of process `pid` (`c_p` or another
/// one) with that process's ERTS_PROC_LOCK_STATUS held, and store the head back: the lock and
/// slot erl_db.c save_owned_table / delete_owned_table / GET_OWNED_TABLE use. The table's
/// intrusive owner links are protected by STATUS directly, as `DbTable.common.owned` is.
// Port of erts/emulator/beam/erl_db.c:628-680 (save_owned_table, delete_owned_table:
// erts_proc_lock(p, ERTS_PROC_LOCK_STATUS), erts_psd_get/erts_psd_set), OTP-29.1.1.
pub(crate) fn with_owned_tables<R>(
    owner: &crate::Process,
    body: impl FnOnce(&mut Option<crate::db::DbTablePtr>) -> R,
) -> R {
    use crate::proc_create::raw::{
        ERTS_PSD_ETS_OWNED_TABLES, erts_psd_get_word, erts_psd_set_word,
    };
    let _status = owner.lock_status();
    let psd = owner
        .erts_psd(ERTS_PSD_ETS_OWNED_TABLES)
        .expect("VM processes have process-specific data");
    let word = erts_psd_get_word(psd, ERTS_PSD_ETS_OWNED_TABLES);
    let mut first = crate::raw::ets::owned_table_from_word(word);
    let result = body(&mut first);
    erts_psd_set_word(
        psd,
        ERTS_PSD_ETS_OWNED_TABLES,
        first.map_or(0, |table| table.address()),
    );
    result
}

/// Release a slice of a deleted table, then unlink its owner entry on completion.
// Port of erts/emulator/beam/erl_db.c (`free_table_continue`, `delete_owned_table`,
// `table_dec_refc`, `schedule_free_dbtable`), OTP-29.1.1.
pub(crate) fn free_table_continue(
    owner: &crate::Process,
    deleting: &crate::db::DbTablePtr,
    reds: &mut isize,
) {
    deleting.table().write().free_table_continue(reds);
    if *reds < 0 {
        return;
    }
    with_owned_tables(owner, |first| {
        crate::db::Db::delete_owned_table(first, deleting.table())
    })
    .expect("a deleting ETS table stays linked until free_table_continue completes");
    deleting.table().table_dec_refc();
}

/// Run on the current process's fixation PSD while it is executing its BIF or exit callback.
pub(crate) fn with_current_fixed_tables<R>(
    psd: &std::sync::atomic::AtomicPtr<crate::proc_create::raw::ErtsPSD>,
    body: impl FnOnce(&mut crate::db::raw::ProcessFixations) -> R,
) -> R {
    use crate::proc_create::raw::{
        ERTS_PSD_ETS_FIXED_TABLES, erts_psd_get_word, erts_psd_set_word,
    };
    let word = erts_psd_get_word(psd, ERTS_PSD_ETS_FIXED_TABLES);
    let mut fixations = crate::raw::ets::process_fixations_from_word(word);
    let result = body(&mut fixations);
    erts_psd_set_word(psd, ERTS_PSD_ETS_FIXED_TABLES, fixations.word());
    result
}

/// Release a detached fixation from the target's MAIN-owned fixation list.
// Port of erts/emulator/beam/erl_db.c (erts_db_execute_free_fixation), OTP-29.1.1.
pub(crate) fn erts_db_execute_free_fixation(
    psd: &std::sync::atomic::AtomicPtr<crate::proc_create::raw::ErtsPSD>,
    address: usize,
) -> i32 {
    use crate::proc_create::raw::{
        ERTS_PSD_ETS_FIXED_TABLES, erts_psd_get_word, erts_psd_set_word,
    };
    let word = erts_psd_get_word(psd, ERTS_PSD_ETS_FIXED_TABLES);
    let mut fixations = crate::raw::ets::process_fixations_from_word(word);
    fixations.remove_address(address);
    erts_psd_set_word(psd, ERTS_PSD_ETS_FIXED_TABLES, fixations.word());
    1
}

/// Free each process-side node as the write-locked table destroys its fixation tree.
// Port of erts/emulator/beam/erl_db.c (`free_fixations_op`) and erl_process.c
// (`erts_schedule_ets_free_fixation`), OTP-29.1.1.
pub(crate) fn free_table_fixations(
    psd: &std::sync::atomic::AtomicPtr<crate::proc_create::raw::ErtsPSD>,
    esdp: &ErtsSchedulerData,
    current: Pid,
    table: &mut crate::db::TableWriteGuard<'_>,
) -> usize {
    table.free_fixations_locked(|fixation| {
        let pid = Pid::from_term(fixation.pid).expect("DbFixation stores a local process id");
        if pid == current {
            with_current_fixed_tables(psd, |process_fixations| {
                assert!(process_fixations.remove_address(fixation.address));
            });
        } else {
            crate::signals::erts_schedule_ets_free_fixation(esdp, pid, fixation.address);
        }
    })
}

/// Return the write guard when the exiting process still owns the table.
// Port of erts/emulator/beam/erl_db.c (give_away_to_heir), OTP-29.1.1.
pub(crate) fn give_away_to_heir<'a>(
    esdp: &ErtsSchedulerData,
    c_p: crate::ProcPtr,
    shared: &'a crate::db::DbTable,
    mut table: crate::db::TableWriteGuard<'a>,
) -> Option<crate::db::TableWriteGuard<'a>> {
    let owner = c_p.pid().to_term().expect("ETS owner is local");
    loop {
        let Some(heir) = table.heir().filter(|heir| heir.pid != owner) else {
            return Some(table);
        };
        let to = Pid::from_term(heir.pid).expect("ETS heir is local");
        let mut held = Some(table);
        let attempt = crate::erts_pid2proc(
            esdp,
            c_p,
            ERTS_PROC_LOCK_MAIN,
            to,
            ERTS_PROC_LOCK_MAIN,
            crate::ERTS_P2P_FLG_TRY_LOCK,
            |recipient| {
                let table = held.take().expect("the table is locked before trying MAIN");
                transfer_to_heir(esdp, &c_p, recipient, shared, table, owner, heir)
            },
        );
        match attempt {
            Ok(result) => return result,
            Err(crate::Pid2ProcError::Busy) => drop(held.take()),
            Err(_) => return held,
        }

        let attempt = crate::erts_pid2proc(
            esdp,
            c_p,
            ERTS_PROC_LOCK_MAIN,
            to,
            ERTS_PROC_LOCK_MAIN,
            0,
            |recipient| {
                let table = shared.write();
                if table.owner() != owner {
                    return None;
                }
                match table.heir() {
                    Some(current) if current.pid == heir.pid => {
                        transfer_to_heir(esdp, &c_p, recipient, shared, table, owner, current)
                    }
                    _ => Some(table),
                }
            },
        );
        table = match attempt {
            Ok(None) => return None,
            Ok(Some(table)) => table,
            Err(_) => shared.write(),
        };
        if table.owner() != owner {
            return None;
        }
        if table.heir().is_some_and(|current| current.pid == heir.pid) {
            return Some(table);
        }
    }
}

// Port of erts/emulator/beam/erl_db.c (give_away_to_heir), OTP-29.1.1.
fn transfer_to_heir<'a>(
    esdp: &ErtsSchedulerData,
    c_p: &crate::Process,
    recipient: &crate::Process,
    shared: &'a crate::db::DbTable,
    mut table: crate::db::TableWriteGuard<'a>,
    owner: Term,
    heir: Heir,
) -> Option<crate::db::TableWriteGuard<'a>> {
    if recipient.started_interval() != heir.started_interval {
        return Some(table);
    }
    transfer_owned_table_locked(c_p, recipient, shared, &mut table, heir.pid);
    drop(table);
    if heir.transfer {
        send_ets_transfer_message(esdp, recipient, shared, owner, heir.data)
            .expect("the live heir holds MAIN while receiving the table");
    }
    None
}

/// Transfer one table while its write lock and the recipient MAIN lock are held.
// Port of erts/emulator/beam/erl_db.c::ets_give_away_3 and ::give_away_to_heir, OTP-29.1.1.
pub(crate) fn transfer_owned_table_locked(
    from: &crate::Process,
    to: &crate::Process,
    table_lock: &crate::db::DbTable,
    table: &mut TableWriteGuard<'_>,
    to_term: Term,
) {
    // db_lock -> source STATUS -> owner update -> target STATUS, with recipient MAIN held.
    with_owned_tables(from, |first| {
        crate::db::Db::delete_owned_table(first, table_lock)
    })
    .expect("the table is linked to its owner");
    to.set_using_db();
    table.set_owner(to_term);
    with_owned_tables(to, |first| {
        crate::db::Db::save_owned_table(first, table_lock)
    })
    .expect("the recipient can link the table");
}

pub(crate) use crate::db::TableGuard;

// Port of erts/emulator/beam/erl_db.c (handle_lacking_permission), OTP-29.1.1.
#[cold]
pub(crate) fn handle_lacking_permission(
    table: &TableReadGuard<'_>,
    process: &Process,
) -> Result<(), EtsError> {
    if table.is_busy() {
        return Err(EtsError::Busy);
    }
    if table.is_detached() {
        return Err(EtsError::NoTable);
    }
    let caller = direct_caller(process).ok_or(EtsError::BadArg)?;
    if caller != table.owner() && !ets_super_user(process) {
        return Err(EtsError::BadArgCause(arinsal_term::atoms::ACCESS));
    }
    Ok(())
}

// Port of erts/emulator/beam/erl_db.c (handle_lacking_permission, DB_BUSY), OTP-29.1.1.
#[cold]
pub(crate) fn handle_busy_table(
    p: &mut crate::CP<'_>,
    shared: &crate::db::DbTable,
    table: TableGuard<'_>,
) -> EtsError {
    match table {
        TableGuard::Read(read) => {
            drop(read);
            continue_busy_table(p, &mut shared.write());
        }
        TableGuard::Write(mut table) => {
            continue_busy_table(p, &mut table);
        }
    }
    EtsError::Busy
}

/// Check the `Default` argument of update_element/4 and update_counter/4.
// Port of erts/emulator/beam/erl_db.c and :1718-1726, OTP-29.1.1.
pub(crate) fn default_object(
    table: &TableReadGuard<'_>,
    default: Option<Term>,
) -> Result<Option<Term>, EtsError> {
    let Some(default) = default else {
        return Ok(None);
    };
    match arinsal_term::erl_term::tuple_arity(default) {
        Some(arity) if arity >= table.keypos() => Ok(Some(default)),
        _ => Err(EtsError::BadArgCause(arinsal_term::atoms::DEFAULT)),
    }
}

/// The elements of a tuple argument.
pub(crate) fn tuple_items(term: Term) -> Option<smallvec::SmallVec<[Term; 8]>> {
    // SAFETY: BIF arguments are rooted in the caller's process heap.
    let tuple = unsafe { term.tuple_ref() }?;
    Some(tuple.iter().collect())
}

/// `c_p->common.id`: the pid term the header already holds, compared with the table owner as
/// erl_db.c's `p->common.id == tb->common.owner` does, with no process-table decode and re-encode.
// Port of erts/emulator/beam/erl_db.c (db_get_table_aux, handle_lacking_permission), OTP-29.1.1.
#[inline(always)]
pub(crate) fn direct_caller(process: &Process) -> Option<Term> {
    let id = process.heap.abi.self_pid;
    (id & 15 == 3).then(|| crate::native_hooks::from_raw(id))
}

// Port of erts/emulator/beam/erl_db.c (db_lock, LCK_WRITE_REC), OTP-29.1.1: ERTS_INLINE.
#[inline(always)]
pub(crate) fn db_lock_write_rec(table: &crate::db::DbTable) -> TableGuard<'_> {
    if !table.is_fine_locked() {
        TableGuard::Write(table.write())
    } else {
        TableGuard::Read(table.read())
    }
}

/// Charge `used` reductions from a BIF that runs from native code, where the live counter is
/// the one in the process header.
///
/// Port of erts/emulator/beam/bif.h, BUMP_REDS, OTP-29.1.1.
pub(crate) fn bump_direct(p: &mut crate::CP<'_>, used: isize) {
    let used = used.clamp(0, i32::MAX as isize) as i32;
    let live = p.heap().abi.fcalls.saturating_sub(used).max(0);
    p.heap_mut().abi.fcalls = live;
}

// Port of erts/emulator/beam/erl_db.c (handle_lacking_permission,
// ets_insert_2_list_continuation), OTP-29.1.1.
#[cold]
pub(crate) fn continue_busy_table(
    p: &mut crate::CP<'_>,
    table: &mut crate::db::TableWriteGuard<'_>,
) -> bool {
    let initial = p.heap().abi.fcalls.max(0) as isize;
    let mut reds = initial;
    let finished = table.continue_busy(&mut reds);
    bump_direct(p, if finished { initial - reds } else { isize::MAX });
    finished
}

/// Fix a table for `caller`, stamping the first fixation with the current times.
///
/// Port of erts/emulator/beam/erl_db.c, fix_table_locked, OTP-29.1.1.
pub(crate) fn fix_table(
    p: &mut crate::CP<'_>,
    table: &TableReadGuard<'_>,
    common: &crate::db::DbTableCommon,
    caller: Term,
) -> Result<(), EtsError> {
    let inserted = with_current_fixed_tables(p.process().psd(), |fixations| {
        crate::erts_proc_sched_data_ref(p.process(), |esdp| {
            table.fix_table_locked(common, caller, esdp, fixations)
        })
        .expect("ETS fixation runs on a scheduler")
    })?;
    if inserted {
        p.heap_mut()
            .set_flag(arinsal_term::pflags::F_USING_DB, true);
    }
    Ok(())
}

// Port of erts/emulator/beam/erl_db.c (unfix_table_locked), OTP-29.1.1.
pub(crate) fn unfix_table_locked(
    table: &mut TableGuard<'_>,
    caller: Term,
    p: &mut crate::db::raw::ProcessFixations,
) -> Result<(), EtsError> {
    match table {
        TableGuard::Read(table) => table.unfix_table_for_shared(caller, p),
        TableGuard::Write(table) => table.unfix_table_write_locked(caller, p),
    }
}
