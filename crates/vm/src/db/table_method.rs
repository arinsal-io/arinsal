//! The method table of a table type: DbTableMethod and the tables of the hash, tree and catree backends.
//! Port of erts/emulator/beam/erl_db.h (DbTableMethod), OTP-29.1.1.

use super::IterSafety;
use super::catree;
use super::hash;
use super::hash_select;
use super::raw;
use super::tree;
use super::tree_select;
use super::update_handle::DbUpdateHandle;
use super::{DbTableCommon, EtsError, LockedHeap, PreparedObject};
use super::{TableGuard, TableReadGuard, TableWriteGuard};
use arinsal_term::{ProcessHeapHandle, Term};

/// The backend operations a table reaches through `tb->common.meth`. Record operations that
/// may change the table take the `db_lock` result, whose kind is `tb->common.is_thread_safe`.
// Port of erts/emulator/beam/erl_db_util.h (DbTableMethod), OTP-29.1.1.
pub(crate) struct DbTableMethod {
    /// Build the backend member in the allocated table. The `usize` is the `number_of_locks`
    /// that `ets_new_2` stores in `tb->hash.nlocks` before the call (0 unless
    /// `debug_hash_fixed_number_of_locks`).
    pub(in crate::db) db_create:
        fn(&mut std::mem::MaybeUninit<raw::DbTableSuffix>, &DbTableCommon, usize),
    pub(crate) db_first: DbFirst,
    pub(crate) db_next: DbNext,
    pub(crate) db_last: DbFirst,
    pub(crate) db_prev: DbNext,
    /// Store `obj`; with `key_clash_fail` an existing key leaves the table unchanged and the
    /// result is `false`. A bag's key chain walk adds one to `*consumed_reds_p` per object it
    /// passes (`SWord *consumed_reds_p`).
    pub(crate) db_put: fn(&mut TableGuard<'_>, Term, bool, &mut isize) -> Result<bool, EtsError>,
    pub(crate) db_get: fn(&TableReadGuard<'_>, Term, LockedHeap<'_>) -> Term,
    /// The one-based element `ndex` of the object at the key, a list of them for a bag.
    pub(crate) db_get_element:
        fn(&TableReadGuard<'_>, Term, usize, &mut ProcessHeapHandle<'_>) -> Result<Term, EtsError>,
    pub(crate) db_member: fn(&TableReadGuard<'_>, Term) -> bool,
    pub(crate) db_erase: fn(&mut TableGuard<'_>, Term),
    pub(crate) db_erase_object: fn(&mut TableGuard<'_>, Term) -> Result<(), EtsError>,
    /// The objects of a slot as a list, `None` at the end of the table.
    pub(crate) db_slot: fn(
        &TableReadGuard<'_>,
        usize,
        &mut ProcessHeapHandle<'_>,
    ) -> Result<Option<Term>, EtsError>,
    /// Start a select of up to `chunk_size` results per page (0: all); traps as the
    /// backend's select continuation.
    pub(crate) db_select_chunk: DbSelectChunk,
    /// Print the backend part of `ets:info(T, data)` and of `db_info`; `show` adds the
    /// objects.
    pub(in crate::db) db_print: fn(&mut dyn std::io::Write, bool, &TableReadGuard<'_>),
    pub(crate) db_select: DbSelect,
    pub(crate) db_select_delete: DbSelectModify,
    /// Resume a trapped select or the continuation of a page; a trap continuation's
    /// safety replaces `*safety_p`.
    pub(crate) db_select_continue: DbSelectContinue,
    pub(crate) db_select_delete_continue: DbSelectModifyContinue,
    pub(crate) db_select_count: DbSelectCount,
    pub(crate) db_select_count_continue: DbSelectContinue,
    pub(crate) db_select_replace: DbSelectModify,
    pub(crate) db_select_replace_continue: DbSelectModifyContinue,
    pub(crate) db_take:
        fn(&mut TableGuard<'_>, Term, &mut ProcessHeapHandle<'_>) -> Result<Term, EtsError>,
    /// Store an object copied by `db_eterm_to_dbterm` under the exclusive table lock and
    /// return the extra reductions spent comparing same-key bag objects.
    pub(in crate::db) db_put_dbterm: fn(&mut TableWriteGuard<'_>, PreparedObject) -> usize,
    /// Release objects under the write lock while `reds` lasts. The first call of
    /// `ets:internal_delete_all/2` passes `nitems_holder_wb` to get the item count holder.
    pub(crate) db_delete_all_objects: DbDeleteAllObjects,
    pub(crate) db_delete_all_objects_get_nitems_from_holder:
        fn(Term, &mut ProcessHeapHandle<'_>) -> Result<Term, EtsError>,
    /// `db_free_empty_table` under the write lock.
    pub(in crate::db) db_free_empty_table: fn(&mut TableWriteGuard<'_>),
    /// `db_free_table_continue` with exclusive access to the backend.
    pub(in crate::db) db_free_table_continue: fn(&mut TableWriteGuard<'_>, &mut isize),
    /// Call `func` for every stored object.
    pub(in crate::db) db_foreach_offheap: DbForeachOffheap,
    pub(crate) db_get_binary_info:
        fn(&TableReadGuard<'_>, Term, &mut ProcessHeapHandle<'_>) -> Result<Term, EtsError>,
    pub(crate) db_raw_first: DbFirst,
    pub(crate) db_raw_next: DbNext,
    pub(crate) db_first_lookup: DbFirstLookup,
    pub(crate) db_next_lookup: DbNextLookup,
    pub(crate) db_last_lookup: DbFirstLookup,
    pub(crate) db_prev_lookup: DbNextLookup,
    /// Hold the record of `key` for an update, or of `obj` (the key put in) inserted when the
    /// key is absent. `None` without `obj` when the key is absent.
    pub(crate) db_lookup_dbterm: DbLookupDbterm,
    /// Required after every `db_lookup_dbterm` that returned a handle. A new object of a
    /// failed update (`ok` false) is removed again.
    pub(crate) db_finalize_dbterm: fn(bool, &mut DbUpdateHandle<'_>),
}

/// `db_lookup_dbterm(p, tb, key, obj, handle)`: the handle is the caller's uninitialized stack
/// slot (`DbUpdateHandle handle;` in erl_db.c), the result the filled handle or `None` for a
/// missing key. The slot is never dropped: `db_finalize_dbterm` releases what the handle holds.
type DbLookupDbterm = for<'h, 'o> fn(
    &'h mut TableGuard<'_>,
    Term,
    Option<Term>,
    &mut crate::ProcessHeap,
    &'o mut std::mem::MaybeUninit<DbUpdateHandle<'h>>,
) -> Result<Option<&'o mut DbUpdateHandle<'h>>, EtsError>;

/// `db_select_chunk(p, tb, tid, pattern, chunk_size, reverse, ret, safety)`.
pub(crate) type DbSelectChunk = fn(
    &mut crate::CP<'_>,
    &TableReadGuard<'_>,
    Term,
    Term,
    usize,
    bool,
    IterSafety,
) -> Result<Term, EtsError>;

/// `db_select(p, tb, tid, pattern, reverse, ret, safety)`.
pub(crate) type DbSelect = fn(
    &mut crate::CP<'_>,
    &TableReadGuard<'_>,
    Term,
    Term,
    bool,
    IterSafety,
) -> Result<Term, EtsError>;

/// `db_select_count(p, tb, tid, pattern, ret, safety)`.
pub(crate) type DbSelectCount =
    fn(&mut crate::CP<'_>, &TableReadGuard<'_>, Term, Term, IterSafety) -> Result<Term, EtsError>;

/// `db_select_continue(p, tb, continuation, ret, safety_p)` and `db_select_count_continue`.
pub(crate) type DbSelectContinue =
    fn(&mut crate::CP<'_>, &TableReadGuard<'_>, Term, &mut IterSafety) -> Result<Term, EtsError>;

/// `db_select_delete`/`db_select_replace(p, tb, tid, pattern, ret, safety)` under
/// `LCK_WRITE_REC`.
pub(crate) type DbSelectModify =
    fn(&mut crate::CP<'_>, &mut TableGuard<'_>, Term, Term, IterSafety) -> Result<Term, EtsError>;

/// `db_select_delete_continue`/`db_select_replace_continue(p, tb, continuation, ret,
/// safety_p)`.
pub(crate) type DbSelectModifyContinue =
    fn(&mut crate::CP<'_>, &mut TableGuard<'_>, Term, &mut IterSafety) -> Result<Term, EtsError>;

/// `db_foreach_offheap(tb, func, arg)`: `func` with its `arg` is the closure.
type DbForeachOffheap = fn(&TableReadGuard<'_>, &mut dyn FnMut(usize));

/// `db_delete_all_objects(p, tb, reds, nitems_holder_wb)`.
type DbDeleteAllObjects =
    fn(&mut TableWriteGuard<'_>, &mut isize, Option<(&mut ProcessHeapHandle<'_>, &mut Term)>);

/// `db_first`/`db_last`/`db_raw_first`: the edge key, `None` for an empty table.
type DbFirst =
    fn(&TableReadGuard<'_>, &mut ProcessHeapHandle<'_>) -> Result<Option<Term>, EtsError>;

/// `db_next`/`db_prev`/`db_raw_next`: the adjacent key, `None` at the end of the table.
type DbNext =
    fn(&TableReadGuard<'_>, Term, &mut ProcessHeapHandle<'_>) -> Result<Option<Term>, EtsError>;

/// `db_first_lookup`/`db_last_lookup`: `{Key, Objects}` or `'$end_of_table'`.
type DbFirstLookup = fn(&TableReadGuard<'_>, &mut ProcessHeapHandle<'_>) -> Result<Term, EtsError>;

/// `db_next_lookup`/`db_prev_lookup`: `{Key, Objects}` or `'$end_of_table'`.
type DbNextLookup =
    fn(&TableReadGuard<'_>, Term, &mut ProcessHeapHandle<'_>) -> Result<Term, EtsError>;

/// `db_hash`.
// Port of erts/emulator/beam/erl_db_hash.c (db_hash), OTP-29.1.1.
pub(in crate::db) static DB_HASH: DbTableMethod = DbTableMethod {
    db_create: raw::DbTableSuffix::db_create_hash,
    db_first: hash::db_first_hash,
    db_next: hash::db_next_hash,
    db_last: hash::db_first_hash,
    db_prev: hash::db_next_hash,
    db_put: hash::db_put_hash,
    db_get: hash::db_get_hash,
    db_get_element: hash::db_get_element_hash,
    db_member: hash::db_member_hash,
    db_erase: hash::db_erase_hash,
    db_erase_object: hash::db_erase_object_hash,
    db_slot: hash::db_slot_hash,
    db_select_chunk: hash_select::db_select_chunk_hash,
    db_select: hash_select::db_select_hash,
    db_select_delete: hash_select::db_select_delete_hash,
    db_select_continue: hash_select::db_select_continue_hash,
    db_select_delete_continue: hash_select::db_select_delete_continue_hash,
    db_select_count: hash_select::db_select_count_hash,
    db_select_count_continue: hash_select::db_select_count_continue_hash,
    db_select_replace: hash_select::db_select_replace_hash,
    db_select_replace_continue: hash_select::db_select_replace_continue_hash,
    db_print: hash::db_print_hash,
    db_take: hash::db_take_hash,
    db_put_dbterm: hash::db_put_dbterm_hash,
    db_delete_all_objects: hash::db_delete_all_objects_hash,
    db_delete_all_objects_get_nitems_from_holder:
        hash::db_delete_all_objects_get_nitems_from_holder_hash,
    db_free_empty_table: hash::db_free_empty_table_hash,
    db_free_table_continue: hash::db_free_table_continue_hash,
    db_foreach_offheap: hash::db_foreach_offheap_hash,
    db_get_binary_info: hash::db_get_binary_info_hash,
    db_raw_first: hash::db_raw_first_hash,
    db_raw_next: hash::db_raw_next_hash,
    db_first_lookup: hash::db_first_lookup_hash,
    db_next_lookup: hash::db_next_lookup_hash,
    db_last_lookup: hash::db_first_lookup_hash,
    db_lookup_dbterm: hash::db_lookup_dbterm_hash,
    db_finalize_dbterm: hash::db_finalize_dbterm_hash,
    db_prev_lookup: hash::db_next_lookup_hash,
};

/// `db_tree`.
// Port of erts/emulator/beam/erl_db_tree.c (db_tree), OTP-29.1.1.
pub(in crate::db) static DB_TREE: DbTableMethod = DbTableMethod {
    db_create: raw::DbTableSuffix::db_create_tree,
    db_first: tree::db_first_tree,
    db_next: tree::db_next_tree,
    db_last: tree::db_last_tree,
    db_prev: tree::db_prev_tree,
    db_put: tree::db_put_tree,
    db_get: tree::db_get_tree,
    db_get_element: tree::db_get_element_tree,
    db_member: tree::db_member_tree,
    db_erase: tree::db_erase_tree,
    db_erase_object: tree::db_erase_object_tree,
    db_slot: tree::db_slot_tree,
    db_select_chunk: tree_select::db_select_chunk_tree_common,
    db_select: tree_select::db_select_tree_common,
    db_select_delete: tree_select::db_select_delete_tree_common,
    db_select_continue: tree_select::db_select_continue_tree_common,
    db_select_delete_continue: tree_select::db_select_delete_continue_tree_common,
    db_select_count: tree_select::db_select_count_tree_common,
    db_select_count_continue: tree_select::db_select_count_continue_tree_common,
    db_select_replace: tree_select::db_select_replace_tree_common,
    db_select_replace_continue: tree_select::db_select_replace_continue_tree_common,
    db_print: tree::db_print_tree,
    db_take: tree::db_take_tree,
    db_put_dbterm: tree::db_put_dbterm_tree,
    db_delete_all_objects: tree::db_delete_all_objects_tree,
    db_delete_all_objects_get_nitems_from_holder:
        tree::db_delete_all_objects_get_nitems_from_holder_tree,
    db_free_empty_table: tree::db_free_empty_table_tree,
    db_free_table_continue: tree::db_free_table_continue_tree,
    db_foreach_offheap: tree::db_foreach_offheap_tree,
    db_get_binary_info: tree::db_get_binary_info_tree,
    db_raw_first: tree::db_first_tree,
    db_raw_next: tree::db_next_tree,
    db_first_lookup: tree::db_first_lookup_tree,
    db_next_lookup: tree::db_next_lookup_tree,
    db_last_lookup: tree::db_last_lookup_tree,
    db_lookup_dbterm: tree::db_lookup_dbterm_tree,
    db_finalize_dbterm: tree::db_finalize_dbterm_tree,
    db_prev_lookup: tree::db_prev_lookup_tree,
};

/// `db_catree`.
// Port of erts/emulator/beam/erl_db_catree.c (db_catree), OTP-29.1.1.
pub(in crate::db) static DB_CATREE: DbTableMethod = DbTableMethod {
    db_create: raw::DbTableSuffix::db_create_catree,
    db_first: catree::db_first_catree,
    db_next: catree::db_next_catree,
    db_last: catree::db_last_catree,
    db_prev: catree::db_prev_catree,
    db_put: catree::db_put_catree,
    db_get: catree::db_get_catree,
    db_get_element: catree::db_get_element_catree,
    db_member: catree::db_member_catree,
    db_erase: catree::db_erase_catree,
    db_erase_object: catree::db_erase_object_catree,
    db_slot: catree::db_slot_catree,
    db_select_chunk: tree_select::db_select_chunk_tree_common,
    db_select: tree_select::db_select_tree_common,
    db_select_delete: tree_select::db_select_delete_tree_common,
    db_select_continue: tree_select::db_select_continue_tree_common,
    db_select_delete_continue: tree_select::db_select_delete_continue_tree_common,
    db_select_count: tree_select::db_select_count_tree_common,
    db_select_count_continue: tree_select::db_select_count_continue_tree_common,
    db_select_replace: tree_select::db_select_replace_tree_common,
    db_select_replace_continue: tree_select::db_select_replace_continue_tree_common,
    db_print: catree::db_print_catree,
    db_take: catree::db_take_catree,
    db_put_dbterm: catree::db_put_dbterm_catree,
    db_delete_all_objects: catree::db_delete_all_objects_catree,
    db_delete_all_objects_get_nitems_from_holder:
        catree::db_delete_all_objects_get_nitems_from_holder_catree,
    db_free_empty_table: catree::db_free_table_catree,
    db_free_table_continue: catree::db_free_table_continue_catree,
    db_foreach_offheap: catree::db_foreach_offheap_catree,
    db_get_binary_info: catree::db_get_binary_info_catree,
    db_raw_first: catree::db_first_catree,
    db_raw_next: catree::db_next_catree,
    db_first_lookup: catree::db_first_lookup_catree,
    db_next_lookup: catree::db_next_lookup_catree,
    db_last_lookup: catree::db_last_lookup_catree,
    db_lookup_dbterm: catree::db_lookup_dbterm_catree,
    db_finalize_dbterm: catree::db_finalize_dbterm_catree,
    db_prev_lookup: catree::db_prev_lookup_catree,
};
