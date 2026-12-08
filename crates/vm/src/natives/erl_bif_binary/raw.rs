//! Port of erts/emulator/beam/erl_bif_binary.c (BMData, ACTrie, ACNode, create_bmdata,
//! create_acdata, ac_add_one_pattern, ac_compute_failure_functions, and the
//! `ERTS_MAGIC_BIN_DATA` reads of `ctx->pat_bin` and `ctx_bin`), OTP-29.1.1.

use super::{ALPHABET_SIZE, BinaryFindContext, compute_badshifts, compute_goodshifts};
use arinsal_term::{MAGIC_BIN_DATA_OFFSET, MagicBin, MagicPayload, MagicRef, Term};
use std::mem::size_of;

/// BMData: the needle and the shift tables follow this header in the magic binary.
#[repr(C)]
pub(super) struct BoyerMoore {
    /// `x`.
    needle: usize,
    /// `len`.
    pub(super) len: usize,
    /// `badshift`.
    bad_shift: usize,
    /// `goodshift`.
    good_shift: usize,
}

arinsal_term::magic_payload!(BoyerMoore => cleanup_my_data_bm);

impl BoyerMoore {
    /// `create_bmdata`: `BM_SIZE_SINGLE()` or `BM_SIZE_MULTI(len)` bytes, the needle copied,
    /// then `compute_badshifts` and `compute_goodshifts` for a needle longer than one byte.
    // Port of erts/emulator/beam/erl_bif_binary.c (create_bmdata), OTP-29.1.1.
    pub(super) fn create(x: &[u8]) -> MagicBin {
        let len = x.len();
        let needle_bytes = len.next_multiple_of(8);
        let shifts = if len > 1 { len + ALPHABET_SIZE } else { 0 };
        let (bin, head, data) = allocate(
            Self {
                needle: 0,
                len,
                bad_shift: 0,
                good_shift: 0,
            },
            needle_bytes + shifts * size_of::<isize>(),
        );
        // SAFETY: the allocation is still private. The needle and the shift tables are
        // disjoint, aligned ranges in its tail; the header's pointers are set before publish.
        let (needle, tables) = unsafe {
            data.copy_from_nonoverlapping(x.as_ptr(), len);
            (*head).needle = data as usize;
            if len > 1 {
                let good = data.add(needle_bytes).cast::<isize>();
                let bad = good.add(len);
                (*head).good_shift = good as usize;
                (*head).bad_shift = bad as usize;
                (
                    std::slice::from_raw_parts(data, len),
                    Some((
                        std::slice::from_raw_parts_mut(good, len),
                        std::slice::from_raw_parts_mut(bad, ALPHABET_SIZE),
                    )),
                )
            } else {
                (std::slice::from_raw_parts(data, len), None)
            }
        };
        if let Some((goodshift, badshift)) = tables {
            compute_badshifts(needle, badshift);
            compute_goodshifts(needle, goodshift);
        }
        bin
    }

    /// `bmd->x`, `bmd->goodshift` and `bmd->badshift` (both empty for a one-byte needle,
    /// which the search never shifts by).
    #[inline(always)]
    pub(super) fn tables(&self) -> (&[u8], &[isize], &[isize]) {
        let (good, bad, shifts) = if self.len > 1 {
            (self.good_shift, self.bad_shift, self.len)
        } else {
            let dangling = std::ptr::NonNull::<isize>::dangling().as_ptr() as usize;
            (dangling, dangling, 0)
        };
        // SAFETY: the live magic binary owns the needle and, for a longer needle, both tables,
        // which `create` filled before publishing it; an empty table has a dangling address.
        unsafe {
            (
                std::slice::from_raw_parts(self.needle as *const u8, self.len),
                std::slice::from_raw_parts(good as *const isize, shifts),
                std::slice::from_raw_parts(bad as *const isize, shifts.min(1) * ALPHABET_SIZE),
            )
        }
    }
}

