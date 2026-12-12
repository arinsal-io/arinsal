//! Port of erts/emulator/beam/hash.c and hash.h (hash_init, hash_get, hash_put, hash_erase,
//! rehash, hash_foreach, hash_get_info), OTP-29.1.1.
//!
//! `Hash` is an array of bucket-chain heads under a fibonacci slot map, grown at 160% load and
//! shrunk at 20%. Entries start with a [`HashBucket`], are allocated by the table's
//! [`HashFunctions`] through `erts_alloc`, and are linked by `HashBucket *`, exactly as the C
//! objects are. It lives in this crate because `erts_bin_free` removes the magic
//! reference table entries (erl_bif_unique.c), which are hash.c entries.

mod raw;

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

use crate::typed::ErtsAlcType;
pub use raw::entry_ref;
use raw::matches_hash;

/// `HMALLOC_FUN` (hash.h): `void *(*)(int, size_t)`, the bucket array allocator.
pub type HmallocFun = fn(ErtsAlcType, usize) -> *mut c_void;
/// `HMFREE_FUN` (hash.h): `void (*)(int, void *)`, the bucket array free.
pub type HmfreeFun = fn(ErtsAlcType, *mut c_void);

/// `HashValue` of this 64-bit build.
pub type HashValue = u64;

const MAX_SHIFT: i32 = 64; // ERTS_SIZEOF_TERM * 8
const FIBONACCI: u64 = 11_400_714_819_323_198_485;

/// `HashBucket` (hash.h): the chain link and the stored hash value. `next` is the
/// `struct hash_bucket *` of the next entry. Both fields change only under the write lock; they
/// are atomics because lock-free readers hold shared references to the entries meanwhile.
#[repr(C)]
#[derive(Debug)]
pub struct HashBucket {
    next: AtomicPtr<HashBucket>,
    hvalue: AtomicU64,
}

impl HashBucket {
    /// A bucket not yet linked, as `atom_alloc` leaves it before `hash_put` fills it in.
    pub const fn new() -> Self {
        Self {
            next: AtomicPtr::new(std::ptr::null_mut()),
            hvalue: AtomicU64::new(0),
        }
    }

    /// The hash value `hash_put` stored.
    #[inline(always)]
    pub fn hvalue(&self) -> HashValue {
        self.hvalue.load(Ordering::Relaxed)
    }
}

impl Default for HashBucket {
    fn default() -> Self {
        Self::new()
    }
}

/// An object stored in a [`Hash`]: `#[repr(C)]` with a [`HashBucket`] as its first field (directly
/// or through an `IndexSlot`), so the address of the entry is the address of its bucket.
pub trait HashEntry {}

