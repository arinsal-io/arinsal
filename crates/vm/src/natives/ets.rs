//! ETS BIFs whose storage and access policy belong to the scheduled runtime.
// Port of erts/emulator/beam/erl_db.c, OTP-29.1.1.

use crate::Process;
pub(crate) use crate::db::TableReadGuard;
use crate::db::{EtsError, Heir, TableWriteGuard};
use crate::process::Message;
use crate::{ERTS_PROC_LOCK_MAIN, ErtsSchedulerData, Pid};
use arinsal_term::{ProcessHeap, Term, TermBuilder};

static ETS_REVERSE_EXPORT: crate::export::ExportStatic = crate::export::ExportStatic::new();

/// Initialize the ETS reverse continuation export.
// Port of erts/emulator/beam/erl_db_tree.c (db_initialize_tree), OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    crate::natives::bif::erts_init_trap_export(
        &ETS_REVERSE_EXPORT,
        "ets",
        "reverse",
        3,
        crate::bif_table::bif!(crate::natives::erl_db::ets_reverse_3),
    );
}

pub(crate) fn ets_reverse_export() -> &'static arinsal_term::ExportEntry {
    ETS_REVERSE_EXPORT.get()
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

/// `ERTS_MAGIC_REF_THING_SIZE`: the words of an off-heap magic reference.
// Port of erts/emulator/beam/erl_binary.h (ERTS_MAGIC_REF_THING_SIZE), OTP-29.1.1.
const ERTS_MAGIC_REF_THING_SIZE: usize = 3;

/// Queue `{'ETS-TRANSFER', Tid, FromPid, HeirData}` on the new owner `proc`, whose `locks`
/// (MAIN) the caller holds since the ownership transfer.
// Port of erts/emulator/beam/erl_db.c (send_ets_transfer_message), OTP-29.1.1.
pub(crate) fn send_ets_transfer_message(
    esdp: &ErtsSchedulerData,
    c_p: &crate::Process,
    proc: &crate::ProcRef,
    locks: crate::ErtsProcLocks,
    tb: &crate::db::DbTable,
    heir_data: Term,
) {
    debug_assert_ne!(locks & ERTS_PROC_LOCK_MAIN, 0);
    let named = tb.is_named();
    let hd_sz = if heir_data.is_immed() {
        0
    } else {
        arinsal_term::size_object(heir_data)
    };
    let hsz = 5 + if named { 0 } else { ERTS_MAGIC_REF_THING_SIZE } + hd_sz;
    let sender = c_p_id(c_p);
    // `mp = erts_alloc_message_heap(proc, locks, hsz, &hp, &ohp)`: MAIN is held, so the
    // receiver's own heap is tried first.
    Message::alloc_message_heap(
        proc,
        Some(proc.ptr().task_ptr()),
        sender,
        hsz,
        |hp| {
            let tid = if named {
                Term::atom(tb.name())
            } else {
                tb.tid().to_term(hp)
            };
            let hd_copy = if hd_sz == 0 {
                heir_data
            } else {
                arinsal_term::copy_struct(heir_data, hp, hd_sz)
            };
            TermBuilder::new(hp).tuple(&[
                Term::atom(arinsal_term::atoms::ETS_TRANSFER),
                tid,
                sender,
                hd_copy,
            ])
        },
        |mp, _| crate::erts_queue_proc_message(esdp, c_p, proc, locks, mp, None),
    );
}

/// `p->fvalue = EXI_*` of `db_get_table_aux` / `handle_lacking_permission`; the local
/// `freason__` is `BADARG | EXF_HAS_EXT_INFO`, which `db_bif_fail` stores in `p->freason`.
// Port of erts/emulator/beam/erl_db.c (`db_get_table_aux`, `handle_lacking_permission`), OTP-29.1.1.
pub(crate) fn badarg_cause(heap: &mut ProcessHeap, cause: arinsal_term::Atom) -> u64 {
    heap.abi.exc.fvalue = Term::atom(cause);
    arinsal_term::exc::EXC_BADARG | arinsal_term::exc::EXF_HAS_EXT_INFO
}

