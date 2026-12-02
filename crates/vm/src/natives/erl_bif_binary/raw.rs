//! Port of erts/emulator/beam/erl_bif_binary.c (BMData, ACTrie, ACNode, create_bmdata,
//! create_acdata, ac_add_one_pattern, ac_compute_failure_functions), OTP-29.1.1.

use super::{ALPHABET_SIZE, suffixes, with_binary_input};
use arinsal_term::{MAGIC_BIN_DATA_OFFSET, MagicBin, MagicRef, Term, TermError};
use std::mem::size_of;
use std::ptr::NonNull;

/// BMData: the needle and shift tables follow this header in the magic binary.
#[repr(C)]
pub(super) struct BoyerMoore {
    needle: usize,
    pub(super) width: usize,
    bad_shift: usize,
    good_shift: usize,
}

arinsal_term::magic_payload!(BoyerMoore => cleanup_my_data_bm);

impl BoyerMoore {
    /// Allocate the aligned needle and, for longer needles, both shift tables.
    // Port of erts/emulator/beam/erl_bif_binary.c (create_bmdata), OTP-29.1.1.
    pub(super) fn create(pattern: &[u8]) -> Result<MagicBin, TermError> {
        let width = pattern.len();
        if width == 0 {
            return Err(TermError::BadArg);
        }
        let needle_bytes = width
            .checked_next_multiple_of(8)
            .ok_or(TermError::SystemLimit)?;
        let shifts = if width > 1 { width + ALPHABET_SIZE } else { 0 };
        let trailing = shifts
            .checked_mul(size_of::<usize>())
            .and_then(|bytes| bytes.checked_add(needle_bytes))
            .ok_or(TermError::SystemLimit)?;
        let (bin, head, needle) = allocate(
            Self {
                needle: 0,
                width,
                bad_shift: 0,
                good_shift: 0,
            },
            trailing,
        )?;
        // SAFETY: allocation is still private. The needle and shift tables are disjoint,
        // correctly aligned ranges in its tail. The header's pointers are set before publish.
        unsafe {
            needle.copy_from_nonoverlapping(pattern.as_ptr(), width);
            (*head).needle = needle as usize;
            if width > 1 {
                let good = needle.add(needle_bytes).cast::<usize>();
                let bad = good.add(width);
                (*head).good_shift = good as usize;
                (*head).bad_shift = bad as usize;
                for i in 0..ALPHABET_SIZE {
                    bad.add(i).write(width);
                }
                let bad = std::slice::from_raw_parts_mut(bad, ALPHABET_SIZE);
                for (i, &byte) in pattern[..width - 1].iter().enumerate() {
                    bad[byte as usize] = width - i - 1;
                }
                let suffixes = suffixes(pattern)?;
                for i in 0..width {
                    good.add(i).write(width);
                }
                let good = std::slice::from_raw_parts_mut(good, width);
                let mut j = 0;
                for i in (-1_isize..width as isize).rev() {
                    if i == -1 || suffixes[i as usize] == i + 1 {
                        while j < width as isize - 1 - i {
                            if good[j as usize] == width {
                                good[j as usize] = (width as isize - 1 - i) as usize;
                            }
                            j += 1;
                        }
                    }
                }
                for i in 0..width - 1 {
                    good[width - 1 - suffixes[i] as usize] = width - 1 - i;
                }
            }
        }
        Ok(bin)
    }

    pub(super) fn pattern_byte(&self, index: usize) -> u8 {
        // SAFETY: the live magic binary owns the needle; the search indexes it below width.
        unsafe { *(self.needle as *const u8).add(index) }
    }

    pub(super) fn good_shift(&self, index: usize) -> usize {
        // SAFETY: the multi-byte search indexes the inline good-shift table below width.
        unsafe { *(self.good_shift as *const usize).add(index) }
    }

    pub(super) fn bad_shift(&self, index: usize) -> usize {
        // SAFETY: the multi-byte search indexes the inline bad-shift table by a byte.
        unsafe { *(self.bad_shift as *const usize).add(index) }
    }
}

/// ACTrie: nodes follow the header in the same magic binary, with edges between them.
#[repr(C)]
pub(super) struct AhoCorasick {
    counter: u32,
    root: Option<NodePtr>,
}

arinsal_term::magic_payload!(AhoCorasick => cleanup_my_data_ac);

#[repr(C)]
struct Node {
    depth: u32,
    final_pattern: i32,
    failure: Option<NodePtr>,
    edges: [Option<NodePtr>; ALPHABET_SIZE],
}

const _: () = {
    assert!(size_of::<BoyerMoore>() == 32);
    assert!(size_of::<AhoCorasick>() == 16);
    assert!(size_of::<Node>() == 2064);
};

impl Node {
    fn new(depth: u32, failure: Option<NodePtr>) -> Self {
        Self {
            depth,
            final_pattern: 0,
            failure,
            edges: [None; ALPHABET_SIZE],
        }
    }
}

/// An ACNode pointer into a live compiled pattern.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct NodePtr(NonNull<Node>);

// SAFETY: the compiler alone writes the nodes, before publishing the magic binary.
unsafe impl Send for NodePtr {}
// SAFETY: all searches read the immutable nodes protected by the owning magic binary.
unsafe impl Sync for NodePtr {}

