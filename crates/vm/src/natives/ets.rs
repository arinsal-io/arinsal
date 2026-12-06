//! ETS BIFs whose storage and access policy belong to the scheduled runtime.
// Port of erts/emulator/beam/erl_db.c, OTP-29.1.1.

use crate::Process;
use crate::db::match_spec::MatchProgram;
use crate::db::{
    EtsError, Heir, Protection, TableReadGuard, TableType, TableWriteGuard, WriteConcurrency,
};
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

/// `goto badarg` of an `erl_db.c` BIF: `freason__ = BADARG`, mapped by `db_bif_fail`.
pub(crate) fn badarg() -> EtsError {
    EtsError::BadArg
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
    select_chunk::continuation_tuple(continuation).map(|tuple| tuple.get(0).unwrap())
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
    body: impl FnOnce(&mut Option<crate::db::OwnedTable>) -> R,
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
    deleting: &crate::db::OwnedTable,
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

// Port of erts/emulator/beam/erl_db.c (db_lock, LCK_WRITE_REC), OTP-29.1.1.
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
pub(crate) fn ets_select(
    p: &mut crate::CP<'_>,
    table: TableReadGuard<'_>,
    arg: Term,
    specification: Option<(Term, usize)>,
    reverse: bool,
    count: bool,
    compile: impl FnOnce(Term) -> Result<Option<MatchProgram>, EtsError>,
) -> Result<Term, EtsError> {
    use crate::db::IterSafety;
    use select_chunk::{HashSelectContext, TreeSelectContext};
    let caller = c_p_id(p.process());
    let continuation = if specification.is_none() {
        Some(select_chunk::continuation_tuple(arg).ok_or_else(badarg)?)
    } else {
        None
    };
    let empty_result = |chunked: bool| -> Result<Term, EtsError> {
        if chunked {
            Ok(Term::atom(arinsal_term::atoms::EOT))
        } else if count {
            Term::small(0).ok_or_else(badarg)
        } else {
            Ok(Term::NIL)
        }
    };
    let target = continuation.map_or(arg, |tuple| tuple.get(0).unwrap());
    let initial = if let Some((spec, chunk)) = specification {
        let Some(program) = compile(spec)? else {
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
            None if count => {
                select_chunk::decode_count(continuation.unwrap()).ok_or_else(badarg)?
            }
            None => select_chunk::decode_hash(continuation.unwrap()).ok_or_else(badarg)?,
        };
        let result = db_select_hash(p, &table, target, &context, count, caller);
        // Port of erts/emulator/beam/erl_db.c:126 (DID_TRAP(P, Ret)), OTP-29.1.1.
        let did_trap =
            result == Ok(Term::NON_VALUE) && p.heap().abi.exc.freason == arinsal_term::exc::TRAP;
        if context
            .safety
            .is_some_and(|safety| safety != IterSafety::Safe)
            && !did_trap
        {
            // ets_select_trap_1 releases the process fixation before db_unlock.
            with_current_fixed_tables(p.process().psd(), |fixations| {
                TableReadGuard::unfix_table_read_locked(table, caller, fixations)
            })?;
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
            None if count => {
                select_chunk::decode_tree_count(continuation.unwrap()).ok_or_else(badarg)?
            }
            None => select_chunk::decode_tree(continuation.unwrap()).ok_or_else(badarg)?,
        };
        db_select_tree(p, &table, target, &context, count)
    }
}

// Port of erts/emulator/beam/erl_db_hash.c (db_select_hash, db_select_continue_hash,
// db_select_count_hash, select_chunk_on_loop_ended, on_simple_trap), OTP-29.1.1.
fn db_select_hash(
    p: &mut crate::CP<'_>,
    table: &TableReadGuard<'_>,
    target: Term,
    context: &select_chunk::HashSelectContext,
    count: bool,
    caller: Term,
) -> Result<Term, EtsError> {
    use crate::db::{HASH_SELECT_ITERATIONS, IterSafety};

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
            .db_select_count_hash(p, program, context.slot)
            .map(|(end, counted)| (end, Term::NIL, context.got + counted))
    } else {
        table.db_select_hash(
            p,
            program,
            context.slot,
            crate::db::Chunk {
                size: context.chunk,
                held: context.got,
            },
            context.matches,
        )
    };
    // ets_select2/3 install the process fixation while the local fixation is held.
    let fixation = if context.safety.is_none()
        && safety != IterSafety::Safe
        && scan.as_ref().is_ok_and(|(end, ..)| end.trap_slot.is_some())
    {
        fix_table(p, table, table.common(), caller)
    } else {
        Ok(())
    };
    if local_fix {
        table.local_unfix_hash();
    }
    fixation?;
    let (end, matches, got) = scan?;
    let visited = HASH_SELECT_ITERATIONS - end.iterations_left;
    let eot = Term::atom(arinsal_term::atoms::EOT);
    if let Some(slot) = end.trap_slot {
        bump_direct(p, isize::MAX);
        let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
        let tid = if context.reference.is_none() && target.as_atom().is_some() {
            table.common().tid_term(&mut heap)
        } else {
            target
        };
        let reference = context
            .reference
            .unwrap_or_else(|| program.reference(&mut heap));
        let (continuation, export) = if count {
            let continuation =
                select_chunk::count_trap_continuation(&mut heap, tid, reference, slot, got, safety)
                    .ok_or_else(badarg)?;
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
            )
            .ok_or_else(badarg)?;
            (
                continuation,
                crate::natives::erl_db::ets_select_trap_export(),
            )
        };
        return Ok(crate::natives::bif::erts_bif_prep_trap_ret(
            p,
            export,
            &[continuation],
        ));
    }
    if context.chunk != 0 && context.reference.is_none() && visited == 0 {
        return Ok(eot);
    }
    bump_direct(p, visited);
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    if count {
        return Ok(TermBuilder::new(&mut heap).int_from_i128(got as i128));
    }
    if context.chunk == 0 {
        return Ok(matches);
    }
    let tid = if context.reference.is_none() && target.as_atom().is_some() {
        table.common().tid_term(&mut heap)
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
    .ok_or_else(badarg)
}