/// `p->common.id`.
#[inline(always)]
pub(crate) fn c_p_id(process: &Process) -> Term {
    crate::native_hooks::from_raw(
        process
            .heap
            .abi
            .common
            .id
            .load(std::sync::atomic::Ordering::Relaxed),
    )
}

/// `p->fvalue == EXI_ID`: the lookup in `db_get_table_aux` found no table.
pub(crate) fn fvalue_is_exi_id(heap: &ProcessHeap) -> bool {
    heap.abi.exc.fvalue == Term::atom(arinsal_term::atoms::ID)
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

/// Return the write guard when the exiting process still owns the table.
// Port of erts/emulator/beam/erl_db.c (give_away_to_heir), OTP-29.1.1.
pub(crate) fn give_away_to_heir<'a>(
    esdp: &ErtsSchedulerData,
    c_p: crate::ProcPtr,
    shared: &'a crate::db::DbTable,
    mut table: crate::db::TableWriteGuard<'a>,
) -> Option<crate::db::TableWriteGuard<'a>> {
    use crate::erl_process::process_lock::ERTS_PROC_LOCK_BUSY;

    let owner = c_p.pid().to_term().expect("ETS owner is local");
    loop {
        let Some(heir) = table.heir().filter(|heir| heir.pid != owner) else {
            return Some(table);
        };
        let to = Pid::from_term(heir.pid).expect("ETS heir is local");
        let mut recipient = crate::erts_pid2proc_opt(
            Some(c_p),
            ERTS_PROC_LOCK_MAIN,
            to,
            ERTS_PROC_LOCK_MAIN,
            crate::ERTS_P2P_FLG_TRY_LOCK,
        );
        if recipient == Some(ERTS_PROC_LOCK_BUSY) {
            drop(table);
            recipient =
                crate::erts_pid2proc(Some(c_p), ERTS_PROC_LOCK_MAIN, to, ERTS_PROC_LOCK_MAIN);
            table = shared.write();
            if table.owner() != owner {
                if let Some(recipient) = recipient {
                    recipient.erts_proc_unlock(ERTS_PROC_LOCK_MAIN);
                }
                return None;
            }
            if !table.heir().is_some_and(|current| current.pid == heir.pid) {
                if let Some(recipient) = recipient {
                    recipient.erts_proc_unlock(ERTS_PROC_LOCK_MAIN);
                }
                continue;
            }
        }

        let Some(recipient) = recipient else {
            return Some(table);
        };
        let heir = table
            .heir()
            .expect("table still names the heir whose pid was looked up");
        let result = transfer_to_heir(esdp, &c_p, &recipient, shared, table, heir);
        recipient.erts_proc_unlock(ERTS_PROC_LOCK_MAIN);
        return result;
    }
}

// Port of erts/emulator/beam/erl_db.c (give_away_to_heir), OTP-29.1.1.
fn transfer_to_heir<'a>(
    esdp: &ErtsSchedulerData,
    c_p: &crate::Process,
    recipient: &crate::ProcRef,
    shared: &'a crate::db::DbTable,
    mut table: crate::db::TableWriteGuard<'a>,
    heir: Heir,
) -> Option<crate::db::TableWriteGuard<'a>> {
    if recipient.started_interval() != heir.started_interval {
        return Some(table);
    }
    transfer_owned_table_locked(c_p, recipient, shared, &mut table, heir.pid);
    drop(table);
    if heir.transfer {
        send_ets_transfer_message(esdp, c_p, recipient, ERTS_PROC_LOCK_MAIN, shared, heir.data);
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
    let id = process
        .heap
        .abi
        .common
        .id
        .load(std::sync::atomic::Ordering::Relaxed);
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
    if finished {
        crate::natives::bif::bump_reds(p, (initial - reds).clamp(0, i32::MAX as isize) as i32);
    } else {
        crate::natives::bif::bump_all_reds(p);
    }
    finished
}
