//! A persistent map from [`ValueId`] to a fact.
//!
//! A pass keeps what it knows at every block and on every edge, and a block changes the facts of
//! a few values. A map of its own for each of them costs the length of the function squared, so
//! the maps share what is equal: a clone is one count, and a change copies the path to its leaf.
//! Joining and comparing two maps skip the parts they share.
//!
//! The tree is a radix tree over the dense value numbers. Its form follows from its contents (no
//! empty node, no higher than the highest number needs), so equal maps have equal trees.
// Anchors: V8 src/maglev/maglev-known-node-aspects.h and src/zone persistent maps
// (src/compiler/persistent-map.h: a clone in constant time, joins that skip shared subtrees).

use arinsal_opt_ir::ValueId;
use std::rc::Rc;

const LEAF_BITS: u32 = 2;
const NODE_BITS: u32 = 3;
const LEAF: usize = 1 << LEAF_BITS;
const NODE: usize = 1 << NODE_BITS;

type Leaf<T> = [Option<T>; LEAF];
type Node<T> = [Option<Link<T>>; NODE];

#[derive(Debug)]
enum Link<T> {
    Leaf(Rc<Leaf<T>>),
    Node(Rc<Node<T>>),
}

impl<T> Clone for Link<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Leaf(l) => Self::Leaf(Rc::clone(l)),
            Self::Node(n) => Self::Node(Rc::clone(n)),
        }
    }
}

impl<T> Link<T> {
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Leaf(a), Self::Leaf(b)) => Rc::ptr_eq(a, b),
            (Self::Node(a), Self::Node(b)) => Rc::ptr_eq(a, b),
            _ => false,
        }
    }
}

impl<T: PartialEq> PartialEq for Link<T> {
    fn eq(&self, other: &Self) -> bool {
        self.same(other)
            || match (self, other) {
                (Self::Leaf(a), Self::Leaf(b)) => a == b,
                (Self::Node(a), Self::Node(b)) => a == b,
                _ => false,
            }
    }
}

/// See the module documentation.
#[derive(Debug)]
pub(crate) struct IdMap<T> {
    root: Option<Link<T>>,
    /// Nodes above a leaf.
    height: u32,
}

impl<T> Default for IdMap<T> {
    fn default() -> Self {
        Self {
            root: None,
            height: 0,
        }
    }
}

impl<T> Clone for IdMap<T> {
    fn clone(&self) -> Self {
        Self {
            root: self.root.clone(),
            height: self.height,
        }
    }
}

impl<T: PartialEq> PartialEq for IdMap<T> {
    fn eq(&self, other: &Self) -> bool {
        self.height == other.height && self.root == other.root
    }
}

impl<T: Eq> Eq for IdMap<T> {}

/// The index of `id` in a node `level` nodes above its leaf.
fn slot(id: u32, level: u32) -> usize {
    (id >> (LEAF_BITS + (level - 1) * NODE_BITS)) as usize & (NODE - 1)
}

/// Nodes above the leaf of `id` in the lowest tree that has it.
fn height_of(id: u32) -> u32 {
    (u32::BITS - (id >> LEAF_BITS).leading_zeros()).div_ceil(NODE_BITS)
}

impl<T: Clone + PartialEq> IdMap<T> {
    pub(crate) fn is_empty(&self) -> bool {
        self.root.is_none()
    }

    pub(crate) fn get(&self, id: ValueId) -> Option<&T> {
        if height_of(id.0) > self.height {
            return None;
        }
        let mut at = self.root.as_ref()?;
        let mut level = self.height;
        loop {
            match at {
                Link::Leaf(leaf) => return leaf[id.0 as usize & (LEAF - 1)].as_ref(),
                Link::Node(node) => {
                    at = node[slot(id.0, level)].as_ref()?;
                    level -= 1;
                }
            }
        }
    }

    pub(crate) fn insert(&mut self, id: ValueId, value: T) {
        while self.height < height_of(id.0) {
            if let Some(root) = self.root.take() {
                let mut node: Node<T> = [const { None }; NODE];
                node[0] = Some(root);
                self.root = Some(Link::Node(Rc::new(node)));
            }
            self.height += 1;
        }
        let mut at = &mut self.root;
        for level in (1..=self.height).rev() {
            let link = at.get_or_insert_with(|| Link::Node(Rc::new([const { None }; NODE])));
            let Link::Node(node) = link else {
                unreachable!("a leaf above the last level");
            };
            at = &mut Rc::make_mut(node)[slot(id.0, level)];
        }
        let link = at.get_or_insert_with(|| Link::Leaf(Rc::new([const { None }; LEAF])));
        let Link::Leaf(leaf) = link else {
            unreachable!("a node at the last level");
        };
        Rc::make_mut(leaf)[id.0 as usize & (LEAF - 1)] = Some(value);
    }

