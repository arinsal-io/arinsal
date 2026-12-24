//! The life of a table: ets:new, delete/1 and its continuation, rename, setopts, give_away and the heir.
//! Port of erts/emulator/beam/erl_db.c, OTP-29.1.1.

use super::fixation::free_fixations_locked;
use super::{
    DbLockKind, db_bif_fail, db_bif_get_table, db_get_table, db_switch_cret, db_unlock,
    ets_delete_trap_export,
};
use crate::ERTS_PROC_LOCK_MAIN;
use crate::bif_table::bif_args;
use crate::db::{
    DB_WRITE, EtsError, Protection, TableOptions, TableType, TableWriteGuard, WriteConcurrency,
};
use crate::natives::ets;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::{ErtsCodePtr, Term, TermBuilder, TermKind, atoms};

/// `ets:new/2`.
// Port of erts/emulator/beam/erl_db.c (ets_new_2), OTP-29.1.1.
pub(crate) extern "C" fn ets_new_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_NEW_2;
    let p = &mut crate::CP::bif_p(c_p);
    let [name, mut options] = bif_args::<2>(reg);
    // `goto badarg`: leave the block with the typed `freason__`.
    macro_rules! badarg {
        ($l:lifetime) => {
            break $l Err(EtsError::BadArg)
        };
    }
    macro_rules! some {
        ($l:lifetime, $value:expr) => {
            match $value {
                Some(value) => value,
                None => badarg!($l),
            }
        };
    }
    macro_rules! boolean {
        ($l:lifetime, $value:expr) => {
            match $value.as_atom() {
                Some(atoms::TRUE) => true,
                Some(atoms::FALSE) => false,
                _ => badarg!($l),
            }
        };
    }
    crate::erts_proc_sched_data(p, |p, esdp| {
        let cret: Result<Term, EtsError> = 'new: {
            let owner = ets::c_p_id(p.process());
            let mut opts = TableOptions {
                name: some!('new, name.as_atom()),
                named_table: false,
                table_type: TableType::Set,
                keypos: 1,
                protection: Protection::Protected,
                owner,
                read_concurrency: false,
                write_concurrency: WriteConcurrency::Disabled,
                decentralized_counters: false,
                compressed: crate::db::ERTS_ETS_ALWAYS_COMPRESS
                    .load(std::sync::atomic::Ordering::Relaxed),
            };
            let mut decentralized_counters = None;
            let mut heir = Term::atom(atoms::NONE);
            let mut heir_data = Term::atom(atoms::UNDEFINED);
            while let Some((option, tail)) = ets::list_next(options) {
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
                        let pair = some!('new, ets::tuple_items(option));
                        match pair.as_slice() {
                            [key, value] if key.as_atom() == Some(atoms::KEYPOS) => {
                                let position = some!('new, value.as_small());
                                if position < 1 {
                                    badarg!('new);
                                }
                                opts.keypos = position as usize;
                            }
                            [key, value] if key.as_atom() == Some(atoms::READ_CONCURRENCY) => {
                                opts.read_concurrency = boolean!('new, value);
                            }
                            [key, value] if key.as_atom() == Some(atoms::WRITE_CONCURRENCY) => {
                                opts.write_concurrency = match value.as_atom() {
                                    Some(atoms::TRUE) => {
                                        if opts.table_type != TableType::OrderedSet {
                                            opts.decentralized_counters = false;
                                        }
                                        WriteConcurrency::Enabled
                                    }
                                    Some(atoms::FALSE) => WriteConcurrency::Disabled,
                                    Some(atoms::AUTO) => {
                                        opts.decentralized_counters = true;
                                        WriteConcurrency::Auto
                                    }
                                    _ => {
                                        let fixed = some!('new, ets::tuple_items(*value));
                                        let [option, count] = fixed.as_slice() else {
                                            badarg!('new);
                                        };
                                        if option.as_atom()
                                            != Some(atoms::DEBUG_HASH_FIXED_NUMBER_OF_LOCKS)
                                        {
                                            badarg!('new);
                                        }
                                        let count = some!(
                                            'new,
                                            count
                                                .as_small()
                                                .filter(|count| (1..=32_768).contains(count))
                                        )
                                            as usize;
                                        opts.decentralized_counters = true;
                                        // erl_db_hash.c rounds the lock array down to a power
                                        // of two.
                                        WriteConcurrency::Fixed(
                                            1 << (usize::BITS - 1 - count.leading_zeros()),
                                        )
                                    }
                                };
                            }
                            [key, value]
                                if key.as_atom() == Some(atoms::HEIR)
                                    && *value == Term::atom(atoms::NONE) =>
                            {
                                heir = Term::atom(atoms::NONE);
                                heir_data = Term::atom(atoms::UNDEFINED);
                            }
                            [key, value]
                                if key.as_atom() == Some(atoms::HEIR)
                                    && crate::Pid::from_term(*value).is_some() =>
                            {
                                heir = *value;
                                heir_data = Term::NON_VALUE;
                            }
                            [key, value, data]
                                if key.as_atom() == Some(atoms::HEIR)
                                    && crate::Pid::from_term(*value).is_some() =>
                            {
                                heir = *value;
                                heir_data = *data;
                            }
                            [key, value]
                                if key.as_atom() == Some(atoms::DECENTRALIZED_COUNTERS) =>
                            {
                                decentralized_counters = Some(boolean!('new, value));
                            }
                            _ => badarg!('new),
                        }
                    }
                }
                options = tail;
            }
            if options != Term::NIL {
                badarg!('new);
            }
            if let Some(enabled) = decentralized_counters {
                opts.decentralized_counters = enabled;
            }
            if let Err(error) = opts.normalize_erts_lock_flags() {
                break 'new Err(error);
            }
            let mut refn = [0; 3];
            esdp.erts_sched_make_magic_ref_in_array(&mut refn);
            let new = crate::db::NewTable::new(opts, refn);
            new.with_write(|tb| set_heir(p.process(), tb, heir, heir_data));
            let tb = new.into_table().table();
            let ret = if opts.named_table {
                name
            } else {
                tb.common().tid_term(&mut ProcessHeapHandle(p.heap_mut()))
            };
            crate::erts_sched_registers(esdp)
                .ets_tables
                .save_sched_table(tb);
            crate::db::Db::save_owned_table(p.process(), tb);
            if opts.named_table && !crate::db::raw::insert_named_tab(opts.name, tb, false) {
                tid_clear(esdp, tb);
                crate::db::Db::delete_owned_table(p.process(), tb);
                {
                    let mut tb = tb.write();
                    tb.free_heir_data();
                    tb.db_free_empty_table();
                    tb.unlock();
                }
                tb.table_dec_refc();
                break 'new Err(EtsError::BadArgCause(atoms::ALREADY_EXISTS));
            }
            // So we can remove tb if p dies.
            p.heap_mut()
                .set_flag(arinsal_term::pflags::F_USING_DB, true);
            Ok(ret)
        };
        db_switch_cret(c_p, cret, BIF_IX)
    })
    .expect("ets:new runs on a normal scheduler")
}

/// `ets:delete/1`.
// Port of erts/emulator/beam/erl_db.c (ets_delete_1), OTP-29.1.1.
pub(crate) extern "C" fn ets_delete_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_DELETE_1;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid] = bif_args::<1>(reg);
    crate::erts_proc_sched_data(p, |p, esdp| {
        let caller = ets::c_p_id(p.process());
        let caller_pid = p.process().pid();
        let initial = p.heap().abi.fcalls.max(0) as isize;
        let mut reds = initial;
        let tb = db_bif_get_table!(c_p, p, tid, DB_WRITE, DbLockKind::Write, BIF_IX);
        let shared = tb.db_table();
        let mut table = tb.into_write();
        table.mark_deleted();
        let owner = crate::Pid::from_term(table.owner()).expect("a table owner is a local pid");
        if owner != caller_pid {
            crate::erts_proc_lookup_raw(owner, |owner| {
                crate::db::Db::delete_owned_table(owner.proc_ref(), shared)
            })
            .expect("the owner stays in the process table while its table is locked");
            p.heap_mut()
                .set_flag(arinsal_term::pflags::F_USING_DB, true);
            table.set_owner(caller);
            crate::db::Db::save_owned_table(p.process(), shared);
        }
        let mut table = crate::db::Db::remove_named_tab(shared, table);
        // Disable inheritance.
        table.free_heir_data();
        table.set_heir_term(Term::atom(atoms::NONE));
        reds -= free_fixations_locked(p.process().psd(), esdp, caller_pid, &mut table) as isize;
        tid_clear(esdp, shared);
        let deleting = shared.deleting_table();
        table.unlock();
        ets::free_table_continue(p.process(), &deleting, &mut reds);
        if reds < 0 {
            let state = TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
                .pos_bignum_prefix(1, [deleting.address() as u64]);
            crate::natives::bif::bump_all_reds(p);
            return crate::natives::bif::erts_bif_prep_trap_ret(
                p,
                ets_delete_trap_export(),
                &[state],
            );
        }
        crate::natives::bif::bump_reds(p, (initial - reds).clamp(0, i32::MAX as isize) as i32);
        Term::atom(atoms::TRUE)
    })
    .expect("ets:delete runs on a normal scheduler")
}

/// `ets:internal_delete_all/2`.
// Port of erts/emulator/beam/erl_db.c (ets_internal_delete_all_2), OTP-29.1.1.
pub(crate) extern "C" fn ets_internal_delete_all_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_INTERNAL_DELETE_ALL_2;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, count] = bif_args::<2>(reg);
    let initial = p.heap().abi.fcalls.max(0) as isize;
    let mut reds = initial;
    let tb = db_bif_get_table!(c_p, p, tid, DB_WRITE, DbLockKind::Write, BIF_IX);
    let mut table = tb.into_write();
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let (holder, continued_tid) = 'cret: {
        let get_nitems = table
            .common()
            .meth
            .db_delete_all_objects_get_nitems_from_holder;
        if count != Term::atom(atoms::UNDEFINED) {
            break 'cret (get_nitems(count, &mut heap), None);
        }
        let mut holder = Term::NON_VALUE;
        let status = table.common().hide_from_lookups();
        (table.common().meth.db_delete_all_objects)(
            &mut table,
            &mut reds,
            Some((&mut heap, &mut holder)),
        );
        if reds >= 0 {
            table.common().show_to_lookups(status);
            break 'cret (get_nitems(holder, &mut heap), None);
        }
        table.begin_busy_delete_all();
        let tid = if tid.as_atom().is_some() {
            table.common().tid_term(&mut heap)
        } else {
            tid
        };
        (Ok(holder), Some(tid))
    };
    table.unlock();
    let holder = match holder {
        Ok(holder) => holder,
        Err(error) => {
            return db_switch_cret(c_p, Err(error), BIF_IX);
        }
    };
    if let Some(tid) = continued_tid {
        crate::natives::bif::bump_all_reds(p);
        return crate::natives::bif::erts_bif_prep_trap_ret(
            p,
            crate::bif_table::trap_export(BIF_IX),
            &[tid, holder],
        );
    }
    crate::natives::bif::bump_reds(p, (initial - reds).clamp(0, i32::MAX as isize) as i32);
    holder
}

/// `ets:rename/2`.
// Port of erts/emulator/beam/erl_db.c (`ets_rename_2`), OTP-29.1.1.
pub(crate) extern "C" fn ets_rename_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_RENAME_2;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, new_name_term] = bif_args::<2>(reg);
    let Some(new_name) = new_name_term.as_atom() else {
        // Do lookup to report bad table identifier or table name.
        let tb = db_bif_get_table!(c_p, p, tid, DB_WRITE, DbLockKind::Read, BIF_IX);
        db_unlock(tb);
        return crate::natives::bif::bif_badarg(c_p);
    };
    loop {
        // retry:
        let old_name = if let Some(name) = tid.as_atom() {
            Some(name)
        } else {
            match crate::raw::ets::tid2tab(tid) {
                Ok(ptr) => {
                    let tb = ptr.table();
                    tb.is_named().then(|| tb.name())
                }
                Err(error) => {
                    let freason = ets::db_error_freason(p.heap_mut(), error);
                    return db_bif_fail(c_p, freason, BIF_IX);
                }
            }
        };
        let names = crate::raw::ets::lock_rename_names(old_name, new_name);
        let mut freason: u64 = 0;
        let Some(mut tb) = db_get_table(p, tid, DB_WRITE, DbLockKind::Write, &mut freason) else {
            return db_bif_fail(c_p, freason, BIF_IX);
        };
        let table = tb.db_table();
        let cret = table.rename_locked(tb.write_guard(), old_name, new_name, &names);
        db_unlock(tb);
        match cret {
            // Racing rename op: unlock all and retry.
            Ok(None) => continue,
            Ok(Some(named)) => {
                return if named { new_name_term } else { tid };
            }
            Err(error) => {
                let freason = ets::db_error_freason(p.heap_mut(), error);
                return db_bif_fail(c_p, freason, BIF_IX);
            }
        }
    }
}

/// `ets:setopts/2`.
// Port of erts/emulator/beam/erl_db.c (`ets_setopts_2`), OTP-29.1.1.
pub(crate) extern "C" fn ets_setopts_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_SETOPTS_2;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, options] = bif_args::<2>(reg);
    let mut tb = db_bif_get_table!(c_p, p, tid, DB_WRITE, DbLockKind::Write, BIF_IX);
    let mut fakelist = [0_u64; 2];
    let mut tail = if options.classify() == TermKind::Tuple {
        arinsal_term::raw::Uninit::from(&mut fakelist[..]).cons_at(options, Term::NIL)
    } else {
        options
    };
    let mut protection = None;
    let mut heir = Term::NON_VALUE;
    let mut heir_data = Term::NON_VALUE;
    let mut do_update_heir = false;
    let cret: Result<(), EtsError> = 'parse: {
        while let Some((option, rest)) = ets::list_next(tail) {
            tail = rest;
            let Ok(tuple) = arinsal_term::raw::Tuple::try_from(option) else {
                break 'parse Err(EtsError::BadArg);
            };
            let Some(name) = tuple.get(0).and_then(Term::as_atom) else {
                break 'parse Err(EtsError::BadArg);
            };
            let Some(value) = tuple.get(1) else {
                break 'parse Err(EtsError::BadArg);
            };
            if name == atoms::HEIR {
                if heir != Term::NON_VALUE {
                    break 'parse Err(EtsError::BadArg);
                }
                heir = value;
                if tuple.arity() == 2 && heir == Term::atom(atoms::NONE) {
                    heir_data = Term::atom(atoms::UNDEFINED);
                } else if tuple.arity() == 2 && crate::Pid::from_term(heir).is_some() {
                    heir_data = Term::NON_VALUE;
                } else if tuple.arity() == 3 && crate::Pid::from_term(heir).is_some() {
                    heir_data = tuple.get(2).expect("a 3-tuple has a third element");
                } else {
                    break 'parse Err(EtsError::BadArg);
                }
                do_update_heir = true;
            } else if name == atoms::PROTECTION {
                if tuple.arity() != 2 || protection.is_some() {
                    break 'parse Err(EtsError::BadArg);
                }
                protection = Some(match value.as_atom() {
                    Some(atoms::PRIVATE) => Protection::Private,
                    Some(atoms::PROTECTED) => Protection::Protected,
                    Some(atoms::PUBLIC) => Protection::Public,
                    _ => break 'parse Err(EtsError::BadArg),
                });
            } else {
                break 'parse Err(EtsError::BadArg);
            }
        }
        if tail != Term::NIL || ets::direct_caller(p.process()) != Some(tb.owner()) {
            break 'parse Err(EtsError::BadArg);
        }
        let table = tb.write_guard();
        if do_update_heir {
            table.free_heir_data();
            set_heir(p.process(), table, heir, heir_data);
        }
        if let Some(protection) = protection {
            table.set_protection(protection);
        }
        Ok(())
    };
    db_unlock(tb);
    db_switch_cret(c_p, cret.map(|()| Term::atom(atoms::TRUE)), BIF_IX)
}

