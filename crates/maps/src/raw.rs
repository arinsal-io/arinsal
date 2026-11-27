//! Raw heap layout operations ported from `erts/emulator/beam/erl_map.c`.

use crate::{
    FLATMAP_HEADER_WORDS, MAP, MAP_HEADER_FLATMAP, MapError, MapResult, bits, boxed,
    hashmap_insert, key_cmp, term,
};
use arinsal_term::{HeapAlloc, Term, TermError, exact_eq, internal_hash};
use std::cmp::Ordering;
use std::mem::MaybeUninit;

/// `Map#{Key := Value}` / `maps:update/3`. Reports `Badkey` when the key is absent.
// Port of erts/emulator/beam/erl_map.c:2036-2103 (erts_maps_update), OTP-29.1.1.
#[inline(always)]
pub fn update<H: HeapAlloc + ?Sized>(
    map: Term,
    key: Term,
    value: Term,
    heap: &mut H,
) -> MapResult<Term> {
    match map.header() {
        Some(header) if header & 0xff == MAP => {}
        Some(header) if header & 63 == MAP => return hashmap_insert(map, key, value, true, heap),
        _ => return Err(MapError::Badmap(map)),
    }
    // SAFETY: the header selects a live flatmap. HAlloc reserves the header and every value
    // slot without collecting, so the source and destination stay live and disjoint.
    unsafe {
        let mp = map.raw_ptr();
        let n = *mp.add(1) as usize;
        if n == 0 {
            return Err(MapError::Badkey(key));
        }
        let keys = *mp.add(2);
        let ks = term(keys).raw_ptr().add(1);
        let mut vs = mp.add(FLATMAP_HEADER_WORDS);
        let need = FLATMAP_HEADER_WORDS + n;
        let start = heap.alloc_halloc(need);
        *start = MAP_HEADER_FLATMAP;
        *start.add(1) = n as u64;
        *start.add(2) = keys;
        let mut hp = start.add(FLATMAP_HEADER_WORDS);

        let mut i = 0;
        if key.is_immed() {
            while i < n && *ks.add(i) != bits(key) {
                *hp = *vs;
                hp = hp.add(1);
                vs = vs.add(1);
                i += 1;
            }
        } else {
            while i < n && !exact_eq(term(*ks.add(i)), key) {
                *hp = *vs;
                hp = hp.add(1);
                vs = vs.add(1);
                i += 1;
            }
        }
        if i == n {
            heap.release_halloc_tail(start.add(need), start);
            return Err(MapError::Badkey(key));
        }
        if *vs == bits(value) {
            heap.release_halloc_tail(start.add(need), start);
            return Ok(map);
        }
        *hp = bits(value);
        i += 1;
        if i < n {
            std::ptr::copy_nonoverlapping(vs.add(1), hp.add(1), n - i);
        }
        Ok(boxed(start))
    }
}

/// Returns the address of a value in a live flatmap or HAMT.
// Port of erts/emulator/beam/erl_map.c:186-217 (erts_maps_get), OTP-29.1.1: only the HAMT arm
// hashes the key (`hashmap_make_hash`); the flatmap arm compares keys without hashing.
pub(crate) fn get_ptr(map: Term, key: Term) -> Option<*const u64> {
    // SAFETY: callers checked that `map` is a live map.
    let header = unsafe { map.raw_ptr().read() };
    if header & 0xc0 == 0 {
        flatmap_get_ptr(map, key)
    } else {
        hashmap_get_ptr(map, key, internal_hash(key))
    }
}

/// The flatmap arm of `erts_maps_get`: a word compare for an immediate key, `EQ` otherwise.
// Port of erts/emulator/beam/erl_map.c:189-217 (erts_maps_get), OTP-29.1.1.
#[inline(never)]
pub(crate) fn flatmap_get_ptr(map: Term, key: Term) -> Option<*const u64> {
    // SAFETY: callers checked that `map` is a live flatmap; its key tuple and value slots remain
    // allocated until the owning process performs a moving collection.
    unsafe {
        let ptr = map.raw_ptr();
        let n = *ptr.add(1) as usize;
        if n == 0 {
            return None;
        }
        let keys = term(*ptr.add(2)).raw_ptr().add(1);
        let values = ptr.add(3);
        if key.is_immed() {
            let key = key.raw_bits();
            for index in 0..n {
                if *keys.add(index) == key {
                    return Some(values.add(index));
                }
            }
        } else {
            for index in 0..n {
                if exact_eq(term(*keys.add(index)), key) {
                    return Some(values.add(index));
                }
            }
        }
        None
    }
}