impl NodePtr {
    fn node(&self) -> &Node {
        // SAFETY: a search holds the pattern binary live while following these links.
        unsafe { self.0.as_ref() }
    }

    pub(super) fn depth(self) -> usize {
        self.node().depth as usize
    }

    pub(super) fn final_pattern(self) -> i32 {
        self.node().final_pattern
    }

    pub(super) fn edge(self, byte: u8) -> Option<Self> {
        self.node().edges[byte as usize]
    }

    pub(super) fn failure(self) -> Self {
        self.node().failure.expect("compiled AC failure link")
    }
}

impl AhoCorasick {
    /// Construct the trie in the magic binary, then build failure links breadth first.
    // Port of erts/emulator/beam/erl_bif_binary.c (create_acdata, ac_add_one_pattern,
    // ac_compute_failure_functions), OTP-29.1.1.
    pub(super) fn create(
        characters: usize,
        patterns: impl Iterator<Item = Term>,
    ) -> Result<MagicBin, TermError> {
        let trailing = characters
            .checked_add(1)
            .and_then(|nodes| nodes.checked_mul(size_of::<Node>()))
            .ok_or(TermError::SystemLimit)?;
        let (bin, head, nodes) = allocate(
            Self {
                counter: 0,
                root: None,
            },
            trailing,
        )?;
        let mut queue = Vec::new();
        queue
            .try_reserve_exact(characters)
            .map_err(|_| TermError::SystemLimit)?;
        // SAFETY: this binary is private until compilation ends. The root and each new
        // node occupy a distinct aligned slot, and there is at most one new node per
        // input byte. Every edge and failure pointer targets an initialized node.
        unsafe {
            let nodes = nodes.cast::<Node>();
            nodes.write(Node::new(0, None));
            let root = NodePtr(NonNull::new_unchecked(nodes));
            (*head).root = Some(root);
            let mut next = nodes.add(1);
            for pattern in patterns {
                with_binary_input(pattern, |bytes| {
                    (*head).counter += 1;
                    let mut node = nodes;
                    for (i, &byte) in bytes.iter().enumerate() {
                        let edge = &mut (*node).edges[byte as usize];
                        if let Some(child) = *edge {
                            node = child.0.as_ptr();
                        } else {
                            next.write(Node::new((i + 1) as u32, Some(root)));
                            *edge = Some(NodePtr(NonNull::new_unchecked(next)));
                            node = next;
                            next = next.add(1);
                        }
                    }
                    if (*node).final_pattern == 0 {
                        (*node).final_pattern = (*head).counter as i32;
                    }
                    Ok(())
                })?;
            }
            queue.extend((*nodes).edges.iter().flatten().copied());
            let mut read = 0;
            while read < queue.len() {
                let parent = queue[read].0.as_ptr();
                read += 1;
                for i in 0..ALPHABET_SIZE {
                    let Some(child) = (*parent).edges[i] else {
                        continue;
                    };
                    queue.push(child);
                    let child = child.0.as_ptr();
                    let mut failure = (*parent).failure;
                    while let Some(node) = failure {
                        if (*node.0.as_ptr()).edges[i].is_some() {
                            break;
                        }
                        failure = (*node.0.as_ptr()).failure;
                    }
                    if let Some(node) = failure {
                        let target = (*node.0.as_ptr()).edges[i].expect("failure transition");
                        (*child).failure = Some(target);
                        if (*child).final_pattern == 0 && (*target.0.as_ptr()).final_pattern != 0 {
                            (*child).final_pattern = -1;
                        }
                    } else {
                        (*child).failure = Some((*nodes).edges[i].unwrap_or(root));
                    }
                }
            }
            (*nodes).failure = Some(root);
        }
        Ok(bin)
    }

    pub(super) fn root(&self) -> NodePtr {
        self.root.expect("compiled AC root")
    }
}

fn allocate<T: arinsal_term::MagicPayload>(
    header: T,
    trailing: usize,
) -> Result<(MagicBin, *mut T, *mut u8), TermError> {
    let orig_size = (MAGIC_BIN_DATA_OFFSET + size_of::<T>())
        .checked_add(trailing)
        .ok_or(TermError::SystemLimit)?;
    let bin = MagicBin::with_uninit_trailing_and_refn(
        header,
        trailing,
        8,
        orig_size,
        arinsal_sched::unique::next_ref_words(),
    );
    let data = bin.trailing_ptr::<T>(8).expect("search pattern allocation");
    // SAFETY: both headers are naturally 8-byte aligned and end at the start of the
    // trailing region. The caller has sole access until it publishes the binary.
    let head = unsafe { data.cast::<T>().sub(1) };
    Ok((bin, head, data))
}

/// Borrow the compiled binary through a live BIF argument or a trap's register term.
// Port of erts/emulator/beam/erl_bif_binary.c (maybe_binary_match_compile, binary_find_trap),
// OTP-29.1.1.
pub(super) fn magic_ref<'a>(term: Term) -> Option<&'a MagicRef> {
    // SAFETY: the BIF keeps the magic reference on its live process heap during the borrow.
    unsafe { term.magic_ref() }
}
