//! Port of `erts/emulator/beam/erl_map.c` and `jit/beam_jit_common.cpp`, OTP-29.1.1.

use crate::{
    FLATMAP_HEADER_WORDS, MAP, MAP_HEADER_FLATMAP, MapError, MapResult, bits, boxed,
    cmp_flatmap_keys, hashmap_insert, term,
};
use arinsal_term::raw::pstack::PStack;
use arinsal_term::{HeapAlloc, Term, exact_eq, internal_hash};
use std::cmp::Ordering;
use std::mem::MaybeUninit;

/// Insert in a HAMT already selected by the caller's map-header check.
///
/// # Safety
/// `map` must be a live HAMT head.
// Port of erts/emulator/beam/erl_map.c:2477-2794 (erts_hashmap_insert), OTP-29.1.1.
#[inline]
pub unsafe fn erts_hashmap_insert<H: HeapAlloc + ?Sized>(
    map: Term,
    key: Term,
    value: Term,
    exact: bool,
    heap: &mut H,
) -> MapResult<Term> {
    hashmap_insert(map, key, value, exact, heap)
}

/// Gets map elements from loader triplets and writes them into the compiled destinations.
/// BeamAsm supplies a live map and at least one loader triplet, with destinations in `reg`
/// and `stack`.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:706-767 (beam_jit_get_map_elements), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn beam_jit_get_map_elements(
    map: u64,
    reg: *mut u64,
    stack: *mut u64,
    mut n: u64,
    mut fs: *mut u64,
) -> u64 {
    let map = term(map);
    if map.is_flatmap() {
        // SAFETY: the flatmap is live and no collection takes place in this operation.
        let mp = unsafe { map.raw_ptr() };
        let mut size = read_word(mp, 1);
        if size == 0 {
            return 0;
        }
        // SAFETY: the validated map's key tuple stays live with it.
        let mut keys = unsafe { term(read_word(mp, 2)).raw_ptr() }.wrapping_add(1);
        let mut values = mp.wrapping_add(FLATMAP_HEADER_WORDS);
        while size != 0 {
            if exact_eq(term(read_word(fs, 0)), term(read_word(keys, 0))) {
                put_term_reg(read_word(values, 0), read_word(fs, 1), reg, stack);
                n -= 1;
                fs = fs.wrapping_add(3);
                if n == 0 {
                    return 1;
                }
            }
            keys = keys.wrapping_add(1);
            values = values.wrapping_add(1);
            size -= 1;
        }
        return 0;
    }

    debug_assert!(map.is_hashmap_head());
    while n != 0 {
        let hash = read_word(fs, 2);
        let key = term(read_word(fs, 0));
        debug_assert_eq!(hash, internal_hash(key));
        let Some(value) = hashmap_get_ptr(map, key, hash) else {
            return 0;
        };
        put_term_reg(read_word(value, 0), read_word(fs, 1), reg, stack);
        fs = fs.wrapping_add(3);
        n -= 1;
    }
    1
}

#[inline(always)]
fn read_word(words: *const u64, index: usize) -> u64 {
    // SAFETY: each cursor stays within its live map array or loader triplets.
    unsafe { words.add(index).read() }
}

// Port of erts/emulator/beam/beam_common.h:135-149 (PUT_TERM_REG), OTP-29.1.1.
#[inline(always)]
fn put_term_reg(value: u64, descriptor: u64, reg: *mut u64, stack: *mut u64) {
    const LOADER_X_REG: u64 = 0x3;
    const LOADER_Y_REG: u64 = 0x7;
    let index = (descriptor >> 4) as usize;
    // SAFETY: the loader encodes the destination as an in-bounds X or Y register.
    unsafe {
        match descriptor & 0xf {
            LOADER_X_REG => reg.add(index).write(value),
            LOADER_Y_REG => stack.add(index).write(value),
            _ => debug_assert!(false, "invalid map element destination"),
        }
    }
}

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

// SAFETY: once a stack can be saved, its cursors point only into process-owned, non-moving HAMT
// nodes. A trapped merge disables GC until it resumes or is destroyed.
unsafe impl Send for HamtCursor {}
// SAFETY: shared cursors only read immutable map words; cursor advancement requires `&mut self`.
unsafe impl Sync for HamtCursor {}

