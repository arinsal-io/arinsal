//! The tables owned by a process, and the info printed for all tables.
//! Port of erts/emulator/beam/erl_db.c, OTP-29.1.1.

use super::erts_db_foreach_table;
use super::raw;
use super::table_ref::DbTablePtr;
use super::{Db, DbTable, db_lock_free};
use super::{TableReadGuard, TableWriteGuard};
use crate::proc_create::raw::{ERTS_PSD_ETS_OWNED_TABLES, erts_psd_get_word, erts_psd_set_word};

impl Db {
    /// Remove a named-table entry while retaining or reacquiring LCK_WRITE.
    // Port of erts/emulator/beam/erl_db.c (remove_named_tab), OTP-29.1.1.
    pub fn remove_named_tab<'a>(
        table_lock: &'a DbTable,
        mut table: TableWriteGuard<'a>,
    ) -> TableWriteGuard<'a> {
        if table_lock.is_named() {
            // Port of erl_db.c (remove_named_tab), OTP-29.1.1. A rename takes the name
            // lock first, so release the table lock before waiting on a busy name lock.
            let name = table_lock.name();
            let _name_lock = if db_lock_free() {
                None
            } else {
                let lock = raw::meta_name_tab_lock(name);
                Some(match lock.try_lock() {
                    Some(lock) => lock,
                    None => {
                        drop(table);
                        let lock = lock.lock();
                        table = table_lock.write();
                        lock
                    }
                })
            };
            raw::remove_named_tab(name);
        }
        table
    }

    /// `save_owned_table(c_p, tb)`: under `c_p`'s ERTS_PROC_LOCK_STATUS, take a table
    /// reference for its owner list and link `tb` last into the circular list in its
    /// `ERTS_PSD_ETS_OWNED_TABLES` slot.
    // Port of erts/emulator/beam/erl_db.c (save_owned_table), OTP-29.1.1.
    pub(crate) fn save_owned_table(c_p: &crate::Process, tb: &DbTable) {
        let status = c_p.lock_status();
        let psd = owned_tables_psd(c_p);
        let first = crate::raw::ets::owned_table_from_word(erts_psd_get_word(
            psd,
            ERTS_PSD_ETS_OWNED_TABLES,
        ));
        raw::table_inc_refc(tb);
        match first {
            None => {
                tb.common().owned.set_next(Some(tb));
                tb.common().owned.set_prev(Some(tb));
                erts_psd_set_word(
                    psd,
                    ERTS_PSD_ETS_OWNED_TABLES,
                    DbTablePtr::from_ref(tb).address(),
                );
            }
            Some(first) => {
                let first = first.table();
                let last = first
                    .common()
                    .owned
                    .prev()
                    .expect("an owned table list is circular");
                tb.common().owned.set_prev(Some(last));
                tb.common().owned.set_next(Some(first));
                last.common().owned.set_next(Some(tb));
                first.common().owned.set_prev(Some(tb));
            }
        }
        drop(status);
    }

    /// `delete_owned_table(p, tb)`: under `p`'s ERTS_PROC_LOCK_STATUS, unlink `tb` from the
    /// list in its `ERTS_PSD_ETS_OWNED_TABLES` slot, moving the head on when it was first;
    /// then, with the lock released, drop the list's reference (`table_dec_refc(tb, 1)`).
    // Port of erts/emulator/beam/erl_db.c (delete_owned_table), OTP-29.1.1.
    pub(crate) fn delete_owned_table(p: &crate::Process, tb: &DbTable) {
        let status = p.lock_status();
        let psd = owned_tables_psd(p);
        let next = tb
            .common()
            .owned
            .next()
            .expect("an owned table list is circular");
        if std::ptr::eq(next, tb) {
            debug_assert!(
                tb.common()
                    .owned
                    .prev()
                    .is_some_and(|prev| std::ptr::eq(prev, tb))
            );
            let old = erts_psd_set_word(psd, ERTS_PSD_ETS_OWNED_TABLES, 0);
            debug_assert_eq!(old, DbTablePtr::from_ref(tb).address());
        } else {
            let first = erts_psd_get_word(psd, ERTS_PSD_ETS_OWNED_TABLES);
            let prev = tb
                .common()
                .owned
                .prev()
                .expect("an owned table list is circular");
            prev.common().owned.set_next(Some(next));
            next.common().owned.set_prev(Some(prev));
            if first == DbTablePtr::from_ref(tb).address() {
                erts_psd_set_word(
                    psd,
                    ERTS_PSD_ETS_OWNED_TABLES,
                    DbTablePtr::from_ref(next).address(),
                );
            }
        }
        drop(status);
        raw::table_dec_refc(tb, 1);
    }

    /// `GET_OWNED_TABLE` of `erts_db_process_exiting`: the head of `c_p`'s owned-table list,
    /// read under its ERTS_PROC_LOCK_STATUS.
    // Port of erts/emulator/beam/erl_db.c (erts_db_process_exiting: GET_OWNED_TABLE), OTP-29.1.1.
    pub(crate) fn get_owned_table(c_p: &crate::Process) -> Option<DbTablePtr> {
        let status = c_p.lock_status();
        let tb = crate::raw::ets::owned_table_from_word(erts_psd_get_word(
            owned_tables_psd(c_p),
            ERTS_PSD_ETS_OWNED_TABLES,
        ));
        drop(status);
        tb
    }
}

/// `p->psd` for `erts_psd_get`/`erts_psd_set` of `ERTS_PSD_ETS_OWNED_TABLES`.
fn owned_tables_psd(
    p: &crate::Process,
) -> &std::sync::atomic::AtomicPtr<crate::proc_create::raw::ErtsPSD> {
    p.erts_psd(ERTS_PSD_ETS_OWNED_TABLES)
        .expect("VM processes have process-specific data")
}

/// `db_info_print(tb, vpdbip)`: the `=ets` header of one table, then `print_table`.
// Port of erts/emulator/beam/erl_db.c (db_info_print), OTP-29.1.1.
fn db_info_print(tb: &TableReadGuard<'_>, to: &mut impl std::io::Write, show: bool) {
    use crate::erl_printf::{erts_print_term, erts_printf_buf, erts_println};
    erts_printf_buf(to, b"=ets:");
    erts_print_term(to, tb.owner(), -1);
    // `"Slot: %bpu\n", (Uint) tb`: the table's address.
    erts_println!(to, "\nSlot: {}", std::ptr::from_ref(tb.db_table()) as usize);
    tb.print_table(tb.common(), to, show);
}

/// `db_info(to, to_arg, show)`: every live table, for the break handler and the crash dump.
// Port of erts/emulator/beam/erl_db.c (db_info), OTP-29.1.1.
pub(crate) fn db_info(to: &mut impl std::io::Write, show: bool) {
    erts_db_foreach_table(true, |tb| {
        tb.with_blocked_view(|tb| db_info_print(tb, to, show));
    });
}
