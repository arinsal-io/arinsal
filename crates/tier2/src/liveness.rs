//! Which SSA values are live at the edges of the blocks.
//!
//! The sets are found value by value: from each read back over the predecessors to the
//! definition, marking the blocks passed. The work and the memory are those of the result, however
//! many blocks and values there are, and no block is visited until nothing changes.
// Anchors: Boissinot et al., "Computing Liveness Sets for SSA-Form Programs" (INRIA RR-7503),
// section "by-variable path exploration"; V8 src/compiler/backend/register-allocator.cc
// (LiveRangeBuilder) for values of phis read on the incoming edge.

use arinsal_opt_ir::ValueId;

/// The values of a function and where they are read.
pub(crate) struct Reads {
    /// The block defining each value; none for one that holds everywhere (a parameter).
    def: Vec<Option<u32>>,
    /// Whether the value is a phi of its block.
    phi: Vec<bool>,
    /// `(value, block, on an edge)`: a read in the block, or by a phi at its end.
    reads: Vec<(ValueId, u32, bool)>,
}

/// The live values of each block, in ascending order.
#[derive(Debug, Default)]
pub(crate) struct Liveness {
    /// Live after the block's phis, which are among them when something reads them.
    pub live_in: Vec<Vec<ValueId>>,
    /// Live after the block's last instruction, read by a successor or by a phi on the edge to one.
    pub live_out: Vec<Vec<ValueId>>,
}

/// Whether the ascending `live` holds `v`.
pub(crate) fn is_live(live: &[ValueId], v: ValueId) -> bool {
    live.binary_search(&v).is_ok()
}

impl Reads {
    pub(crate) fn new(values: usize) -> Self {
        Self {
            def: vec![None; values],
            phi: vec![false; values],
            reads: Vec::new(),
        }
    }

    pub(crate) fn define(&mut self, v: ValueId, block: usize) {
        self.def[v.index()] = Some(u32::try_from(block).expect("block count"));
    }

    pub(crate) fn define_phi(&mut self, v: ValueId, block: usize) {
        self.define(v, block);
        self.phi[v.index()] = true;
    }

    /// A read of `v` by an instruction or the end of `block`.
    pub(crate) fn read(&mut self, v: ValueId, block: usize) {
        self.push((v, u32::try_from(block).expect("block count"), false));
    }

    /// A read of `v` by a phi on an edge out of `block`.
    pub(crate) fn read_on_edge(&mut self, v: ValueId, block: usize) {
        self.push((v, u32::try_from(block).expect("block count"), true));
    }

    fn push(&mut self, read: (ValueId, u32, bool)) {
        // An operand and the exit of its instruction often name the same value.
        if self.reads.last() != Some(&read) {
            self.reads.push(read);
        }
    }

    /// The live values of the blocks with these predecessors.
    pub(crate) fn solve<'p, P>(mut self, preds: impl Fn(usize) -> P, blocks: usize) -> Liveness
    where
        P: IntoIterator<Item = usize> + 'p,
    {
        self.reads.sort_unstable();
        let mut live = Liveness {
            live_in: vec![Vec::new(); blocks],
            live_out: vec![Vec::new(); blocks],
        };
        // Blocks at whose end the value is live, to go on from.
        let mut work: Vec<usize> = Vec::new();
        for (v, block, on_edge) in self.reads {
            let def = self.def[v.index()].map(|b| b as usize);
            let phi = self.phi[v.index()];
            let mut enter = |b: usize, work: &mut Vec<usize>| {
                // Defined by an instruction of the block: not live before it.
                if (def == Some(b) && !phi) || live.live_in[b].last() == Some(&v) {
                    return;
                }
                live.live_in[b].push(v);
                if def != Some(b) {
                    work.extend(preds(b));
                }
            };
            if on_edge {
                work.push(block as usize);
            } else {
                enter(block as usize, &mut work);
            }
            while let Some(b) = work.pop() {
                if live.live_out[b].last() != Some(&v) {
                    live.live_out[b].push(v);
                    enter(b, &mut work);
                }
            }
        }
        live
    }
}

/// The values live at one point of a walk over a block.
#[derive(Debug, Default)]
pub(crate) struct LiveSet {
    values: Vec<ValueId>,
    /// Where each value of the function is in `values`, if it is there.
    at: Vec<u32>,
}

impl LiveSet {
    /// An empty set for a function of `values` values.
    pub(crate) fn new(values: usize) -> Self {
        Self {
            values: Vec::new(),
            at: vec![0; values],
        }
    }

    /// Makes the set the values of `live`.
    pub(crate) fn assign(&mut self, live: &[ValueId]) {
        self.values.clear();
        live.iter().for_each(|&v| self.insert(v));
    }

    pub(crate) fn contains(&self, v: ValueId) -> bool {
        self.values.get(self.at[v.index()] as usize) == Some(&v)
    }

    pub(crate) fn insert(&mut self, v: ValueId) {
        if !self.contains(v) {
            self.at[v.index()] = self.values.len() as u32;
            self.values.push(v);
        }
    }

    pub(crate) fn remove(&mut self, v: ValueId) {
        if self.contains(v) {
            let at = self.at[v.index()];
            self.values.swap_remove(at as usize);
            if let Some(moved) = self.values.get(at as usize) {
                self.at[moved.index()] = at;
            }
        }
    }

    pub(crate) fn values(&self) -> &[ValueId] {
        &self.values
    }
}

#[cfg(test)]
mod tests {
    use super::{Liveness, Reads, is_live};
    use arinsal_opt_ir::ValueId;

    const A: ValueId = ValueId(0);
    const PHI: ValueId = ValueId(1);
    const NEXT: ValueId = ValueId(2);
    const LOCAL: ValueId = ValueId(3);

    /// 0 -> 1 -> 2 -> 1, 1 -> 3: the head 1 has a phi of the parameter and of what 2 computes.
    fn a_loop() -> Liveness {
        let preds: [&[usize]; 4] = [&[], &[0, 2], &[1], &[1]];
        let mut reads = Reads::new(4);
        reads.define_phi(PHI, 1);
        reads.define(NEXT, 2);
        reads.define(LOCAL, 2);
        reads.read_on_edge(A, 0);
        reads.read_on_edge(NEXT, 2);
        reads.read(PHI, 2);
        reads.read(LOCAL, 2);
        reads.read(A, 3);
        reads.solve(|b| preds[b].iter().copied(), 4)
    }

    #[test]
    fn a_value_is_live_from_its_definition_to_its_reads() {
        let live = a_loop();
        // The parameter is read behind the loop: live all around it.
        assert_eq!(live.live_in, [vec![A], vec![A, PHI], vec![A, PHI], vec![A]]);
        assert_eq!(
            live.live_out,
            [vec![A], vec![A, PHI], vec![A, NEXT], vec![]]
        );
        assert!(is_live(&live.live_in[1], PHI) && !is_live(&live.live_in[1], LOCAL));
    }
}
