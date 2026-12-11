//! Port of erts/emulator/beam/erl_process.c (erts_parse_spawn_opts), OTP-29.1.1.

use arinsal_term::Term;
use arinsal_term::raw::Cons;

/// Read the option and tail from a cell of a rooted spawn option list.
// Port of erts/emulator/beam/erl_process.c:12253-12255 (erts_parse_spawn_opts), OTP-29.1.1.
#[inline]
pub(super) fn spawn_option_cell(list: Term) -> Option<(Term, Term)> {
    Cons::try_from(list).ok().map(Cons::pair)
}
