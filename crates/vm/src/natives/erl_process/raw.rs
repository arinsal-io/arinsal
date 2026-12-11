//! Port of erts/emulator/beam/erl_process.c (erts_parse_spawn_opts), OTP-29.1.1.

use arinsal_term::Term;

/// Read the option and tail from a cell of a rooted spawn option list.
// Port of erts/emulator/beam/erl_process.c:12253-12255 (erts_parse_spawn_opts), OTP-29.1.1.
#[inline]
pub(super) fn spawn_option_cell(list: Term) -> Option<(Term, Term)> {
    // SAFETY: the BIF arguments or the live distribution control term keep the cells
    // on stable storage for the duration of the scan.
    unsafe { list.cons_ref() }
}