/// The HAMT arm of `erts_maps_get` with the key's hash already computed.
// Port of erts/emulator/beam/erl_map.c:2424-2474 (erts_hashmap_get), OTP-29.1.1.
pub(crate) fn hashmap_get_ptr(map: Term, key: Term, mut hash: u64) -> Option<*const u64> {
    // SAFETY: callers checked that `map` is a live HAMT; its nodes remain allocated until the
    // owning process performs a moving collection.
    unsafe {
        let ptr = map.raw_ptr();
        let mut node_ptr = ptr.add(1);
        let mut node_header = ptr.read();
        loop {
            let bitmap = ((node_header >> 16) & 0xffff) as u16;
            let mut index = (hash & 0xf) as usize;
            if bitmap != u16::MAX {
                let bit = 1_u16 << index;
                if bitmap & bit == 0 {
                    return None;
                }
                index = (bitmap & (bit - 1)).count_ones() as usize;
            }
            let child = term(*node_ptr.add(index + 1));
            if bits(child) & 3 == 1 {
                let pair = child.raw_ptr();
                return exact_eq(term(*pair), key).then_some(pair.add(1));
            }

            hash >>= 4;
            node_ptr = child.raw_ptr();
            node_header = *node_ptr;
            if node_header & 63 == 0 {
                let arity = (node_header >> 6) as usize;
                for index in 0..arity {
                    let pair = term(*node_ptr.add(index + 1)).raw_ptr();
                    if exact_eq(term(*pair), key) {
                        return Some(pair.add(1));
                    }
                }
                return None;
            }
        }
    }
}

/// Copies the term at a pointer returned by [`get_ptr`].
pub(crate) fn read_get_ptr(value: *const u64) -> Term {
    // SAFETY: `get_ptr` returns a value slot inside the still-live input map.
    term(unsafe { value.read() })
}

/// Cursor over HAMT child words, matching the advancing `Eterm*` cursors in
/// `hashmap_merge`.
// Port of erts/emulator/beam/erl_map.c:1615-1804 (hashmap_merge), OTP-29.1.1.
#[derive(Clone, Copy)]
pub(crate) struct HamtCursor {
    at: *const u64,
}

// SAFETY: cursors point only into process-owned, non-moving HAMT nodes. A trapped merge disables
// GC until it resumes or is destroyed, and the owning trap context serializes scheduler access.
unsafe impl Send for HamtCursor {}
// SAFETY: shared cursors only read immutable map words; cursor advancement requires `&mut self`.
unsafe impl Sync for HamtCursor {}

impl HamtCursor {
    /// Cursor used only until `open_node` replaces it with a live node cursor.
    pub(crate) const fn empty() -> Self {
        Self {
            at: std::ptr::NonNull::<u64>::dangling().as_ptr(),
        }
    }

    /// Start at the first child word in a live, non-moving map node.
    #[inline(always)]
    pub(crate) fn from_words(words: &'static [u64]) -> Self {
        Self { at: words.as_ptr() }
    }

    /// Read the current child without a per-step slice bounds check.
    #[inline(always)]
    pub(crate) fn current(self) -> Term {
        // SAFETY: `open_node` initializes this cursor into a live HAMT node, and the process
        // heap does not move that node while the merge runs or while its trap state is saved.
        term(unsafe { self.at.read() })
    }

    /// Read and advance one child, as `*srcA++` / `*srcB++` do in erts.
    #[inline(always)]
    pub(crate) fn next(&mut self) -> Term {
        let value = self.current();
        self.at = self.at.wrapping_add(1);
        value
    }

    /// Advance over the paired child after a recursive merge.
    #[inline(always)]
    pub(crate) fn advance(&mut self) {
        self.at = self.at.wrapping_add(1);
    }

    /// Read a collision-node child at an offset from this cursor.
    #[inline(always)]
    pub(crate) fn get_at(self, offset: usize) -> Term {
        // SAFETY: collision-node sizes and the paired source ranges are established by
        // `hashmap_merge` before `merge_collision_node` reads these offsets.
        term(unsafe { self.at.wrapping_add(offset).read() })
    }
}

/// One level of the parallel HAMT walk, initialized in the order of the merge labels.
// Port of erts/emulator/beam/erl_map.c:1467-1476 (HashmapMergePStackType), OTP-29.1.1.
#[derive(Clone, Copy)]
#[repr(C)]
pub(crate) struct HashmapMergeFrame {
    nodes: [MaybeUninit<Term>; 2],
    pub(crate) src_a: HamtCursor,
    pub(crate) src_b: HamtCursor,
    pub(crate) abm: MaybeUninit<u32>,
    pub(crate) bbm: MaybeUninit<u32>,
    pub(crate) rbm: MaybeUninit<u32>,
    /// `&1`: unique A content in this node, `&2`: unique B content.
    pub(crate) mix: i32,
    ix: MaybeUninit<i32>,
    children: [MaybeUninit<u64>; 16],
}

impl HashmapMergeFrame {
    /// Initialize the three fields set by `PSTACK_PUSH` at a bit clash.
    #[inline(always)]
    pub(crate) fn new(src_a: HamtCursor, src_b: HamtCursor) -> Self {
        Self {
            nodes: [MaybeUninit::uninit(); 2],
            src_a,
            src_b,
            abm: MaybeUninit::uninit(),
            bbm: MaybeUninit::uninit(),
            rbm: MaybeUninit::uninit(),
            mix: 0,
            ix: MaybeUninit::uninit(),
            children: [MaybeUninit::uninit(); 16],
        }
    }