    pub(crate) fn remove(&mut self, id: ValueId) {
        fn from<T: Clone>(at: &mut Option<Link<T>>, id: u32, level: u32) {
            let empty = match at.as_mut().expect("the value is in the map") {
                Link::Leaf(leaf) => {
                    let leaf = Rc::make_mut(leaf);
                    leaf[id as usize & (LEAF - 1)] = None;
                    leaf.iter().all(Option::is_none)
                }
                Link::Node(node) => {
                    let node = Rc::make_mut(node);
                    from(&mut node[slot(id, level)], id, level - 1);
                    node.iter().all(Option::is_none)
                }
            };
            if empty {
                *at = None;
            }
        }
        if self.get(id).is_some() {
            from(&mut self.root, id.0, self.height);
            self.lower();
        }
    }

    /// Takes away the nodes above the lowest tree that has every value.
    fn lower(&mut self) {
        while let Some(Link::Node(node)) = &self.root
            && node[1..].iter().all(Option::is_none)
        {
            self.root = node[0].clone();
            self.height -= 1;
        }
        if self.root.is_none() {
            self.height = 0;
        }
    }

    /// The values both maps have, each with what `f` makes of the two, or without one it makes
    /// nothing of. `f` keeps two equal facts: parts the maps share are not visited.
    pub(crate) fn intersect(&self, other: &Self, f: impl Fn(ValueId, &T, &T) -> Option<T>) -> Self {
        let height = self.height.min(other.height);
        // What only the higher tree can hold is in one of the maps alone.
        let down = |map: &Self| {
            let mut at = map.root.clone();
            for _ in height..map.height {
                at = match at {
                    Some(Link::Node(node)) => node[0].clone(),
                    _ => None,
                };
            }
            at
        };
        let mut out = Self {
            root: intersect(down(self).as_ref(), down(other).as_ref(), 0, height, &f),
            height,
        };
        out.lower();
        out
    }

    /// Visits the facts in the order of their values.
    pub(crate) fn for_each(&self, mut f: impl FnMut(ValueId, &T)) {
        fn walk<T>(at: &Link<T>, base: u32, level: u32, f: &mut impl FnMut(ValueId, &T)) {
            match at {
                Link::Leaf(leaf) => {
                    for (i, value) in (base..).zip(leaf.iter()) {
                        if let Some(value) = value {
                            f(ValueId(i), value);
                        }
                    }
                }
                Link::Node(node) => {
                    let step = 1 << (LEAF_BITS + (level - 1) * NODE_BITS);
                    for (i, link) in (0..).zip(node.iter()) {
                        if let Some(link) = link {
                            walk(link, base + i * step, level - 1, f);
                        }
                    }
                }
            }
        }
        if let Some(root) = &self.root {
            walk(root, 0, self.height, &mut f);
        }
    }
}

fn intersect<T: Clone + PartialEq>(
    a: Option<&Link<T>>,
    b: Option<&Link<T>>,
    base: u32,
    level: u32,
    f: &impl Fn(ValueId, &T, &T) -> Option<T>,
) -> Option<Link<T>> {
    let (a, b) = (a?, b?);
    if a.same(b) {
        return Some(a.clone());
    }
    let made = match (a, b) {
        (Link::Leaf(x), Link::Leaf(y)) => {
            let leaf: Leaf<T> = std::array::from_fn(|i| {
                f(ValueId(base + i as u32), x[i].as_ref()?, y[i].as_ref()?)
            });
            if leaf == **x {
                return Some(a.clone());
            }
            leaf.iter()
                .any(Option::is_some)
                .then(|| Link::Leaf(Rc::new(leaf)))
        }
        (Link::Node(x), Link::Node(y)) => {
            let step = 1 << (LEAF_BITS + (level - 1) * NODE_BITS);
            let node: Node<T> = std::array::from_fn(|i| {
                let base = base + i as u32 * step;
                intersect(x[i].as_ref(), y[i].as_ref(), base, level - 1, f)
            });
            let unchanged = node.iter().zip(x.iter()).all(|(n, x)| match (n, x) {
                (Some(n), Some(x)) => n.same(x),
                (None, None) => true,
                _ => false,
            });
            if unchanged {
                return Some(a.clone());
            }
            node.iter()
                .any(Option::is_some)
                .then(|| Link::Node(Rc::new(node)))
        }
        _ => unreachable!("trees of one height"),
    };
    // Most joins meet a map that knows more: the result is the other one.
    if made.as_ref() == Some(b) {
        return Some(b.clone());
    }
    made
}