impl HamtCursor {
    /// Root source word. Recurse opens both heads before the stack can be saved.
    #[inline(always)]
    pub(crate) fn from_root(word: &u64) -> Self {
        Self {
            at: std::ptr::from_ref(word),
        }
    }

    /// Read the boxed header and put the cursor on the first child word.
    // Port of erts/emulator/beam/erl_map.c:1640-1662 (hashmap_merge), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn open_node(&mut self, node: Term) -> u64 {
        // SAFETY: recurse distinguishes leaves before opening a live boxed HAMT node.
        // The header can be followed by the head's size word and its children.
        unsafe {
            let header = node.raw_ptr();
            self.at = header.add(1);
            header.read()
        }
    }

    /// Read the current child without a per-step slice bounds check.
    #[inline(always)]
    pub(crate) fn current(self) -> Term {
        // SAFETY: the source points to a root argument or a child slot in a live HAMT node.
        // The process heap does not move those nodes until the merge completes.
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
}

/// Merge exactly ordered leaves after all hash bits have been used.
// Port of erts/emulator/beam/erl_map.c:1510-1555 (merge_collision_node), OTP-29.1.1.
pub(crate) fn merge_collision_node<H: HeapAlloc + ?Sized>(
    mut src_a: HamtCursor,
    mut sz_a: usize,
    mut src_b: HamtCursor,
    mut sz_b: usize,
    map_size: &mut usize,
    heap: &mut H,
) -> Term {
    debug_assert!(sz_a >= 1 && sz_b >= 1);
    let mut arity = sz_a + sz_b;
    let node = heap.alloc_halloc(1 + arity);
    // SAFETY: both sources have the requested number of live leaf slots. Every store is
    // inside the reserved tuple, and the unused tail is released before returning it.
    unsafe {
        let mut hp = node.add(1);
        let end = hp.add(arity);
        while sz_a != 0 && sz_b != 0 {
            let a = src_a.current();
            let b = src_b.current();
            let key_a = term(a.raw_ptr().read());
            let key_b = term(b.raw_ptr().read());
            let order = arinsal_term::cmp_exact(key_a, key_b);
            if order == Ordering::Less {
                hp.write(bits(a));
                src_a.advance();
                sz_a -= 1;
            } else {
                hp.write(bits(b));
                src_b.advance();
                sz_b -= 1;
                if order == Ordering::Equal {
                    src_a.advance();
                    sz_a -= 1;
                    arity -= 1;
                    *map_size -= 1;
                }
            }
            hp = hp.add(1);
        }
        debug_assert!(arity >= 2);
        for _ in 0..sz_a {
            hp.write(bits(src_a.next()));
            hp = hp.add(1);
        }
        for _ in 0..sz_b {
            hp.write(bits(src_b.next()));
            hp = hp.add(1);
        }
        heap.release_halloc_tail(end, hp);
        node.write((arity as u64) << 6);
        boxed(node)
    }
}

/// One level of the parallel HAMT walk, initialized in the order of the merge labels.
// Port of erts/emulator/beam/erl_map.c:1467-1476 (HashmapMergePStackType), OTP-29.1.1.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct HashmapMergeFrame {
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