/// Name `heir` (an internal pid or `none`) as the table's heir with its gift `heir_data`
/// (`THE_NON_VALUE`: no `'ETS-TRANSFER'`). A heir pid that names no live process leaves
/// `none`, yet the gift is still copied, as erts does.
// Port of erts/emulator/beam/erl_db.c (set_heir), OTP-29.1.1.
fn set_heir(me: &crate::Process, tb: &mut TableWriteGuard<'_>, heir: Term, heir_data: Term) {
    tb.set_heir_term(heir);
    if heir == Term::atom(atoms::NONE) {
        return;
    }
    if heir == me.id() {
        crate::erl_process::erts_proc().ensure_later_interval_nob(me.started_interval());
        tb.set_heir_started_interval(me.started_interval());
    } else {
        let heir_pid = crate::Pid::from_term(heir).expect("set_heir names an internal pid");
        // `heir_proc = erts_proc_lookup(heir)`: ETS BIFs run on a normal scheduler, a managed
        // thread.
        match crate::erl_process::proc_tab_lookup(heir_pid, |heir_proc| {
            heir_proc.started_interval()
        }) {
            Some(started_interval) => {
                crate::erl_process::erts_proc().ensure_later_interval_nob(started_interval);
                tb.set_heir_started_interval(started_interval);
            }
            None => tb.set_heir_term(Term::atom(atoms::NONE)),
        }
    }
    tb.set_heir_data(heir_data);
}