/// ACTrie: the nodes follow the header in the same magic binary, with edges between them.
#[repr(C)]
pub(super) struct AhoCorasick {
    /// `counter`.
    counter: u32,
    /// `root`.
    root: NodePtr,
}

arinsal_term::magic_payload!(AhoCorasick => cleanup_my_data_ac);

/// ACNode.
#[repr(C)]
struct Node {
    /// `d`.
    depth: u32,
    /// `final`.
    final_pattern: i32,
    /// `h`, null until `ac_compute_failure_functions`.
    failure: NodePtr,
    /// `g`.
    edges: [NodePtr; ALPHABET_SIZE],
}

const _: () = {
    assert!(size_of::<BoyerMoore>() == 32);
    assert!(size_of::<AhoCorasick>() == 16);
    assert!(size_of::<Node>() == 2064);
};

/// An `ACNode *` into a live compiled pattern; 0 is `NULL`.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct NodePtr(usize);

impl NodePtr {
    /// `NULL`.
    pub(super) const NULL: Self = Self(0);

    #[inline(always)]
    fn node(self) -> &'static Node {
        debug_assert!(self != Self::NULL);
        // SAFETY: a non-null node pointer is only read while a search holds the pattern binary
        // live (`ctx->pat_bin`); the compiler alone wrote the nodes, before publishing it.
        unsafe { &*(self.0 as *const Node) }
    }

    /// `q->d`.
    #[inline(always)]
    pub(super) fn depth(self) -> usize {
        self.node().depth as usize
    }

    /// `q->final`.
    #[inline(always)]
    pub(super) fn final_pattern(self) -> i32 {
        self.node().final_pattern
    }

    /// `q->g[c]`, `None` for `NULL`.
    #[inline(always)]
    pub(super) fn edge(self, c: u8) -> Option<Self> {
        let g = self.node().edges[c as usize];
        (g != Self::NULL).then_some(g)
    }

    /// `q->h`.
    #[inline(always)]
    pub(super) fn failure(self) -> Self {
        self.node().failure
    }
}

impl AhoCorasick {
    /// `create_acdata(&my, characters, &qbuff, &bin)`, `ac_add_one_pattern` for each binary of
    /// `patterns`, then `ac_compute_failure_functions`.
    // Port of erts/emulator/beam/erl_bif_binary.c (do_binary_match_compile, create_acdata,
    // ac_add_one_pattern, ac_compute_failure_functions), OTP-29.1.1.
    pub(super) fn create(characters: usize, patterns: Term) -> MagicBin {
        let (bin, act, nodes) = allocate(
            Self {
                counter: 0,
                root: NodePtr::NULL,
            },
            (characters + 1) * size_of::<Node>(),
        );
        let mut qbuff = Vec::with_capacity(characters);
        // SAFETY: this binary is private until compilation ends. The root and each new node
        // (at most one per input byte) occupy distinct aligned slots of its tail, written
        // before any edge or failure pointer names them.
        unsafe {
            let nodes = nodes.cast::<Node>();
            nodes.write(Node {
                depth: 0,
                final_pattern: 0,
                failure: NodePtr::NULL,
                edges: [NodePtr::NULL; ALPHABET_SIZE],
            });
            let root = NodePtr(nodes as usize);
            (*act).root = root;
            let mut next = nodes.add(1);
            // ac_add_one_pattern
            let mut t = patterns;
            while let Ok(cell) = arinsal_term::raw::Cons::try_from(t) {
                let (b, tail) = cell.pair();
                t = tail;
                arinsal_term::erl_bits::with_aligned_bytes(b, |x| {
                    // Always increase the counter, even for a duplicate.
                    (*act).counter += 1;
                    let n = (*act).counter;
                    let mut acn = nodes;
                    for (i, &c) in x.iter().enumerate() {
                        let g = (*acn).edges[c as usize];
                        if g != NodePtr::NULL {
                            acn = g.0 as *mut Node;
                        } else {
                            next.write(Node {
                                depth: (i + 1) as u32,
                                final_pattern: 0,
                                failure: root,
                                edges: [NodePtr::NULL; ALPHABET_SIZE],
                            });
                            (*acn).edges[c as usize] = NodePtr(next as usize);
                            acn = next;
                            next = next.add(1);
                        }
                    }
                    if (*acn).final_pattern == 0 {
                        (*acn).final_pattern = n as i32;
                    }
                })
                .expect("ASSERT(bytes)");
            }
            // ac_compute_failure_functions
            for i in 0..ALPHABET_SIZE {
                let g = (*nodes).edges[i];
                if g != NodePtr::NULL {
                    (*(g.0 as *mut Node)).failure = root;
                    qbuff.push(g);
                }
            }
            let mut qh = 0;
            while qh < qbuff.len() {
                let parent = qbuff[qh].0 as *const Node;
                qh += 1;
                for i in 0..ALPHABET_SIZE {
                    let child = (*parent).edges[i];
                    if child == NodePtr::NULL {
                        continue;
                    }
                    qbuff.push(child);
                    let child = child.0 as *mut Node;
                    let mut r = (*parent).failure;
                    while r != NodePtr::NULL && (*(r.0 as *const Node)).edges[i] == NodePtr::NULL {
                        r = (*(r.0 as *const Node)).failure;
                    }
                    if r == NodePtr::NULL {
                        let g = (*nodes).edges[i];
                        (*child).failure = if g == NodePtr::NULL { root } else { g };
                    } else {
                        (*child).failure = (*(r.0 as *const Node)).edges[i];
                        if (*child).final_pattern == 0
                            && (*((*child).failure.0 as *const Node)).final_pattern != 0
                        {
                            (*child).final_pattern = -1;
                        }
                    }
                }
            }
            (*nodes).failure = root;
        }
        bin
    }

