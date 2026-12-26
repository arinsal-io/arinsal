//! Following a list without waiting for every link.
//!
//! A walk that loads the next `CDR` from the cell the last `CDR` named takes at least the
//! latency of one load per cell, however little it does with the cell. The cells of most lists
//! are at a fixed distance from each other: one or two words of a cell and what the collector or
//! the builder put between two cells. So the walk goes on at the address one distance further
//! and compares it with the link when that has been read. The processor predicts the comparison
//! and works on several cells at a time; a cell is only ever read after its link was compared.
//!
//! Speed deviation from erts (docs/runtime/list-walks.md): erl_bif_lists.c follows every `CDR`.

use crate::Term;
use crate::raw::Cons;

/// Cells followed by their links before the first guess.
const FEW: usize = 8;
/// Cells followed by their links after a wrong guess, which costs about as much as four of them.
const MANY: usize = 16;

/// How [`walk_cells`] ended.
pub enum Walked<R> {
    /// `visit` returned this.
    Found(R),
    /// The final tail, which is not a cell.
    Tail(Term),
    /// This cell is the first one there was no budget for.
    Paused(Term),
}

/// `word`, of which the compiler does not know that it is `word`: it may not use an equal value
/// it has to wait for in its place.
#[inline(always)]
fn guessed(word: u64) -> u64 {
    #[cfg(not(miri))]
    {
        let guess;
        // SAFETY: no instruction; no memory, stack or flags are touched.
        unsafe {
            std::arch::asm!("/* {0} */", inlateout(reg) word => guess,
                options(pure, nomem, nostack, preserves_flags));
        }
        guess
    }
    #[cfg(miri)]
    word
}

/// Call `visit` with the head of at most `budget` cells of `list` in order, until it returns
/// something. Also returns the part of the budget that is left; the cell `visit` accepted is paid.
#[inline(always)]
pub fn walk_cells<R>(
    mut list: Term,
    budget: usize,
    mut visit: impl FnMut(Term) -> Option<R>,
) -> (Walked<R>, usize) {
    let mut left = budget;
    let mut singles = FEW;
    loop {
        // One count for both limits.
        let mut more = singles.min(left);
        left -= more;
        while more != 0 {
            let Some(cell) = Cons::list_val(list) else {
                return (Walked::Tail(list), left + more);
            };
            if let Some(found) = visit(cell.head()) {
                return (Walked::Found(found), left + more - 1);
            }
            list = cell.tail();
            more -= 1;
        }
        let Some(cell) = Cons::list_val(list) else {
            return (Walked::Tail(list), left);
        };
        // The distance of two cells is a multiple of eight; a tail that is no cell is not at one.
        // So a tail equal to `next` is a cell.
        let distance = cell.tail().0.wrapping_sub(list.0) & !7;
        loop {
            if left == 0 {
                return (Walked::Paused(list), left);
            }
            left -= 1;
            let next = list.0.wrapping_add(distance);
            let guess = guessed(next);
            let cell = Cons::from_list(list);
            let (head, tail) = (cell.head(), cell.tail());
            if let Some(found) = visit(head) {
                return (Walked::Found(found), left);
            }
            if tail.0 != next {
                list = tail;
                break;
            }
            list = Term(guess);
        }
        singles = MANY;
    }
}

#[cfg(test)]
mod tests;
