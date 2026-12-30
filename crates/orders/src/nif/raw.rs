//! `nif/src/raw.rs`.

use super::boxes::{Box, uses};
use super::{ErtsModuleNif, erts_schedule_thr_prgr_later_cleanup_op};

/// The shipped one, and a use of what is there.
#[track_caller]
pub(crate) fn deref<'a, T>(pointer: *const T) -> &'a T {
    uses(pointer);
    // SAFETY: what threads share lives until the end of the order; `uses` has checked the rest.
    unsafe { &*pointer }
}

include!(concat!(env!("OUT_DIR"), "/nif_raw.rs"));

/// Only the thread with the code modification permission uses the list of types.
pub(crate) fn with_resource_type_list<R>(
    _: impl FnOnce(&mut Vec<std::sync::Arc<super::resources::ResourceType>>) -> R,
) -> R {
    unreachable!("the tests take types over and create none")
}
