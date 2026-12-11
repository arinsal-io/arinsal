//! List cell construction and access.

use arinsal_term::{Term, raw::Cons};

#[inline(always)]
pub(super) fn split(list: Term) -> Option<(Term, Term)> {
    Cons::try_from(list).ok().map(Cons::pair)
}