    /// `act->root`.
    pub(super) fn root(&self) -> NodePtr {
        self.root
    }
}

/// `erts_create_magic_binary(datasize, destructor)` and `init_my_allocator`: the header `T`
/// at `ERTS_MAGIC_BIN_DATA`, then `trailing` bytes for `my_alloc`.
fn allocate<T: MagicPayload>(header: T, trailing: usize) -> (MagicBin, *mut T, *mut u8) {
    let orig_size = MAGIC_BIN_DATA_OFFSET + size_of::<T>() + trailing;
    let bin = MagicBin::with_uninit_trailing_and_refn(
        header,
        trailing,
        8,
        orig_size,
        crate::unique::next_ref_words(),
    );
    let data = bin.trailing_ptr::<T>(8).expect("search pattern allocation");
    // SAFETY: both headers are naturally 8-byte aligned and end at the start of the
    // trailing region. The caller has sole access until it publishes the binary.
    let head = unsafe { data.cast::<T>().sub(1) };
    (bin, head, data)
}

/// `erts_magic_ref2bin(term)` of an internal magic reference held in a live BIF argument or
/// trap register.
// Port of erts/emulator/beam/erl_bif_binary.c (maybe_binary_match_compile, binary_find_trap),
// OTP-29.1.1.
pub(super) fn magic_ref<'a>(term: Term) -> Option<&'a MagicRef> {
    // SAFETY: the BIF keeps the magic reference on its live process heap during the borrow.
    unsafe { term.magic_ref() }
}

/// `ERTS_MAGIC_BIN_DATA(ctx->pat_bin)`: the `BMData` or `ACTrie` of the pattern binary at
/// address `pat_bin`, if it holds a `T`.
///
/// Contract: `pat_bin` is a live magic binary for the call: either the `{bm|ac, Ref}` argument
/// or trap argument 3 holds it, or the BIF still holds the count `do_binary_match_compile`
/// created.
// Port of erts/emulator/beam/erl_binary.h (ERTS_MAGIC_BIN_DATA), OTP-29.1.1.
#[inline(always)]
pub(super) fn pat_bin_data<'a, T: MagicPayload>(pat_bin: usize) -> Option<&'a T> {
    // SAFETY: the contract above.
    unsafe { &*(pat_bin as *const MagicRef) }.downcast_ref::<T>()
}