/// A persistent set of values.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct IdSet(IdMap<u64>);

impl IdSet {
    fn word(id: ValueId) -> (ValueId, u64) {
        (ValueId(id.0 / 64), 1 << (id.0 % 64))
    }

    pub(crate) fn contains(&self, id: ValueId) -> bool {
        let (word, bit) = Self::word(id);
        self.0.get(word).is_some_and(|w| w & bit != 0)
    }

    pub(crate) fn insert(&mut self, id: ValueId) {
        let (word, bit) = Self::word(id);
        let old = self.0.get(word).copied().unwrap_or(0);
        if old & bit == 0 {
            self.0.insert(word, old | bit);
        }
    }

    pub(crate) fn intersect(&self, other: &Self) -> Self {
        Self(self.0.intersect(&other.0, |_, a, b| {
            let both = a & b;
            (both != 0).then_some(both)
        }))
    }
}

impl FromIterator<ValueId> for IdSet {
    fn from_iter<I: IntoIterator<Item = ValueId>>(ids: I) -> Self {
        let mut set = Self::default();
        ids.into_iter().for_each(|id| set.insert(id));
        set
    }
}

#[cfg(test)]
mod tests {
    use super::{IdMap, IdSet};
    use arinsal_opt_ir::ValueId;
    use std::collections::BTreeMap;

    fn listed(map: &IdMap<u32>) -> Vec<(u32, u32)> {
        let mut out = Vec::new();
        map.for_each(|id, &v| out.push((id.0, v)));
        out
    }

    /// Random inserts, removals, clones and joins, beside sorted maps doing the same.
    #[test]
    fn agrees_with_a_sorted_map() {
        let mut seed = 7u64;
        let mut below = |n: u64| {
            seed = seed
                .wrapping_mul(0x5851_f42d_4c95_7f2d)
                .wrapping_add(0x1405_7b7e_f767_814f);
            ((seed >> 33) % n) as u32
        };
        let mut maps: Vec<(IdMap<u32>, BTreeMap<u32, u32>)> =
            vec![(IdMap::default(), BTreeMap::new()); 6];
        for _ in 0..20_000 {
            let (at, from) = (below(6) as usize, below(6) as usize);
            // Small numbers and large ones: the trees have several heights.
            let range = [4, 30, 300, 5000][below(4) as usize];
            let (id, value) = (below(range), below(3));
            match below(8) {
                0..4 => {
                    maps[at].0.insert(ValueId(id), value);
                    maps[at].1.insert(id, value);
                }
                4..6 => {
                    maps[at].0.remove(ValueId(id));
                    maps[at].1.remove(&id);
                }
                6 => maps[at] = maps[from].clone(),
                _ => {
                    let keep = |a: &u32, b: &u32| (a.max(b) != &2 || a == b).then(|| *a.max(b));
                    let tree = maps[at].0.intersect(&maps[from].0, |_, a, b| keep(a, b));
                    let sorted = maps[at]
                        .1
                        .iter()
                        .filter_map(|(id, a)| Some((*id, keep(a, maps[from].1.get(id)?)?)))
                        .collect();
                    maps[at] = (tree, sorted);
                }
            }
            let (tree, sorted) = &maps[at];
            assert_eq!(listed(tree), Vec::from_iter(sorted.clone()));
            assert_eq!(tree.get(ValueId(id)), sorted.get(&id));
            assert_eq!(tree.is_empty(), sorted.is_empty());
            for (other, content) in &maps {
                assert_eq!(tree == other, sorted == content);
            }
        }
    }

    /// Two paths that learn different facts after a common one share it.
    #[test]
    fn a_join_returns_the_map_that_knows_less() {
        let mut common = IdMap::default();
        (0..1000).for_each(|id| common.insert(ValueId(id), id));
        let mut more = common.clone();
        (1000..1100).for_each(|id| more.insert(ValueId(id), id));
        let same = |_: ValueId, a: &u32, b: &u32| (a == b).then_some(*a);
        for joined in [more.intersect(&common, same), common.intersect(&more, same)] {
            let (Some(a), Some(b)) = (&joined.root, &common.root) else {
                panic!("empty maps");
            };
            assert!(joined.height == common.height && a.same(b));
        }
    }

    #[test]
    fn a_set_holds_what_both_sides_hold() {
        let a = IdSet::from_iter([1, 63, 64, 700].map(ValueId));
        let b = IdSet::from_iter([63, 65, 700, 9000].map(ValueId));
        let both = a.intersect(&b);
        for id in [1, 63, 64, 65, 700, 9000] {
            assert_eq!(both.contains(ValueId(id)), id == 63 || id == 700, "{id}");
        }
    }
}
