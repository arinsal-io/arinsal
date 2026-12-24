//! The sort of the pairs of a flat map for `term_to_binary(Map, [deterministic])`: a bottom-up
//! merge sort that does a bounded amount of work per call, so the encoder can yield in it.
//!
//! Port of erts/emulator/beam/external.c (the `ycf` yieldable `map_array` sort of enc_term_int,
//! CMP_TERM), OTP-29.1.1.

use arinsal_term::{Term, cmp_exact};

fn exact_key_cmp(left: Term, right: Term) -> isize {
    // Port of erts/emulator/beam/external.c:3217 (CMP_TERM), OTP-29.1.1.
    cmp_exact(left, right)
}

pub(super) struct MapSort {
    source: Vec<(Term, Term)>,
    destination: Vec<(Term, Term)>,
    width: usize,
    start: usize,
    left: usize,
    middle: usize,
    right: usize,
    output: usize,
}

impl MapSort {
    pub(super) fn new(source: Vec<(Term, Term)>) -> Self {
        let len = source.len();
        Self {
            source,
            destination: vec![(Term::NIL, Term::NIL); len],
            width: 1,
            start: 0,
            left: 0,
            middle: 0,
            right: 0,
            output: 0,
        }
    }

    pub(super) fn step(&mut self, budget: usize) -> usize {
        let len = self.source.len();
        let mut consumed = 0;
        while consumed < budget && self.width < len {
            if self.start >= len {
                std::mem::swap(&mut self.source, &mut self.destination);
                self.width = self.width.saturating_mul(2);
                self.start = 0;
                self.left = 0;
                self.middle = 0;
                self.right = 0;
                self.output = 0;
                continue;
            }
            if self.middle == self.start && self.output == self.start {
                self.middle = self.start.saturating_add(self.width).min(len);
                self.right = self
                    .start
                    .saturating_add(self.width.saturating_mul(2))
                    .min(len);
                self.left = self.start;
                self.output = self.start;
            }
            if self.output == self.right {
                self.start = self.right;
                self.middle = self.start;
                continue;
            }
            let right_index = self.middle + self.output - self.left;
            let take_left = self.left < self.middle
                && (right_index >= self.right
                    || exact_key_cmp(self.source[self.left].0, self.source[right_index].0) <= 0);
            let selected = if take_left {
                let pair = self.source[self.left];
                self.left += 1;
                pair
            } else {
                self.source[right_index]
            };
            self.destination[self.output] = selected;
            self.output += 1;
            consumed += 1;
        }
        consumed
    }

    pub(super) fn is_done(&self) -> bool {
        self.width >= self.source.len()
    }

    pub(super) fn finish(self) -> Vec<(Term, Term)> {
        self.source
    }
}

#[cfg(test)]
mod map_sort_tests {
    #[test]
    fn reports_encode_walk_layout() {
        use crate::local_hash::BlockHashWalk;
        use crate::ttb_context::{TtbContext, TtbEncodeContext};
        use arinsal_term::raw::WordStack;
        use flate2::Compress;
        eprintln!(
            "TtbContext={} WStack={} TtbEncodeContext={} BlockHashWalk={} Compress={} out={} work={}",
            std::mem::size_of::<TtbContext>(),
            std::mem::size_of::<WordStack<'_>>(),
            std::mem::size_of::<TtbEncodeContext>(),
            std::mem::size_of::<BlockHashWalk>(),
            std::mem::size_of::<Option<Compress>>(),
            std::mem::size_of::<Vec<u8>>(),
            std::mem::size_of::<Vec<Term>>(),
        );
    }

    use super::MapSort;
    use arinsal_term::Term;

    #[test]
    fn bottom_up_map_sort_runs_across_budget_boundaries() {
        let input = (0..33)
            .rev()
            .map(|key| (Term::small(key).unwrap(), Term::NIL))
            .collect();
        let mut sort = MapSort::new(input);
        while !sort.is_done() {
            sort.step(1);
        }
        let keys: Vec<_> = sort
            .finish()
            .into_iter()
            .map(|(key, _)| key.as_small().unwrap())
            .collect();
        assert_eq!(keys, (0..33).collect::<Vec<_>>());
    }
}