/// The count of a pattern binary `do_binary_match_compile` created, taken back from the
/// `Binary *pat_bin` address the BIF held it as: for `erts_mk_magic_ref` in
/// `bf_context_export` or for `erts_bin_free` in `binary_match`/`binary_split`.
///
/// Contract: `pat_bin` came from [`pat_bin_give`] of that binary in this BIF call and is taken
/// back at most once.
// Port of erts/emulator/beam/erl_bif_binary.c (bf_context_export, binary_match), OTP-29.1.1.
pub(super) fn pat_bin_take(pat_bin: usize) -> MagicBin {
    assert!(pat_bin != 0, "pat_bin != NULL");
    // SAFETY: the contract above; the count moves back into exactly one owner.
    unsafe { MagicBin::from_raw_held(pat_bin as *const MagicRef) }
}

/// `*binp = bin` of `do_binary_match_compile`: the creation count of a new pattern binary,
/// held from here on as the bare `Binary *` address until [`pat_bin_take`].
pub(super) fn pat_bin_give(bin: MagicBin) -> usize {
    let pat_bin = MagicBin::as_ptr(&bin) as usize;
    std::mem::forget(bin);
    pat_bin
}

/// `ERTS_MAGIC_BIN_DATA(ctx_bin)` of the trap term `bf_context_export` made.
///
/// Contract: `trap_term` is the live magic reference of a `BinaryFindContext` in this
/// process's registers or heap; the returned context is the only reference to it while used.
// Port of erts/emulator/beam/erl_binary.h (ERTS_MAGIC_BIN_DATA), OTP-29.1.1.
pub(super) fn bf_context_data<'a>(trap_term: Term) -> &'a mut BinaryFindContext {
    let ctx = trap_term
        .with_magic_payload_mut(|ctx: &mut BinaryFindContext| std::ptr::from_mut(ctx))
        .expect("ERTS_MAGIC_BIN_DESTRUCTOR(ctx_bin) == bf_context_destructor");
    // SAFETY: the contract above; the payload lives inline in the binary the term holds.
    unsafe { &mut *ctx }
}

/// The `len` bytes at `bytes`: `ERTS_GET_BITSTRING`'s `base` plus a byte offset, read as erts
/// reads `base[i]`.
///
/// Contract: the range lies inside the storage of a bitstring the running BIF holds as an
/// argument (or keeps in a trap argument); the storage stays live and is not written by
/// anyone else while the slice is used.
// Port of erts/emulator/beam/erl_bits.h (ERTS_GET_BITSTRING: `base`), OTP-29.1.1.
#[inline(always)]
pub(super) fn bitstring_bytes<'a>(bytes: *const u8, len: usize) -> &'a [u8] {
    if len == 0 {
        return &[];
    }
    // SAFETY: the contract above.
    unsafe { std::slice::from_raw_parts(bytes, len) }
}

/// The `len` bytes at `bytes` of a bitstring this BIF allocated (`erts_new_binary` /
/// `erts_new_bitstring`'s `to_base`) or owns unshared (`binary_copy_trap`'s target).
///
/// Contract: the range lies inside the payload of a bitstring created by this BIF call or a
/// previous call of its trap, not yet visible to any other process; nothing else reads or
/// writes it while the slice is used.
// Port of erts/emulator/beam/erl_bits.c (erts_new_bitstring: `*data`), OTP-29.1.1.
#[inline(always)]
pub(super) fn bitstring_bytes_mut<'a>(bytes: usize, len: usize) -> &'a mut [u8] {
    if len == 0 {
        return &mut [];
    }
    // SAFETY: the contract above.
    unsafe { std::slice::from_raw_parts_mut(bytes as *mut u8, len) }
}
