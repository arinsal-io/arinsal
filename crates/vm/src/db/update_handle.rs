//! The update handle of a row: ets:update_element and ets:update_counter on a stored term.
//! Port of erts/emulator/beam/erl_db_util.c (db_do_update_element), OTP-29.1.1.

use super::catree;
use super::catree::CATree;
use super::dbterm;
use super::hash;
use super::raw::update_counter_record;
use super::{DbTable, EtsError};
use super::{DbUpdateTerm, StoredTerm};
use arinsal_term::Term;

/// The record `db_lookup_dbterm` holds for `update_counter`/`update_element` until
/// `db_finalize_dbterm`: `tb`, the `dbterm`/`new_size`/`flags`/`old_tpl` part, then the `bp`
/// and lock fields of the backend in `u`.
// Port of erts/emulator/beam/erl_db_util.h (DbUpdateHandle), OTP-29.1.1.
pub(crate) struct DbUpdateHandle<'h> {
    pub(in crate::db) tb: &'h DbTable,
    pub(in crate::db) update: DbUpdateTerm,
    pub(in crate::db) u: DbUpdateU<'h>,
}

/// `DbUpdateHandle.u` with `bp`: the member of the table's backend.
pub(in crate::db) enum DbUpdateU<'h> {
    Hash(hash::HashDbHandle<'h>),
    Tree(dbterm::TreeDbHandle<'h>),
    /// The handle, with the tree for the base-node adaptation.
    CATree(catree::CATreeDbHandle<'h>, &'h CATree),
}

impl DbUpdateHandle<'_> {
    /// `handle->dbterm` and the update state around it.
    #[inline(always)]
    pub(super) fn record(&mut self) -> (&mut StoredTerm, &mut DbUpdateTerm) {
        self.update.record()
    }

    /// The verify and update loops of `do_update_element` on the held record.
    // Port of erts/emulator/beam/erl_db.c (do_update_element), OTP-29.1.1.
    pub(crate) fn do_update_element(&mut self, updates: Term) -> Result<(), EtsError> {
        let tb = self.tb;
        update_element_record(self.record(), updates, tb)
    }

    /// The verify and update loops of `do_update_counter` on the held record; the result is
    /// built on the process heap.
    // Port of erts/emulator/beam/erl_db.c (do_update_counter), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn do_update_counter(
        &mut self,
        operations: Term,
        return_list: bool,
        heap: &mut crate::ProcessHeap,
    ) -> Result<Term, EtsError> {
        let tb = self.tb;
        update_counter_record(self.record(), tb, operations, return_list, heap)
    }
}

// Port of erts/emulator/beam/erl_db.c (do_update_element) and erl_db_util.c
// (db_do_update_element), OTP-29.1.1.
fn update_element_record(
    (object, handle): (&mut StoredTerm, &mut DbUpdateTerm),
    updates: Term,
    tb: &DbTable,
) -> Result<(), EtsError> {
    use arinsal_term::raw::{Cons, Tuple};

    let mut cell = [0; 2];
    let updates = if Tuple::try_from(updates).is_ok() {
        arinsal_term::raw::Uninit::from(&mut cell[..]).cons_at(updates, Term::NIL)
    } else {
        updates
    };
    let arity = object.arity();
    let mut iter = updates;
    while iter != Term::NIL {
        let cons = Cons::list_val(iter).ok_or(EtsError::BadArg)?;
        let entry = Tuple::try_from(cons.head()).map_err(|_| EtsError::BadArg)?;
        if entry.arity() != 2 {
            return Err(EtsError::BadArg);
        }
        let position = entry
            .get(0)
            .and_then(Term::as_small)
            .ok_or(EtsError::BadArg)?;
        if position as usize == tb.keypos() {
            return Err(EtsError::BadArgCause(arinsal_term::atoms::KEYPOS));
        }
        if position < 1 || position as usize > arity {
            return Err(EtsError::BadArgCause(arinsal_term::atoms::POSITION));
        }
        iter = cons.tail();
    }
    let mut iter = updates;
    while iter != Term::NIL {
        let cons = Cons::list_val(iter).expect("validated operation list");
        let entry = Tuple::try_from(cons.head()).expect("validated operation tuple");
        let position = entry
            .get(0)
            .and_then(Term::as_small)
            .expect("validated position");
        handle.update_element(object, tb, position as usize, entry.get(1).unwrap())?;
        iter = cons.tail();
    }
    Ok(())
}
