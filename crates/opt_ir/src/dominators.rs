//! The dominator tree of a function's blocks.
// Anchor: lib/compiler/src/beam_ssa.erl (dominators/2), OTP-29.1.1.

use crate::ir::FunctionIr;

/// The immediate dominators, and each block's interval of a depth-first walk of their tree: a
/// block's interval holds the intervals of the blocks it dominates, so a query is two
/// comparisons however long the function is.
#[derive(Clone, Debug)]
pub struct Dominators {
    idom: Vec<usize>,
    /// `(first, last)` of the walk; empty for a block the entry does not reach.
    span: Vec<(u32, u32)>,
}

const UNREACHED: usize = usize::MAX;

impl Dominators {
    /// The immediate dominator of `b`: the entry's is itself.
    pub fn idom(&self, b: usize) -> usize {
        self.idom[b]
    }

    /// Whether block `a` dominates block `b`. The entry dominates every block, a block the
    /// entry does not reach only itself.
    pub fn dominates(&self, a: usize, b: usize) -> bool {
        let ((first, last), (at, _)) = (self.span[a], self.span[b]);
        a == b || a == 0 || (first <= at && at < last)
    }

    /// Numbers the tree given by `idom` (`UNREACHED` for a block outside it).
    fn number(idom: Vec<usize>) -> Self {
        let n = idom.len();
        let mut children: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (b, &d) in idom.iter().enumerate().skip(1) {
            if d != UNREACHED {
                children[d].push(b);
            }
        }
        let mut span = vec![(u32::MAX, 0); n];
        let mut next = 1;
        let mut path = vec![0];
        span[0].0 = 0;
        while let Some(&b) = path.last() {
            if let Some(c) = children[b].pop() {
                span[c].0 = next;
                next += 1;
                path.push(c);
            } else {
                span[b].1 = next;
                path.pop();
            }
        }
        Self { idom, span }
    }
}

impl FunctionIr {
    /// The dominators of all blocks (Cooper-Harvey-Kennedy iterative algorithm; the blocks are
    /// in reverse postorder, [`Self::renumber_rpo`]).
    pub fn dominators(&self) -> Dominators {
        let n = self.blocks.len();
        if n == 0 {
            return Dominators {
                idom: Vec::new(),
                span: Vec::new(),
            };
        }
        let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
        for b in &self.blocks {
            let from = b.id.index();
            b.term.for_each_succ(|succ| {
                let to = succ.index();
                if to < n {
                    preds[to].push(from);
                }
            });
        }
        let mut idom = vec![UNREACHED; n];
        idom[0] = 0;
        let intersect = |idom: &[usize], mut a: usize, mut b: usize| {
            while a != b {
                while a > b {
                    a = idom[a];
                }
                while b > a {
                    b = idom[b];
                }
            }
            a
        };
        let mut changed = true;
        while changed {
            changed = false;
            for b in 1..n {
                let mut new_idom = UNREACHED;
                for &p in &preds[b] {
                    if idom[p] == UNREACHED {
                        continue;
                    }
                    new_idom = if new_idom == UNREACHED {
                        p
                    } else {
                        intersect(&idom, p, new_idom)
                    };
                }
                if new_idom != UNREACHED && idom[b] != new_idom {
                    idom[b] = new_idom;
                    changed = true;
                }
            }
        }
        Dominators::number(idom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 0 -> 1 -> {2, 3}, 2 -> 4, 3 -> 4, 4 -> 5; 6 is not reached.
    #[test]
    fn the_intervals_agree_with_the_walk_up_the_tree() {
        let idom = vec![0, 0, 1, 1, 1, 4, UNREACHED];
        let d = Dominators::number(idom.clone());
        for a in 0..idom.len() {
            for b in 0..idom.len() {
                let mut up = b;
                while up != a && up != 0 && up != UNREACHED {
                    up = idom[up];
                }
                assert_eq!(d.dominates(a, b), up == a || a == 0, "{a} {b}");
            }
        }
    }
}