// Port of erts/emulator/beam/erl_db_tree.c (db_select_tree_common, db_select_chunk_tree_common,
// db_select_continue_tree_common, db_select_count_tree_common), OTP-29.1.1.
fn db_select_tree(
    p: &mut crate::CP<'_>,
    table: &TableReadGuard<'_>,
    target: Term,
    context: &select_chunk::TreeSelectContext,
    count: bool,
) -> Result<Term, EtsError> {
    use crate::db::TREE_SELECT_ITERATIONS;

    let program = &context.program;
    let chunk = context.chunk;
    let backwards = context.reverse != (chunk == 0);
    let (end, accum, got) = if count {
        table
            .db_select_count_tree(p, program, context.last_key)
            .map(|(end, counted)| (end, Term::NIL, context.got + counted))
    } else {
        table.db_select_tree(
            p,
            program,
            backwards,
            context.last_key,
            (chunk, context.got, context.accum),
        )
    }?;
    bump_direct(p, TREE_SELECT_ITERATIONS - end.iterations_left);
    let page_full = chunk > 0 && got == chunk;
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    let eot = Term::atom(arinsal_term::atoms::EOT);
    let mut continuation = eot;
    if let Some(key) = &end.resume_key
        && (page_full
            || context.reference.is_none()
            || !crate::db::past_end_condition(context.end_condition, backwards, key.term()))
    {
        let bound = if context.reference.is_some() {
            context.end_condition
        } else {
            copy_term(end.end_condition, &mut heap)
        };
        let reference = context
            .reference
            .unwrap_or_else(|| program.reference(&mut heap));
        let (term, export) = if count {
            let term = select_chunk::tree_count_continuation(
                &mut heap, target, reference, key, bound, got,
            )
            .ok_or_else(badarg)?;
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
            )
            .ok_or_else(badarg)?;
            (
                term,
                crate::bif_table::trap_export(crate::bif_table::BIF_ETS_SELECT_1),
            )
        };
        if !page_full {
            return Ok(crate::natives::bif::erts_bif_prep_trap_ret(
                p,
                export,
                &[term],
            ));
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
            .map_err(|_| EtsError::BadArg);
    }
    Ok(crate::natives::bif::erts_bif_prep_trap_ret(
        p,
        ets_reverse_export(),
        &[accum, Term::NIL, continuation],
    ))
}