/// `PSTACK_TOP` after a `PSTACK_POP` in `merge_nodes`.
// Port of erts/emulator/beam/erl_map.c (hashmap_merge, `sp = PSTACK_POP(s)`), OTP-29.1.1.
#[inline(always)]
pub(crate) fn top_frame<'s, const N: usize>(
    stack: &'s mut PStack<'_, HashmapMergeFrame, N>,
) -> &'s mut HashmapMergeFrame {
    // SAFETY: the merge pops only while `ctx.lvl > 0`, so the parent frame pushed at the bit
    // clash is still on the stack; restore leaves the saved stack's top frame in place.
    unsafe { stack.top_unchecked() }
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

    /// Allocate the mixed node and copy the initialized child words once.
    // Port of erts/emulator/beam/erl_map.c:1779-1794 (hashmap_merge), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn alloc_node<H: HeapAlloc + ?Sized>(
        &self,
        level: usize,
        size: usize,
        heap: &mut H,
    ) -> Term {
        use crate::merge::{HALLOC_EXTRA, HEAD_ARRAY, HEAD_BITMAP, NODE_BITMAP};

        let (abm, bbm) = self.bitmaps();
        let bitmap = (abm | bbm) as u16;
        // SAFETY: merge_nodes initializes ix and appends exactly ix children in bitmap order.
        // HAllocX reserves a disjoint destination with room for its header, optional size,
        // and all ix children, without moving the process heap.
        unsafe {
            let count = self.ix.assume_init() as usize;
            debug_assert_eq!(count, bitmap.count_ones() as usize);
            let (node, children) = if level == 0 {
                let node = heap.alloc_halloc_with_extra(2 + count, HALLOC_EXTRA);
                let header_type = if count == 16 { HEAD_ARRAY } else { HEAD_BITMAP };
                node.write(crate::header(header_type, bitmap));
                node.add(1).write(size as u64);
                (node, node.add(2))
            } else {
                let node = heap.alloc_halloc_with_extra(1 + count, HALLOC_EXTRA);
                node.write(crate::header(NODE_BITMAP, bitmap));
                (node, node.add(1))
            };
            std::ptr::copy_nonoverlapping(self.children.as_ptr().cast::<u64>(), children, count);
            boxed(node)
        }
    }
}

// Port of erts/emulator/beam/erl_map.c:367-472 (flatmap_from_validated_list), OTP-29.1.1.
pub(crate) fn flatmap_from_validated_list<H: HeapAlloc + ?Sized>(
    allocated: usize,
    pairs: impl Iterator<Item = (Term, Term)>,
    heap: &mut H,
) -> Term {
    if allocated == 0 {
        return crate::empty_flatmap(heap);
    }

    let words = 3 + 1 + 2 * allocated;
    let ptr = heap.alloc_halloc(words);
    // SAFETY: HAlloc reserved the complete flatmap block, and the iterator and comparator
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
        let mut comparison = 0;

        for (key, value) in pairs {
            let mut idx = size;
            while idx > 0 {
                comparison = cmp_flatmap_keys(key, term(*ks.add(idx - 1)));
                if comparison >= 0 {
                    break;
                }
                idx -= 1;
            }
            if comparison == 0 {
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
        boxed(mp)
    }
}

/// The `Eterm *hp` and `Eterm res` locals of an erts cons-building loop over one
/// `HAlloc(2 * cells)` block.
///
/// Port of the `hp = HAlloc(p, 2 * n); … res = CONS(hp, value, res); hp += 2;` loops in
/// erts/emulator/beam/erl_map.c (maps_keys_1_helper, hashmap_keys, hashmap_values,
/// hashmap_from_validated_list), OTP-29.1.1. It outlives one call only as a YCF local of a
/// yielded BIF, whose process has GC disabled meanwhile, so `hp` stays valid.
pub struct ConsCursor {
    hp: usize,
    res: Term,
}

impl ConsCursor {
    /// `hp = HAlloc(p, 2 * cells); res = NIL;`.
    #[inline(always)]
    pub fn halloc<H: HeapAlloc + ?Sized>(heap: &mut H, cells: usize) -> Self {
        Self {
            hp: heap.alloc_halloc(2 * cells) as usize,
            res: Term::NIL,
        }
    }

    /// `res = CONS(hp, head, res); hp += 2;`.
    #[inline(always)]
    pub fn cons(&mut self, head: Term) {
        self.res = self.cell(head, self.res);
    }

    /// `CONS(hp, head, tail); hp += 2;` as an independent cell, e.g. a HAMT leaf `[Key | Value]`.
    #[inline(always)]
    pub fn cell(&mut self, head: Term, tail: Term) -> Term {
        let hp = self.hp as *mut u64;
        // SAFETY: `hp` is inside the `HAlloc(2 * cells)` block this cursor was created over,
        // and the callers write at most `cells` cells, as the erts loops do.
        unsafe {
            hp.write(bits(head));
            hp.add(1).write(bits(tail));
        }
        self.hp += 2 * std::mem::size_of::<u64>();
        term(hp as u64 | 1)
    }

    /// The list built so far (`res`).
    #[inline(always)]
    pub fn res(&self) -> Term {
        self.res
    }
}