/// `ets:give_away/3`.
// Port of erts/emulator/beam/erl_db.c (ets_give_away_3), OTP-29.1.1.
pub(crate) extern "C" fn ets_give_away_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, to_pid, gift] = bif_args::<3>(reg);
    // The lock of the process must be taken before the lock of the table.
    let current = p.proc_ptr();
    let to_proc = crate::Pid::from_term(to_pid).and_then(|to| {
        crate::erts_pid2proc(Some(current), ERTS_PROC_LOCK_MAIN, to, ERTS_PROC_LOCK_MAIN)
    });
    let result = ets_give_away_3_locked(c_p, p, [tid, to_pid, gift], to_proc.as_deref());
    if let Some(to_proc) = to_proc.filter(|&to_proc| to_proc != current) {
        to_proc.erts_proc_unlock(ERTS_PROC_LOCK_MAIN);
    }
    result
}

/// The body of `ets_give_away_3` after `erts_pid2proc(BIF_P, MAIN, to_pid, MAIN)`.
// Port of erts/emulator/beam/erl_db.c (ets_give_away_3), OTP-29.1.1.
fn ets_give_away_3_locked(
    c_p: *mut ProcessHeader,
    p: &mut crate::CP<'_>,
    [tid, to_pid, gift]: [Term; 3],
    to_proc: Option<&crate::ProcRef>,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_GIVE_AWAY_3;
    let mut freason: u64 = 0;
    let Some(tb) = db_get_table(p, tid, DB_WRITE, DbLockKind::Write, &mut freason) else {
        return db_bif_fail(c_p, freason, BIF_IX);
    };
    let Some(to_proc) = to_proc else {
        db_unlock(tb);
        return crate::natives::bif::bif_badarg(c_p);
    };
    let caller = ets::c_p_id(p.process());
    let from_pid = tb.owner();
    if from_pid != caller {
        let freason = ets::badarg_cause(p.heap_mut(), atoms::NOT_OWNER);
        db_unlock(tb);
        return db_bif_fail(c_p, freason, BIF_IX);
    }
    if to_pid == from_pid {
        let freason = ets::badarg_cause(p.heap_mut(), atoms::OWNER);
        db_unlock(tb);
        return db_bif_fail(c_p, freason, BIF_IX);
    }
    let shared = tb.db_table();
    let mut table = tb.into_write();
    ets::transfer_owned_table_locked(p.process(), to_proc, shared, &mut table, to_pid);
    table.unlock();
    ets::send_ets_transfer_message(p.process(), to_proc, ERTS_PROC_LOCK_MAIN, shared, gift);
    Term::atom(atoms::TRUE)
}