/// `HashFunctions` (hash.h) `hash`, `cmp`, `alloc` and `free`, kept in `Hash.fun`;
/// `meta_alloc`/`meta_free` are the [`HmallocFun`]/[`HmfreeFun`] its init function chose.
pub trait HashFunctions {
    /// The stored object.
    type Entry: HashEntry;
    /// What a lookup is keyed by (`tmpl`).
    type Template<'a>;
    /// `HashFunctions.hash`.
    fn hash(&self, tmpl: &Self::Template<'_>) -> HashValue;
    /// `HashFunctions.cmp`; true when `obj` matches `tmpl` (the C function returns 0).
    fn cmp(&self, tmpl: &Self::Template<'_>, obj: &Self::Entry) -> bool;
    /// `HashFunctions.alloc`: a new pointer-stable entry for the hash table.
    fn alloc(&self, tmpl: &Self::Template<'_>) -> *mut Self::Entry;
    /// `HashFunctions.free` (`HFREE_FUN`, `void (*)(void *)`), called for an unlinked entry
    /// under the table's write lock.
    fn free(&self, obj: *mut Self::Entry);
}

/// `hash_get_info` result.
pub struct HashStats {
    pub size: i32,
    pub used: i32,
    pub objs: i32,
    pub depth: i32,
}

/// `Hash` (hash.h). `bucket` is the vector of `1 << (MAX_SHIFT - shift)` chain heads
/// allocated by `meta_alloc` from `meta_alloc_type`.
pub struct Hash<F> {
    /// `Hash.fun`: `hash`, `cmp`, `alloc` and `free`.
    fun: F,
    /// `Hash.fun.meta_alloc`.
    meta_alloc: HmallocFun,
    /// `Hash.fun.meta_free`.
    meta_free: HmfreeFun,
    /// `Hash.meta_alloc_type`: the argument passed to `meta_alloc` and `meta_free`.
    meta_alloc_type: ErtsAlcType,
    /// `Hash.name` (hash.h): printed by `hash_info`.
    name: &'static str,
    /// `Hash.shift` (hash.h): how far the hash value is shifted to index the bucket array.
    pub shift: i32,
    max_shift: i32,
    shrink_threshold: i32,
    grow_threshold: i32,
    nobjs: i32,
    /// `HashBucket **bucket`.
    bucket: *mut *mut HashBucket,
}

impl<F: HashFunctions> Hash<F> {
    fn slots_for(shift: i32) -> usize {
        // Port of hash.c:41 (hash_get_slots).
        1_usize << (MAX_SHIFT - shift)
    }

    fn slots(&self) -> usize {
        Self::slots_for(self.shift)
    }

    /// Number of objects linked into the hash (`Hash.nobjs`).
    pub fn num_objects(&self) -> usize {
        self.nobjs as usize
    }

    fn set_thresholds(&mut self) {
        // Port of hash.c:108 (set_thresholds).
        let slots = self.slots() as i32;
        self.grow_threshold = (8 * slots) / 5;
        self.shrink_threshold = if self.shift < self.max_shift {
            slots / 5
        } else {
            -1
        };
    }

    /// Port of hash.c:121 (hash_init) with `meta_alloc = erts_alloc`, `meta_free = erts_free`,
    /// as atom.c, index.c users and erl_node_tables.c set them.
    pub fn init(ty: ErtsAlcType, name: &'static str, size: i32, fun: F) -> Self {
        Self::init_with_meta_allocator(
            ty,
            name,
            size,
            fun,
            raw::hash_erts_alloc,
            raw::hash_erts_free,
        )
    }

    /// `hash_init` with malloc and free for errno lookups before `erts_alloc_init`.
    // Port of erts/emulator/beam/erl_errno_str.c (errno_meta_alloc, errno_meta_free with
    // `used_before_init`), OTP-29.1.1.
    pub fn init_malloc(ty: ErtsAlcType, name: &'static str, size: i32, fun: F) -> Self {
        Self::init_with_meta_allocator(ty, name, size, fun, raw::alloc_buckets, raw::free_buckets)
    }

    // Port of hash.c:121 (hash_init), HashFunctions.meta_alloc and meta_free.
    fn init_with_meta_allocator(
        ty: ErtsAlcType,
        name: &'static str,
        size: i32,
        fun: F,
        meta_alloc: HmallocFun,
        meta_free: HmfreeFun,
    ) -> Self {
        let mut shift = 1;
        while (1_i64 << shift) < i64::from(size) {
            shift += 1;
        }
        let shift = MAX_SHIFT - shift;
        let mut hash = Self {
            fun,
            meta_alloc,
            meta_free,
            meta_alloc_type: ty,
            name,
            shift,
            max_shift: shift,
            shrink_threshold: -1,
            grow_threshold: 0,
            nobjs: 0,
            bucket: std::ptr::null_mut(),
        };
        hash.set_thresholds();
        hash.bucket = hash.alloc_bucket();
        hash
    }

    /// `meta_alloc(meta_alloc_type, sz)` and `memzero` of a bucket vector of `hash_get_slots`.
    // Port of hash.c (hash_init, rehash), OTP-29.1.1.
    fn alloc_bucket(&self) -> *mut *mut HashBucket {
        let sz = self.slots() * size_of::<*mut HashBucket>();
        let bucket = (self.meta_alloc)(self.meta_alloc_type, sz).cast::<*mut HashBucket>();
        raw::memzero(bucket, self.slots());
        bucket
    }

    #[inline(always)]
    pub fn slot_of(&self, mut hv: HashValue) -> usize {
        // Port of hash.h:108 (hash_get_slot), the fibonacci mapping.
        let shift = self.shift as u32;
        hv ^= hv >> shift;
        (FIBONACCI.wrapping_mul(hv) >> shift) as usize
    }

    #[inline(always)]
    fn head(&self, ix: usize) -> *mut HashBucket {
        debug_assert!(ix < self.slots());
        raw::head(self.bucket, ix)
    }

    fn set_head(&mut self, ix: usize, b: *mut HashBucket) {
        debug_assert!(ix < self.slots());
        raw::set_head(self.bucket, ix, b)
    }

    /// Port of hash.c:43 (hash_get_info).
    pub fn stats(&self) -> HashStats {
        let size = self.slots();
        let mut max_depth = 0;
        let mut used = 0;
        for ix in 0..size {
            let mut depth = 0;
            let mut b = self.head(ix);
            while !b.is_null() {
                depth += 1;
                b = bucket_ref(b).next.load(Ordering::Relaxed);
            }
            if depth > 0 {
                used += 1;
                max_depth = max_depth.max(depth);
            }
        }
        HashStats {
            size: size as i32,
            used,
            objs: self.nobjs,
            depth: max_depth,
        }
    }

    /// `h->name`.
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// `h->fun`.
    pub fn fun(&self) -> &F {
        &self.fun
    }

    /// `hash_info(to, arg, h)`: the `=hash_table:<name>` section of a crash dump.
    // Port of erts/emulator/beam/hash.c (hash_info), OTP-29.1.1.
    pub fn hash_info(&self, to: &mut impl std::io::Write) {
        let hi = self.stats();
        drop(writeln!(to, "=hash_table:{}", self.name));
        drop(writeln!(to, "size: {}", hi.size));
        drop(writeln!(to, "used: {}", hi.used));
        drop(writeln!(to, "objs: {}", hi.objs));
        drop(writeln!(to, "depth: {}", hi.depth));
    }

    /// Port of hash.c:300 (hash_foreach): `f` on every object.
    pub fn foreach(&self, mut f: impl FnMut(&F::Entry)) {
        for ix in 0..self.slots() {
            let mut b = self.head(ix);
            while !b.is_null() {
                let next = bucket_ref(b).next.load(Ordering::Relaxed);
                f(entry_ref::<F::Entry>(b));
                b = next;
            }
        }
    }

    /// Bytes of the bucket array of `hash_table_sz`, without the `Hash` header and name.
    pub fn bucket_bytes(&self) -> usize {
        self.slots() * std::mem::size_of::<*mut HashBucket>()
    }

    /// Port of hash.c:187 (rehash).
    fn rehash(&mut self, grow: bool) {
        let old_size = self.slots();
        if grow {
            self.shift -= 1;
        } else {
            if self.shift == self.max_shift {
                return;
            }
            self.shift += 1;
        }
        let new_bucket = self.alloc_bucket();
        let old_bucket = std::mem::replace(&mut self.bucket, new_bucket);
        for ix in 0..old_size {
            let mut b = raw::head(old_bucket, ix);
            while !b.is_null() {
                let bucket = bucket_ref(b);
                let b_next = bucket.next.load(Ordering::Relaxed);
                let slot = self.slot_of(bucket.hvalue());
                bucket.next.store(self.head(slot), Ordering::Relaxed);
                self.set_head(slot, b);
                b = b_next;
            }
        }
        (self.meta_free)(self.meta_alloc_type, old_bucket.cast());
        self.set_thresholds();
    }

    /// Port of hash.h:133 (hash_fetch) / hash.c:226 (hash_get).
    #[inline]
    pub fn get(&self, tmpl: &F::Template<'_>) -> Option<&F::Entry> {
        let fun = &self.fun;
        let hval = fun.hash(tmpl);
        let mut b = self.head(self.slot_of(hval));
        while !b.is_null() {
            let bucket = bucket_ref(b);
            if matches_hash(bucket, hval) {
                let obj = entry_ref::<F::Entry>(b);
                if fun.cmp(tmpl, obj) {
                    return Some(obj);
                }
            }
            b = bucket.next.load(Ordering::Relaxed);
        }
        None
    }

    /// Port of hash.c:235 (hash_put): the object matching `tmpl`, made by `fun.alloc` when
    /// there is none.
    pub fn put(&mut self, tmpl: &F::Template<'_>) -> *mut F::Entry {
        let hval = self.fun.hash(tmpl);
        let ix = self.slot_of(hval);
        let mut b = self.head(ix);
        while !b.is_null() {
            let bucket = bucket_ref(b);
            if bucket.hvalue() == hval && self.fun.cmp(tmpl, entry_ref::<F::Entry>(b)) {
                return b.cast();
            }
            b = bucket.next.load(Ordering::Relaxed);
        }
        let obj = self.fun.alloc(tmpl);
        // `b = (HashBucket*) h->fun.alloc(tmpl)`: the entry starts with its bucket.
        let b = obj.cast::<HashBucket>();
        let bucket = bucket_ref(b);
        bucket.hvalue.store(hval, Ordering::Relaxed);
        bucket.next.store(self.head(ix), Ordering::Relaxed);
        self.set_head(ix, b);
        self.nobjs += 1;
        if self.nobjs > self.grow_threshold {
            self.rehash(true);
        }
        obj
    }

    /// Port of hash.c (hash_delete): free every object through `fun`, then the bucket array.
    pub fn delete(self) {
        for ix in 0..self.slots() {
            let mut b = self.head(ix);
            while !b.is_null() {
                let next = bucket_ref(b).next.load(Ordering::Relaxed);
                self.fun.free(b.cast());
                b = next;
            }
        }
        (self.meta_free)(self.meta_alloc_type, self.bucket.cast());
    }

    /// Port of hash.c (hash_remove): unlink the object matching `tmpl` and return it, without
    /// calling `HashFunctions.free`.
    pub fn remove(&mut self, tmpl: &F::Template<'_>) -> Option<NonNull<F::Entry>> {
        let hval = self.fun.hash(tmpl);
        let ix = self.slot_of(hval);
        let mut b = self.head(ix);
        let mut prev: *mut HashBucket = std::ptr::null_mut();
        while !b.is_null() {
            let bucket = bucket_ref(b);
            let next = bucket.next.load(Ordering::Relaxed);
            if bucket.hvalue() == hval && self.fun.cmp(tmpl, entry_ref::<F::Entry>(b)) {
                if !prev.is_null() {
                    bucket_ref(prev).next.store(next, Ordering::Relaxed);
                } else {
                    self.set_head(ix, next);
                }
                self.nobjs -= 1;
                if self.nobjs < self.shrink_threshold {
                    self.rehash(false);
                }
                return NonNull::new(b.cast());
            }
            prev = b;
            b = next;
        }
        None
    }

    /// Port of hash.c:262 (hash_erase). The entry is its own template: the object is found by
    /// its pointer, which is what `cmp(obj, obj)` establishes for unique keys.
    pub fn erase(&mut self, obj: *mut F::Entry) {
        let target = obj.cast::<HashBucket>();
        let ix = self.slot_of(bucket_ref(target).hvalue());
        let mut b = self.head(ix);
        let mut prev: *mut HashBucket = std::ptr::null_mut();
        while !b.is_null() {
            let next = bucket_ref(b).next.load(Ordering::Relaxed);
            if b == target {
                if !prev.is_null() {
                    bucket_ref(prev).next.store(next, Ordering::Relaxed);
                } else {
                    self.set_head(ix, next);
                }
                self.fun.free(obj);
                self.nobjs -= 1;
                if self.nobjs < self.shrink_threshold {
                    self.rehash(false);
                }
                return;
            }
            prev = b;
            b = next;
        }
    }
}

#[inline(always)]
fn bucket_ref<'a>(b: *const HashBucket) -> &'a HashBucket {
    entry_ref::<HashBucket>(b)
}