    /// Store the input nodes at the `recurse` label.
    #[inline(always)]
    pub(crate) fn set_nodes(&mut self, node_a: Term, node_b: Term) {
        self.nodes = [MaybeUninit::new(node_a), MaybeUninit::new(node_b)];
    }

    /// Input nodes already read by `recurse`.
    #[inline(always)]
    pub(crate) fn nodes(&self) -> [Term; 2] {
        // SAFETY: root setup or the recurse label initialized both nodes.
        unsafe { self.nodes.map(|node| node.assume_init()) }
    }

    /// The input nodes' bitmaps.
    #[inline(always)]
    pub(crate) fn bitmaps(&self) -> (u32, u32) {
        // SAFETY: recurse writes both bitmaps for a non-collision frame before merging children.
        unsafe { (self.abm.assume_init(), self.bbm.assume_init()) }
    }

    /// Start building the output node from the union of its input bitmaps.
    #[inline(always)]
    pub(crate) fn start_children(&mut self) {
        let (abm, bbm) = self.bitmaps();
        self.ix.write(0);
        self.rbm.write(abm | bbm);
    }

    /// Bitmap of children the merge has yet to visit.
    #[inline(always)]
    pub(crate) fn pending(&self) -> u32 {
        // SAFETY: merge_nodes initialized rbm before this frame began accepting children.
        unsafe { self.rbm.assume_init() }
    }

    /// Store one child selected by the frame's pending bitmap.
    #[inline(always)]
    pub(crate) fn append_child(&mut self, value: u64) {
        // SAFETY: `hashmap_merge` consumes at most the sixteen bits in a HAMT bitmap, so
        // ix is initialized and within the output array when appending a child.
        unsafe {
            let ix = self.ix.assume_init_mut();
            self.children
                .as_mut_ptr()
                .add(*ix as usize)
                .write(std::mem::MaybeUninit::new(value));
            *ix += 1;
        }
    }

    /// Borrow the initialized prefix copied into a newly allocated HAMT node.
    #[inline(always)]
    pub(crate) fn children(&self) -> &[u64] {
        // SAFETY: ix counts the slots written by append_child and is bounded by the bitmap.
        unsafe {
            std::slice::from_raw_parts(
                self.children.as_ptr().cast::<u64>(),
                self.ix.assume_init() as usize,
            )
        }
    }
}

// Port of erts/emulator/beam/erl_map.c:367-472 (flatmap_from_validated_list), OTP-29.1.1.
pub(crate) fn flatmap_from_validated_list<H: HeapAlloc + ?Sized>(
    allocated: usize,
    pairs: impl Iterator<Item = (Term, Term)>,
    heap: &mut H,
) -> Result<Term, TermError> {
    if allocated == 0 {
        return Ok(crate::empty_flatmap(heap));
    }

    let words = 3 + 1 + 2 * allocated;
    let (_block, ptr) = arinsal_term::alloc_terms(heap, words);
    // SAFETY: alloc_terms reserved the complete flatmap block, and the iterator and comparator
    // do not allocate or move this heap block until construction completes.
    unsafe {
        let tuple_arity = ptr;
        let ks = ptr.add(1);
        let mp = ks.add(allocated);
        let vs = mp.add(3);
        tuple_arity.write(bits(term((allocated as u64) << 6)));
        mp.write(bits(term(MAP_HEADER_FLATMAP)));
        mp.add(1).write(bits(term(allocated as u64)));
        mp.add(2).write(bits(term(ptr as u64 | 2)));

        let mut pairs = pairs;
        let (key, value) = pairs
            .next()
            .expect("validated list length matches the iterator");
        ks.write(bits(key));
        vs.write(bits(value));
        let mut size = 1usize;
        let mut unused_size = 0usize;

        for (key, value) in pairs {
            let mut idx = size;
            let mut ordering = Ordering::Less;
            while idx > 0 {
                ordering = key_cmp(key, term(*ks.add(idx - 1)));
                if ordering != Ordering::Less {
                    break;
                }
                idx -= 1;
            }
            if ordering == Ordering::Equal {
                ks.add(idx - 1).write(bits(key));
                vs.add(idx - 1).write(bits(value));
                unused_size += 1;
            } else {
                let mut i = size;
                while i > idx {
                    ks.add(i).write(*ks.add(i - 1));
                    vs.add(i).write(*vs.add(i - 1));
                    i -= 1;
                }
                ks.add(idx).write(bits(key));
                vs.add(idx).write(bits(value));
                size += 1;
            }
        }

        if unused_size > 0 {
            ks.add(size)
                .write(bits(term(((unused_size as u64 - 1) << 6) | 0x08)));
            heap.release(vs.add(size + unused_size), vs.add(size));
        }
        tuple_arity.write(bits(term((size as u64) << 6)));
        mp.add(1).write(bits(term(size as u64)));
        Ok(boxed(mp))
    }
}