/// Run the OTP hash or ordered `select_delete` / `select_replace` traversal.
// Port of erts/emulator/beam/erl_db.c (ets_internal_select_delete_2,
// ets_select_delete_trap_1, ets_select_replace_2, ets_select_replace_1),
// erl_db_hash.c (db_select_delete_hash, db_select_replace_hash), and erl_db_tree.c
// (db_select_delete_tree_common, db_select_replace_tree_common), OTP-29.1.1.
pub(crate) fn ets_select_modify(
    p: &mut crate::CP<'_>,
    esdp: &ErtsSchedulerData,
    table: &mut TableGuard<'_>,
    target: Term,
    specification: Option<Term>,
    operation: crate::db::SelectModify,
) -> Result<Term, EtsError> {
    use crate::db::{IterSafety, ScanPosition, SelectModify};
    let continuing = specification.is_none();
    let continuation = if continuing {
        Some(select_chunk::continuation_tuple(target).ok_or_else(badarg)?)
    } else {
        None
    };
    let caller = c_p_id(p.process());
    let target = continuation.map_or(target, |tuple| tuple.get(0).unwrap());
    if operation == SelectModify::Replace && table.table_type() == TableType::Bag {
        return Err(EtsError::BadArgCause(arinsal_term::atoms::TABLE_TYPE));
    }

    let hash = table.is_hash();
    let (program, reference, mut total, safety, hash_from, tree_after) =
        if let Some(tuple) = continuation {
            if hash {
                let run = select_chunk::decode_count(tuple).ok_or_else(badarg)?;
                let safety = run.safety.ok_or_else(badarg)?;
                (run.program, run.reference, run.got, safety, run.slot, None)
            } else {
                let run = select_chunk::decode_tree_count(tuple).ok_or_else(badarg)?;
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
            let specification = specification.expect("initial ETS selection has a specification");
            if specification == Term::NIL {
                return Term::small(0).ok_or_else(badarg);
            }
            let program = MatchProgram::compile(specification)?;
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
                table.protection() == Protection::Public
                    || !arinsal_term::exact_eq(table.owner(), caller),
            )
        } else {
            usize::from(table.write_concurrency() != WriteConcurrency::Disabled)
        };
        let local_fix = !continuing && safety == IterSafety::Unsafe;
        if local_fix {
            table.local_fix_hash();
        }
        let cycle = (|| {
            let scheduler_reductions =
                if operation == SelectModify::Delete && table.counters().is_decentralized() {
                    esdp.reductions()
                } else {
                    0
                };
            let (end, changed) = match &mut *table {
                TableGuard::Read(table) => table.hash_modify_cycle_shared(
                    (p, &program),
                    operation,
                    hash_from,
                    fixated_by_me,
                    scheduler_reductions,
                    total,
                ),
                TableGuard::Write(table) => table.hash_modify_cycle(
                    (p, &program),
                    operation,
                    hash_from,
                    fixated_by_me,
                    scheduler_reductions,
                    total,
                ),
            }?;
            if end.trap_slot.is_some() && !continuing && safety != IterSafety::Safe {
                fix_table(p, table, table.common(), caller)?;
            }
            Ok::<_, EtsError>((end, changed))
        })();
        if local_fix {
            let TableGuard::Read(table) = table else {
                unreachable!("unsafe hash iteration holds the shared table lock");
            };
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
        let (end, end_condition) = match table {
            TableGuard::Read(table) => {
                table.tree_modify_cycle_shared(p, &program, operation, tree_after)
            }
            TableGuard::Write(table) => table.tree_modify_cycle(p, &program, operation, tree_after),
        }?;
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
    let used = crate::db::HASH_SELECT_ITERATIONS - iterations_left;
    let charge = if key_bound {
        0
    } else if operation == SelectModify::Replace {
        let replaced = if hash { total } else { changed };
        (used + replaced.min(2000) as isize).min(2000)
    } else {
        used
    };
    if let Some(position) = trap_position {
        bump_direct(p, if hash { isize::MAX } else { charge });
        let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
        // on_simple_trap converts a name using the table already locked by the BIF.
        let tid_term = if hash && reference.is_none() && target.as_atom().is_some() {
            table.common().tid_term(&mut heap)
        } else {
            target
        };
        let reference = reference.unwrap_or_else(|| program.reference(&mut heap));
        let continuation = match position {
            ScanPosition::Slot(slot) => select_chunk::count_trap_continuation(
                &mut heap, tid_term, reference, slot, total, safety,
            )
            .ok_or_else(badarg)?,
            ScanPosition::After(key) => {
                let end = if continuing {
                    end_condition
                } else {
                    copy_term(end_condition, &mut heap)
                };
                select_chunk::tree_count_continuation(
                    &mut heap, tid_term, reference, &key, end, total,
                )
                .ok_or_else(badarg)?
            }
        };
        let export = match operation {
            SelectModify::Delete => crate::natives::erl_db::ets_select_delete_trap_export(),
            SelectModify::Replace => crate::natives::erl_db::ets_replace_trap_export(),
        };
        return Ok(crate::natives::bif::erts_bif_prep_trap_ret(
            p,
            export,
            &[continuation],
        ));
    }
    bump_direct(p, charge);
    if continuing && hash && safety != IterSafety::Safe {
        with_current_fixed_tables(p.process().psd(), |process_fixations| {
            unfix_table_locked(table, caller, process_fixations)
        })?;
    }
    Ok(
        TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(p.heap_mut()))
            .int_from_i128(total as i128),
    )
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