/// `ets:delete_trap/1`, the hidden export `ets:delete/1` traps to.
// Port of erts/emulator/beam/erl_db.c (ets_delete_trap, free_table_continue), OTP-29.1.1.
pub(crate) extern "C" fn ets_delete_trap_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [state] = bif_args::<1>(reg);
    let initial = p.heap().abi.fcalls.max(0) as isize;
    let mut reds = initial;
    let deleting = crate::raw::ets::delete_trap_table(state);
    ets::free_table_continue(p.process(), &deleting, &mut reds);
    if reds < 0 {
        crate::natives::bif::bump_all_reds(p);
        crate::natives::bif::bif_trap_export(p, ets_delete_trap_export(), &[state])
    } else {
        crate::natives::bif::bump_reds(p, (initial - reds).clamp(0, i32::MAX as isize) as i32);
        Term::atom(atoms::TRUE)
    }
}

// Port of erts/emulator/beam/erl_db.c (scheduled_remove_sched_table), OTP-29.1.1.
pub(crate) fn scheduled_remove_sched_table(table: crate::db::DbTablePtr) {
    crate::erts_get_scheduler_data(|esdp| {
        let data = crate::erts_sched_registers(esdp);
        data.ets_tables
            .remove_sched_table(table.table(), &mut data.ets_all.borrow_mut().tab);
    })
    .expect("ETS list removal runs on the creating scheduler");
}

/// Clear the tid and unlink the table from its creating scheduler once.
// Port of erts/emulator/beam/erl_db.c (tid_clear, delete_sched_table), OTP-29.1.1.
pub(crate) fn tid_clear(esdp: &crate::ErtsSchedulerData, table: &crate::db::DbTable) {
    let Some((sid, table)) = table.tid_clear() else {
        return;
    };
    if sid == esdp.no() {
        let data = crate::erts_sched_registers(esdp);
        data.ets_tables
            .remove_sched_table(table.table(), &mut data.ets_all.borrow_mut().tab);
    } else {
        crate::raw::ets::schedule_remove_sched_table(sid, table);
    }
}
