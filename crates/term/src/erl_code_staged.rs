//! The generated export, fun and record tables of erts/emulator/beam/erl_code_staged.h.
//! Port of OTP-29.1.1.

#[allow(unsafe_code)]
mod raw;

use arinsal_alloc::typed::ErtsAlcType;
use std::sync::atomic::AtomicUsize;

use crate::HashValue;

pub use raw::{StagedTable, StagedTableStatic};

/// Object-specific definitions used to specialize `erl_code_staged.h`.
pub trait StagedObject {
    /// Shared object at the start of each blob.
    type Object: Sync + 'static;
    /// The fields of the object initialized in a staged lookup template.
    type Template: 'static;
    /// Name of the per-index tables.
    const TABLE_NAME: &'static str;
    /// Initial index table size before hashing rounds it to a power of two.
    const TABLE_SIZE: i32;
    /// Maximum number of entries per code index.
    const TABLE_LIMIT: i32;
    /// Allocation type of a blob.
    const OBJECT_ALLOC: ErtsAlcType;
    /// Allocation type for buckets and index segments.
    const TABLE_ALLOC: ErtsAlcType;

    /// The template fields of an existing object when copying it to staging.
    fn template(object: &Self::Object) -> &Self::Template;
    /// `ERTS_CODE_STAGED_OBJECT_HASH`.
    fn hash(template: &Self::Template) -> HashValue;
    /// `ERTS_CODE_STAGED_OBJECT_COMPARE`.
    fn matches(template: &Self::Template, entry: &Self::Object) -> bool;
    /// `ERTS_CODE_STAGED_OBJECT_INITIALIZE`.
    fn initialize(template: &Self::Template) -> Self::Object;
    /// Initialization that requires the object's final address.
    fn finish_initialize(_: &Self::Object) {}
    /// `ERTS_CODE_STAGED_OBJECT_STAGE`.
    fn stage(object: &Self::Object, active: usize, staging: usize);
    /// `_total_entries_bytes` for instantiations with `ERTS_CODE_STAGED_WANT_ENTRY_BYTES`.
    fn entry_bytes() -> Option<&'static AtomicUsize>;
}
