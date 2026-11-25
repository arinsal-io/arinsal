// Port of erts/emulator/beam/erl_binary.h (ErtsMagicBinary, erts_create_magic_binary_x,
// erts_bin_release, erts_bin_free, erts_magic_binary_free, ERTS_MAGIC_BIN_DATA,
// ERTS_MAGIC_BIN_DESTRUCTOR) and erl_bif_unique.c (magic_ref_table,
// erts_magic_ref_lookup_bin__, erts_magic_ref_save_bin__, erts_magic_ref_remove_bin), OTP-29.1.1.
//
//! The magic binary block: one typed allocation laid out as `ErtsMagicBinary`
//! (`flags`, `apparent_size`, `refc`, `orig_size`, `destructor`, `refn`, `alloc_type`, then the
//! payload), and the raw accesses to it. All `unsafe` for magic binaries lives here.

use arinsal_alloc::typed::{
    BIN_FLAG_MAGIC, ErtsAlcType, MAGIC_INDIRECTION_SIZE, erts_alloc_enomem, erts_alloc_fnf,
    erts_free,
};
use std::collections::HashMap;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{OnceLock, RwLock};

/// `ERTS_MAGIC_DATA_OFFSET` on 64-bit targets: what `ERTS_MAGIC_BIN_ORIG_SIZE` adds to the
/// payload size.
pub const MAGIC_BIN_DATA_OFFSET: usize = 24;

/// `int (*destructor)(Binary *)`: finalizes the payload when the last count is released.
/// Each payload type has its own named destructor, and the destructor identifies the type.
/// `true` (erts 1) lets [`MagicBin`] free the block now; `false` (erts 0) means another owner
/// will call `erts_bin_free` after the payload's deferred lifetime ends.
pub type MagicDestructor = fn(ZeroCountMagicBin) -> bool;

/// A type that can be the data of a magic binary.
///
/// # Safety
/// `DESTRUCTOR` must be a function that no other type uses (it identifies the payload type in
/// [`MagicRef::downcast_ref`]), that finalizes and drops the payload exactly once before the
/// block is freed, and that returns `false` only when another owner will finish deallocation.
/// The unique named destructor is the invariant that permits safe typed payload access.
/// If [`MagicPayload::external_data_bytes`] returns `Some`, those bytes must remain
/// readable and immutable or synchronized until the payload is dropped.
/// [`crate::magic_payload!`] defines a distinct non-inlined destructor per type.
pub unsafe trait MagicPayload: Send + Sync + Sized + 'static {
    /// `ERTS_MAGIC_BIN_DESTRUCTOR` of binaries holding a `Self`.
    const DESTRUCTOR: MagicDestructor;

    /// Bytes whose storage is kept alive by this payload, if it owns external bytes.
    ///
    /// Implementations returning `Some` must keep the complete slice readable and immutable or
    /// synchronized while this payload remains live.
    fn external_data_bytes<'a>(&'a self, _block: &'a MagicRef) -> Option<&'a [u8]> {
        None
    }
}

/// A magic payload that can only be mutated by the one process that owns its trap reference.
///
/// Shared payloads such as atomics arrays, compiled binary patterns, and table handles must not
/// implement this trait. Their access remains immutable or uses their own synchronization.
///
/// # Safety
/// Every live reference to this payload must remain reachable only by its owning process, and
/// the runtime must never run two accesses to it concurrently. This must hold for every safe
/// path that can obtain the payload, for its entire lifetime.
pub unsafe trait ExclusiveMagicPayload: MagicPayload {}

/// Mark a magic payload whose state is confined to one process's trap continuation.
///
/// Use only for payloads stored in a process-local trap reference. Do not use for magic binaries
/// that can be shared between processes or accessed concurrently.
#[macro_export]
macro_rules! exclusive_magic_payload {
    ($($ty:ty),+ $(,)?) => {$(
        // SAFETY: the invocation asserts this payload's process-local trap lifetime.
        unsafe impl $crate::ExclusiveMagicPayload for $ty {}
    )+};
}

/// Declare the magic binary destructor of a payload type, like the named destructor erts
/// passes to `erts_create_magic_binary` (`db_table_tid_destructor`, `cleanup_match_pseudo_process`, ...).
///
/// The generated destructor is `#[inline(never)]` so that every crate refers to one symbol,
/// and it touches a static of its own so that identical-function merging cannot fold two
/// payload types into one address.
#[macro_export]
macro_rules! magic_payload {
    ($ty:ty => $name:ident, finalize = $finalize:path, data = $bytes:path) => {
        // SAFETY: the destructor below is defined once for this type and only finalizes it;
        // the byte view is borrowed from storage kept valid by this payload.
        unsafe impl $crate::MagicPayload for $ty {
            const DESTRUCTOR: $crate::MagicDestructor = {
                #[inline(never)]
                fn $name(mb: $crate::ZeroCountMagicBin) -> bool {
                    static MARKER: ::std::sync::atomic::AtomicU8 =
                        ::std::sync::atomic::AtomicU8::new(0);
                    ::std::hint::black_box(&MARKER);
                    mb.finalize_payload::<$ty>($finalize)
                }
                $name
            };

            fn external_data_bytes<'a>(
                &'a self,
                block: &'a $crate::MagicRef,
            ) -> Option<&'a [u8]> {
                $bytes(self, block)
            }
        }
    };
    ($ty:ty => $name:ident, data = $bytes:path) => {
        // SAFETY: the destructor below is defined once for this type and only drops it; the
        // byte view is borrowed from storage kept valid by this payload.
        unsafe impl $crate::MagicPayload for $ty {
            const DESTRUCTOR: $crate::MagicDestructor = {
                #[inline(never)]
                fn $name(mb: $crate::ZeroCountMagicBin) -> bool {
                    static MARKER: ::std::sync::atomic::AtomicU8 =
                        ::std::sync::atomic::AtomicU8::new(0);
                    ::std::hint::black_box(&MARKER);
                    mb.finalize_payload::<$ty>(|_, _| true)
                }
                $name
            };

            fn external_data_bytes<'a>(
                &'a self,
                block: &'a $crate::MagicRef,
            ) -> Option<&'a [u8]> {
                $bytes(self, block)
            }
        }
    };
    ($($ty:ty => $name:ident),+ $(,)?) => {$(
        // SAFETY: the destructor below is defined once for this type and only drops it.
        unsafe impl $crate::MagicPayload for $ty {
            const DESTRUCTOR: $crate::MagicDestructor = {
                #[inline(never)]
                fn $name(mb: $crate::ZeroCountMagicBin) -> bool {
                    static MARKER: ::std::sync::atomic::AtomicU8 =
                        ::std::sync::atomic::AtomicU8::new(0);
                    ::std::hint::black_box(&MARKER);
                    mb.finalize_payload::<$ty>(|_, _| true)
                }
                $name
            };
        }
    )+};
    ($ty:ty => $name:ident, $finalize:path) => {
        // SAFETY: the destructor below is defined once for this type and only finalizes it;
        unsafe impl $crate::MagicPayload for $ty {
            const DESTRUCTOR: $crate::MagicDestructor = {
                #[inline(never)]
                fn $name(mb: $crate::ZeroCountMagicBin) -> bool {
                    static MARKER: ::std::sync::atomic::AtomicU8 =
                        ::std::sync::atomic::AtomicU8::new(0);
                    ::std::hint::black_box(&MARKER);
                    mb.finalize_payload::<$ty>($finalize)
                }
                $name
            };
        }
    };
}

/// `ErtsMagicBinary` on 64-bit targets: the header of a magic binary block; the payload follows
/// it inline at [`MAGIC_BIN_DATA_OFFSET`] + `offsetof(Binary, orig_bytes)`.
// Port of erts/emulator/beam/erl_binary.h (struct binary_internals, struct magic_binary), OTP-29.1.1.
#[repr(C)]
pub struct MagicRef {
    /// `intern.flags`: `BIN_FLAG_MAGIC`.
    flags: usize,
    /// `intern.apparent_size`: the payload size given to `erts_create_magic_binary_x`.
    apparent_size: usize,
    /// `intern.refc`.
    refc: AtomicUsize,
    /// `orig_size`: what an owning heap charges to its virtual binary heap.
    orig_size: usize,
    /// `destructor`, run when `refc` reaches zero.
    destructor: MagicDestructor,
    /// `refn`.
    refn: [u32; 3],
    /// `alloc_type`: the `ErtsAlcType_t` the block was allocated with.
    alloc_type: u32,
}

/// `offsetof(ErtsMagicBinary, u.aligned.data)`: the first payload byte.
const MAGIC_BIN_HEADER_SIZE: usize = size_of::<MagicRef>();

// Offsets of `struct binary_internals` / `struct magic_binary` on 64-bit (erl_binary.h).
const _: () = {
    assert!(std::mem::offset_of!(MagicRef, flags) == 0);
    assert!(std::mem::offset_of!(MagicRef, apparent_size) == 8);
    assert!(std::mem::offset_of!(MagicRef, refc) == 16);
    assert!(std::mem::offset_of!(MagicRef, orig_size) == 24);
    assert!(std::mem::offset_of!(MagicRef, destructor) == 32);
    assert!(std::mem::offset_of!(MagicRef, refn) == 40);
    assert!(std::mem::offset_of!(MagicRef, alloc_type) == 52);
    assert!(MAGIC_BIN_HEADER_SIZE == 56);
    // ERTS_MAGIC_DATA_OFFSET = offsetof(ErtsMagicBinary, u.aligned.data) - offsetof(Binary, orig_bytes).
    assert!(MAGIC_BIN_HEADER_SIZE - 32 == MAGIC_BIN_DATA_OFFSET);
};

/// Alignment of an allocator payload (`ERTS_ALLOC_ALIGN_BYTES`): what a magic payload or its
/// trailing bytes can rely on.
const MAGIC_BIN_ALIGN: usize = 8;

/// Offset of the trailing bytes that follow a `T` payload, as `ERTS_MAGIC_BIN_DATA` plus
/// `sizeof(T)` rounded up to `align`.
const fn trailing_offset<T>(align: usize) -> usize {
    let end = data_offset::<T>() + size_of::<T>();
    (end + align - 1) & !(align - 1)
}

/// `ERTS_MAGIC_BIN_DATA`: offset of a `T` payload from the start of the block, which is the same
/// for every payload type (a payload needs no more alignment than the allocator gives).
const fn data_offset<T>() -> usize {
    const { assert!(align_of::<MagicRef>() <= MAGIC_BIN_ALIGN) };
    assert!(
        align_of::<T>() <= MAGIC_BIN_ALIGN,
        "magic payload alignment"
    );
    MAGIC_BIN_HEADER_SIZE
}

impl MagicRef {
    /// `mb->orig_size` of the magic binary.
    pub fn orig_size(&self) -> usize {
        self.orig_size
    }

    /// The reference identity used for term ordering and hashing.
    pub fn id(&self) -> u64 {
        refn_key(self.refn)
    }

    /// The three erts reference words stored in the magic binary.
    pub(crate) fn ref_numbers(&self) -> [u32; 3] {
        self.refn
    }

    /// `ERTS_MAGIC_BIN_DATA` read as a `T`, if the payload is a `T`.
    #[inline]
    // Port of erl_db.c (tid2tab: `ERTS_MAGIC_BIN_DESTRUCTOR(btid) != db_table_tid_destructor`).
    pub fn downcast_ref<T: MagicPayload>(&self) -> Option<&T> {
        if !std::ptr::fn_addr_eq(self.destructor, T::DESTRUCTOR) {
            return None;
        }
        // SAFETY: the block was created with a `T` payload at this offset, and the payload
        // lives as long as `self` is borrowed from a counted reference.
        Some(unsafe {
            &*std::ptr::from_ref(self)
                .cast::<u8>()
                .add(data_offset::<T>())
                .cast::<T>()
        })
    }

    /// Mutates the inline payload of a process-exclusive trap reference.
    #[inline]
    fn with_payload_mut<T: ExclusiveMagicPayload, R>(
        &self,
        visit: impl FnOnce(&mut T) -> R,
    ) -> Option<R> {
        if !std::ptr::fn_addr_eq(self.destructor, T::DESTRUCTOR) {
            return None;
        }
        // SAFETY: the exclusive payload marker guarantees that only its owning process can
        // access this payload and that the scheduler runs that process on one thread at a time.
        // The matching destructor also proves that the inline bytes contain a live `T`.
        let payload = unsafe {
            &mut *std::ptr::from_ref(self)
                .cast_mut()
                .cast::<u8>()
                .add(data_offset::<T>())
                .cast::<T>()
        };
        Some(visit(payload))
    }

    /// Mutably accesses this block's `T` payload while its destructor is running.
    #[inline]
    pub fn downcast_mut<T: MagicPayload>(&mut self) -> Option<&mut T> {
        if !std::ptr::fn_addr_eq(self.destructor, T::DESTRUCTOR) {
            return None;
        }
        // SAFETY: only the final destructor receives exclusive access to a live block.
        Some(unsafe {
            &mut *std::ptr::from_mut(self)
                .cast::<u8>()
                .add(data_offset::<T>())
                .cast::<T>()
        })
    }

    /// The trailing bytes after a `T` payload (`ErtsResource.data`), if the payload is a `T`.
    pub fn trailing_ptr<T: MagicPayload>(&self, trailing_align: usize) -> Option<*mut u8> {
        if !std::ptr::fn_addr_eq(self.destructor, T::DESTRUCTOR)
            || !trailing_align.is_power_of_two()
            || trailing_align > MAGIC_BIN_ALIGN
        {
            return None;
        }
        let offset = trailing_offset::<T>(trailing_align);
        if offset > MAGIC_BIN_HEADER_SIZE + self.apparent_size {
            return None;
        }
        // SAFETY: the block was created with trailing bytes at this offset; writes through
        // the pointer are the C owner's business, as with `ERTS_MAGIC_BIN_UNALIGNED_DATA`.
        Some(unsafe { std::ptr::from_ref(self).cast::<u8>().cast_mut().add(offset) })
    }

    /// Current `intern.refc`, for `erts_debug` introspection.
    pub fn refc(&self) -> usize {
        self.refc.load(Ordering::Relaxed)
    }
}

/// The zero-count `Binary *` passed to a magic destructor, with disposal authority.
// Port of erts/emulator/beam/erl_binary.h (erts_bin_free), OTP-29.1.1.
pub struct ZeroCountMagicBin(NonNull<MagicRef>);

// SAFETY: the last release delegates disposal once. A destructor may transfer it to an aux
// thread. Monitor targets can read the existing header until they acknowledge their counts.
unsafe impl Send for ZeroCountMagicBin {}

impl ZeroCountMagicBin {
    /// The header remains allocated while this destructor has disposal authority.
    pub fn header(&self) -> &MagicRef {
        // SAFETY: the last release or target acknowledgment transferred disposal to us.
        unsafe { self.0.as_ref() }
    }

    /// Runs the ordinary magic payload finalizer while no external reader owns the payload.
    #[doc(hidden)]
    pub fn finalize_payload<T: MagicPayload>(
        self,
        finalize: impl FnOnce(&MagicRef, &mut T) -> bool,
    ) -> bool {
        let header = self.header();
        if !std::ptr::fn_addr_eq(header.destructor, T::DESTRUCTOR) {
            return false;
        }
        // SAFETY: the named destructor proves the payload type and uses this method only
        // for an exclusive payload. The independently addressable header remains shared.
        unsafe {
            let payload = &mut *self
                .0
                .as_ptr()
                .cast::<u8>()
                .add(data_offset::<T>())
                .cast::<T>();
            if !finalize(header, payload) {
                return false;
            }
            std::ptr::drop_in_place(payload);
        }
        true
    }

    /// Complete `erts_magic_binary_free` after a deferred destructor has run.
    ///
    /// # Safety
    /// Every external payload reader must have relinquished access. The matching type `T`
    /// must still be initialized and its user destructor must already have run.
    pub unsafe fn free<T: MagicPayload>(self) {
        let block = self.0;
        assert!(self.finalize_payload::<T>(|_, _| true));
        // SAFETY: the payload is dropped and this was the unique disposal authority.
        unsafe { MagicBin::magic_binary_free(block) };
    }
}

/// A counted reference to a magic binary: `Binary *` with one `intern.refc` held.
pub struct MagicBin(usize);

static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl MagicBin {
    fn block(&self) -> NonNull<MagicRef> {
        NonNull::new(self.0 as *mut MagicRef).expect("magic binary block")
    }

    /// A magic binary whose `orig_size` is the payload size, with fresh reference numbers.
    pub fn new<T: MagicPayload>(payload: T) -> Self {
        Self::with_orig_size(payload, size_of::<T>())
    }

    /// A magic binary whose `mb->orig_size` is `orig_size` bytes, for payloads that stand in
    /// for a fixed erts structure.
    pub fn with_orig_size<T: MagicPayload>(payload: T, orig_size: usize) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        Self::create(payload, orig_size, refn_for_key(id))
    }

    /// `erts_create_magic_binary_x` with the reference words returned by its scheduler
    /// (`erts_make_magic_ref_in_array`).
    pub fn with_orig_size_and_refn<T: MagicPayload>(
        payload: T,
        orig_size: usize,
        mut refn: [u32; 3],
    ) -> Self {
        refn[1] |= 1 << 17;
        Self::create(payload, orig_size, refn)
    }

    /// `erts_create_magic_binary(payload_size, ...)`: `orig_size` includes the data offset.
    pub fn with_erts_payload_size<T: MagicPayload>(payload: T, payload_size: usize) -> Self {
        Self::with_orig_size(payload, MAGIC_BIN_DATA_OFFSET + payload_size)
    }

    /// `erts_create_magic_binary` with reference numbers already assigned by its scheduler.
    pub fn with_erts_payload_size_and_refn<T: MagicPayload>(
        payload: T,
        payload_size: usize,
        refn: [u32; 3],
    ) -> Self {
        Self::with_orig_size_and_refn(payload, MAGIC_BIN_DATA_OFFSET + payload_size, refn)
    }

    /// `erts_create_magic_indirection`: a magic binary containing one word in fix_alloc.
    // Port of erts/emulator/beam/erl_binary.h (erts_create_magic_indirection), OTP-29.1.1.
    pub fn create_magic_indirection<T: MagicPayload>(payload: T, refn: Option<[u32; 3]>) -> Self {
        const {
            assert!(size_of::<T>() == size_of::<usize>());
            assert!(align_of::<T>() <= align_of::<usize>());
            assert!(trailing_offset::<T>(1) == MAGIC_INDIRECTION_SIZE);
        }
        let mut refn =
            refn.unwrap_or_else(|| refn_for_key(NEXT_ID.fetch_add(1, Ordering::Relaxed)));
        refn[1] |= 1 << 17;
        // On 64-bit targets u.unaligned.data and u.aligned.data have the same offset.
        Self::create_x(
            ErtsAlcType::MINDIRECTION,
            payload,
            0,
            1,
            MAGIC_BIN_DATA_OFFSET + size_of::<T>(),
            refn,
        )
    }

    // Port of erts/emulator/beam/erl_binary.h (erts_create_magic_binary_x), OTP-29.1.1: one
    // allocation, header then aligned payload; the creator holds the first count.
    fn create<T: MagicPayload>(payload: T, orig_size: usize, refn: [u32; 3]) -> Self {
        Self::create_x(ErtsAlcType::BINARY, payload, 0, 1, orig_size, refn)
    }

    /// `erts_create_magic_binary_x(size, ...)` for a payload followed by `trailing` zeroed bytes
    /// aligned to `trailing_align` (an `ErtsResource` head and its user data).
    pub fn with_trailing_and_refn<T: MagicPayload>(
        payload: T,
        trailing: usize,
        trailing_align: usize,
        orig_size: usize,
        mut refn: [u32; 3],
    ) -> Self {
        refn[1] |= 1 << 17;
        Self::create_x(
            ErtsAlcType::BINARY,
            payload,
            trailing,
            trailing_align,
            orig_size,
            refn,
        )
    }

    /// Mutates an inline payload that is confined to this process's trap continuation.
    ///
    /// `None` means the magic binary does not contain `T`. Only payload types implementing
    /// [`ExclusiveMagicPayload`] can use this API; shared magic payloads remain immutable here.
    pub fn with_payload_mut<T: ExclusiveMagicPayload, R>(
        &self,
        visit: impl FnOnce(&mut T) -> R,
    ) -> Option<R> {
        let block: &MagicRef = self;
        block.with_payload_mut(visit)
    }

    /// The pointer for a byte span inside the payload's retained data, preserving its provenance.
    pub(crate) fn validated_data_pointer<T: MagicPayload>(
        &self,
        data: *const u8,
        len: usize,
    ) -> Option<*const u8> {
        if len == 0 {
            return self
                .downcast_ref::<T>()
                .map(|_| std::ptr::NonNull::<u8>::dangling().as_ptr().cast_const());
        }
        if data.is_null() {
            return None;
        }
        let payload = self.downcast_ref::<T>()?;
        let bytes = payload.external_data_bytes(self)?;
        let end = (data as usize).checked_add(len)?;
        let start = bytes.as_ptr() as usize;
        let bytes_end = start.checked_add(bytes.len())?;
        let address = data as usize;
        if address < start || end > bytes_end {
            return None;
        }
        Some(bytes.as_ptr().wrapping_add(address - start))
    }

    /// Retain bytes managed by a resource binary's destructor.
    ///
    /// # Safety
    /// For non-empty spans, `data..data + len` must stay readable and unchanged until this
    /// resource payload is dropped. This is the `enif_make_resource_binary` contract.
    // Port of erts/emulator/beam/erl_nif.c:3206 (`enif_make_resource_binary`), OTP-29.1.1.
    pub unsafe fn external_data<T: MagicPayload>(
        self,
        data: *const u8,
        len: usize,
    ) -> Option<MagicBinaryData<T>> {
        self.downcast_ref::<T>()?;
        let data = if len == 0 {
            std::ptr::NonNull::<u8>::dangling().as_ptr()
        } else {
            if data.is_null() || (data as usize).checked_add(len).is_none() {
                return None;
            }
            data.cast_mut()
        };
        Some(MagicBinaryData {
            data: data as usize,
            len,
            owner: self,
            _payload: std::marker::PhantomData,
        })
    }

    // Port of erts/emulator/beam/erl_binary.h (erts_create_magic_binary_x), OTP-29.1.1: the
    // block comes from `erts_alloc_fnf(alloc_type)` and starts at count zero; the first
    // count is the `erts_refc_inc` of the caller that makes the reference (`erts_mk_magic_ref`,
    // `enif_alloc_resource`).
    fn create_x<T: MagicPayload>(
        alloc_type: ErtsAlcType,
        payload: T,
        trailing: usize,
        trailing_align: usize,
        orig_size: usize,
        refn: [u32; 3],
    ) -> Self {
        const { assert!(align_of::<T>() <= MAGIC_BIN_ALIGN) };
        assert!(
            trailing_align.is_power_of_two() && trailing_align <= MAGIC_BIN_ALIGN,
            "magic binary trailing alignment"
        );
        let tail = trailing_offset::<T>(trailing_align);
        let size = tail.checked_add(trailing).expect("magic binary layout");
        let Ok(raw) = erts_alloc_fnf(alloc_type, size) else {
            erts_alloc_enomem(alloc_type, size)
        };
        let block = raw.cast::<MagicRef>();
        // SAFETY: `raw` is a live allocator block of `size` bytes, 8-byte aligned, which covers
        // the header, the `T` payload and the trailing bytes; nothing else can see it yet.
        unsafe {
            block.write(MagicRef {
                flags: BIN_FLAG_MAGIC as usize,
                apparent_size: size - MAGIC_BIN_HEADER_SIZE,
                refc: AtomicUsize::new(0),
                orig_size,
                destructor: T::DESTRUCTOR,
                refn,
                alloc_type: alloc_type.number(),
            });
            raw.as_ptr()
                .add(data_offset::<T>())
                .cast::<T>()
                .write(payload);
            raw.as_ptr().add(tail).write_bytes(0, size - tail);
            block.as_ref().refc.fetch_add(1, Ordering::Relaxed);
        }
        Self(block.as_ptr() as usize)
    }

    /// Adopts the count owned by the NIF C pointer at `data`.
    ///
    /// # Safety
    /// `data` must be the trailing data of a live `T` magic block, and its C owner must hold
    /// one reference count for the duration of this call.
    // Port of erts/emulator/beam/erl_binary.h (ERTS_MAGIC_BIN_FROM_UNALIGNED_DATA), OTP-29.1.1.
    pub unsafe fn from_trailing_data<T: MagicPayload>(
        data: *mut u8,
        trailing_align: usize,
    ) -> Option<Self> {
        // SAFETY: the caller's live trailing-data pointer identifies this allocation, and its
        // count keeps the recovered header allocated for the destructor identity check.
        unsafe {
            let raw = data.sub(trailing_offset::<T>(trailing_align));
            let block = NonNull::new(raw.cast::<MagicRef>()).expect("magic binary data");
            std::ptr::fn_addr_eq(block.as_ref().destructor, T::DESTRUCTOR)
                .then_some(Self(block.as_ptr() as usize))
        }
    }

    /// Gives a monitor token access to a payload whose owner has already acquired the
    /// corresponding external monitor count.
    ///
    /// # Safety
    /// The caller must hold one resource-monitor count for this exact block until the returned
    /// token is dropped.
    // Port of erts/emulator/beam/erl_nif.c (enif_monitor_process), OTP-29.1.1.
    pub unsafe fn monitor_ref<T: MagicPayload>(&self) -> Option<MagicMonitor> {
        self.downcast_ref::<T>()?;
        Some(MagicMonitor(self.0))
    }

    /// Transfers this count to the NIF C owner and returns its trailing data pointer.
    ///
    /// # Safety
    /// The returned pointer must only be used according to the `enif_*_resource` contract.
    // Port of erts/emulator/beam/erl_nif.c (enif_alloc_resource, enif_keep_resource), OTP-29.1.1.
    pub unsafe fn into_trailing_data<T: MagicPayload>(
        this: Self,
        trailing_align: usize,
    ) -> Option<*mut u8> {
        this.downcast_ref::<T>()?;
        let data = this.trailing_ptr::<T>(trailing_align)?;
        std::mem::forget(this);
        Some(data)
    }

    /// `erts_bin_free`: run the destructor of a block whose count reached zero and free it
    /// unless the destructor returned zero to defer deallocation.
    ///
    /// # Safety
    /// `block`'s count is zero, and the caller is the one entitled to free it (the destructor
    /// handed the deallocation to it).
    unsafe fn bin_free(block: NonNull<MagicRef>) {
        // SAFETY: the matching destructor is stored in the live block and this call owns
        // disposal. Its return value says whether it retained that authority.
        unsafe {
            let destructor = block.as_ref().destructor;
            if destructor(ZeroCountMagicBin(block)) {
                Self::magic_binary_free(block);
            }
        }
    }

    /// `erts_magic_binary_free`: remove the block's reference numbers from the magic ref table
    /// and free it with its allocation type. The payload must already have been dropped by the
    /// destructor.
    ///
    /// # Safety
    /// The count is zero, the payload is dropped, and no other code frees this block.
    unsafe fn magic_binary_free(block: NonNull<MagicRef>) {
        // SAFETY: by contract the header memory is still allocated.
        let header = unsafe { block.as_ref() };
        magic_ref_remove_bin(header.id());
        let alloc_type =
            ErtsAlcType::from_number(header.alloc_type).expect("magic binary allocation type");
        // The block came from `erts_alloc_fnf(alloc_type)` in `create_x` and, by contract,
        // nothing else frees it or reads it after this call.
        erts_free(alloc_type, block.cast());
    }

    /// Whether two references name the same magic binary.
    pub fn ptr_eq(a: &Self, b: &Self) -> bool {
        a.0 == b.0
    }

    /// The block address, the pointer word of an `ErtsMRefThing`.
    pub fn as_ptr(this: &Self) -> *const MagicRef {
        this.0 as *const MagicRef
    }

    /// Take back a counted `Binary *` held as later-op `data` (`erts_bin_release` on drop).
    ///
    /// # Safety
    /// `ptr` is a live magic binary block that already holds one `intern.refc` for this owner.
    pub unsafe fn from_raw_held(ptr: *const MagicRef) -> Self {
        debug_assert!(!ptr.is_null());
        Self(ptr as usize)
    }

    /// Give up this count to a raw pointer word (an `ErtsMRefThing` taking over the count).
    pub(crate) fn into_raw(this: Self) -> *const MagicRef {
        let ptr = this.0 as *const MagicRef;
        std::mem::forget(this);
        ptr
    }

    /// The owner behind a magic reference thing's pointer word. With `clone` the thing keeps
    /// its counted reference and the result is a new one; without it the thing's own count
    /// moves to the result (an `erts_bin_release` when the result is dropped).
    // Port of erts/emulator/beam/erl_bif_unique.h (ErtsMRefThing `mb`), OTP-29.1.1.
    pub(crate) fn thing_owner(word: u64, clone: bool) -> Self {
        let block = NonNull::new(word as *mut MagicRef).expect("magic thing pointer");
        if clone {
            // SAFETY: the pointer word of a live magic reference thing holds a count.
            unsafe { block.as_ref() }
                .refc
                .fetch_add(1, Ordering::Relaxed);
        }
        Self(block.as_ptr() as usize)
    }

    // Port of erts/emulator/beam/erl_binary.h (erts_bin_free for BIN_FLAG_MAGIC,
    // erts_magic_binary_free), OTP-29.1.1.
    #[cold]
    fn free(block: NonNull<MagicRef>) {
        // SAFETY: refc reached zero in `drop`, so this release is the one that frees.
        unsafe { Self::bin_free(block) }
    }
}

/// An owner-carrying byte span whose lifetime is guaranteed by a magic payload destructor.
///
/// Values can only be created by [`MagicBin::external_data`] after its caller upholds that
/// method's resource binary contract.
pub struct MagicBinaryData<T: MagicPayload> {
    data: usize,
    len: usize,
    owner: MagicBin,
    _payload: std::marker::PhantomData<T>,
}

impl<T: MagicPayload> MagicBinaryData<T> {
    pub(crate) fn into_parts(self) -> (usize, usize, MagicBin) {
        (self.data, self.len, self.owner)
    }
}

impl std::ops::Deref for MagicBin {
    type Target = MagicRef;
    #[inline]
    fn deref(&self) -> &MagicRef {
        // SAFETY: a counted reference keeps the block and its payload live.
        unsafe { self.block().as_ref() }
    }
}

impl Clone for MagicBin {
    /// `erts_refc_inc(&mb->intern.refc, 1)`.
    #[inline]
    fn clone(&self) -> Self {
        self.refc.fetch_add(1, Ordering::Relaxed);
        Self(self.0)
    }
}

impl Drop for MagicBin {
    /// `erts_bin_release`.
    #[inline]
    fn drop(&mut self) {
        // `erts_refc_dectest` is a full barrier, so the freeing release sees every earlier use.
        if self.refc.fetch_sub(1, Ordering::AcqRel) != 1 {
            return;
        }
        Self::free(self.block());
    }
}

impl std::fmt::Debug for MagicBin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MagicBin({})", self.id())
    }
}

/// A non-owning resource monitor handle (`ErtsResourceMonitors.resource`). Its external monitor
/// count, rather than `refc`, keeps the payload live: while a monitor is outstanding the
/// resource destructor defers `erts_bin_free`, so the block stays allocated until
/// [`MagicMonitor::finish_dead`] hands the free back.
pub struct MagicMonitor(usize);

impl MagicMonitor {
    fn block(&self) -> NonNull<MagicRef> {
        NonNull::new(self.0 as *mut MagicRef).expect("magic monitor block")
    }
}

impl MagicMonitor {
    /// The resource payload protected by this monitor count, if it has the requested type.
    pub fn downcast_ref<T: MagicPayload>(&self) -> Option<&T> {
        // SAFETY: this token's external monitor count keeps the block allocated.
        unsafe { self.block().as_ref() }.downcast_ref::<T>()
    }

    /// `erts_refc_inc_unless(&bin->intern.refc, 0, 0)` while a monitor count keeps the header.
    pub fn retain_unless_dead(&self) -> Option<MagicBin> {
        // SAFETY: the monitor count keeps the header allocated until after the atomic attempt.
        unsafe { retain_unless_dead(self.block()) }
    }

    /// The address of the magic binary block held by this monitor token.
    #[doc(hidden)]
    pub fn block_address(&self) -> usize {
        self.0
    }

    /// Runs `erts_bin_free` after the final external monitor count is released.
    ///
    /// # Safety
    /// The magic binary count is zero, and the caller has released the last monitor count for
    /// this block after its destructor entered the deferred state. The token and every copy of
    /// the block address are dead afterwards: the free may already have run.
    // Port of erts/emulator/beam/erl_binary.h (erts_bin_free), OTP-29.1.1.
    pub unsafe fn finish_dead(&self) {
        // SAFETY: forwarded caller contract.
        unsafe { MagicBin::bin_free(self.block()) };
    }
}

/// A `Binary *` kept in a structure without a count of its own, while another owner of that
/// structure holds one (`DbTableCommon.btid`: the table's count, released by `free_dbtable`).
// Port of erts/emulator/beam/erl_db_util.h (DbTableCommon.btid), OTP-29.1.1.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MagicBinPtr(usize);

impl MagicBinPtr {
    /// `erts_refc_inc(&btid->intern.refc, 1)`: a counted reference to the same block.
    ///
    /// # Safety
    /// The count that the structure's owner holds for this pointer must still be held.
    pub unsafe fn retain(self) -> MagicBin {
        // SAFETY: the caller's count keeps the block allocated and its count above zero.
        unsafe { &*(self.0 as *const MagicRef) }
            .refc
            .fetch_add(1, Ordering::Relaxed);
        MagicBin(self.0)
    }

    /// Whether `bin` is the block this pointer names.
    pub fn is(self, bin: &MagicBin) -> bool {
        self.0 == bin.0
    }
}

impl MagicBin {
    /// This block's address, to be stored where another owner holds the count.
    pub fn uncounted(this: &Self) -> MagicBinPtr {
        MagicBinPtr(this.0)
    }
}

/// `erts_refc_inc_unless(&mb->intern.refc, 0, 0)`: a new count unless the binary is dead.
///
/// # Safety
/// The block memory must stay valid for the call.
unsafe fn retain_unless_dead(block: NonNull<MagicRef>) -> Option<MagicBin> {
    // SAFETY: by contract the header memory is valid.
    let refc = unsafe { &block.as_ref().refc };
    let mut current = refc.load(Ordering::Relaxed);
    loop {
        if current == 0 {
            return None;
        }
        match refc.compare_exchange_weak(current, current + 1, Ordering::Acquire, Ordering::Relaxed)
        {
            Ok(_) => return Some(MagicBin(block.as_ptr() as usize)),
            Err(seen) => current = seen,
        }
    }
}

/// Borrow the magic binary of a live magic reference thing's pointer word.
pub(crate) fn thing_block<'a>(word: u64) -> &'a MagicRef {
    // SAFETY: callers pass the pointer word of a live magic reference thing, which holds a
    // count for the duration of the borrow.
    unsafe { &*(word as *const MagicRef) }
}

impl crate::Term {
    /// Retain the magic binary referenced by this live magic reference thing.
    // Port of erts/emulator/beam/erl_bif_unique.c (`erts_magic_ref2bin`), OTP-29.1.1.
    pub fn magic_bin(self) -> Option<MagicBin> {
        let word = self.magic_word()?;
        let block = NonNull::new(word as *mut MagicRef)?;
        // SAFETY: the live reference thing retains this block for the duration of the call.
        unsafe { retain_unless_dead(block) }
    }

    /// Mutates the inline payload of a process-local trap reference.
    ///
    /// `None` means the term is not a magic reference or its payload is not `T`. The caller
    /// must be executing the owning process's continuation; shared magic payloads do not
    /// implement [`ExclusiveMagicPayload`].
    // Port of erts/emulator/beam/erl_binary.h (`ERTS_MAGIC_BIN_DATA`), OTP-29.1.1.
    pub fn with_magic_payload_mut<T: ExclusiveMagicPayload, R>(
        self,
        visit: impl FnOnce(&mut T) -> R,
    ) -> Option<R> {
        let magic = thing_block(self.magic_word()?);
        magic.with_payload_mut(visit)
    }
}

// Port of erts/emulator/beam/erl_bif_unique.c (magic_ref_table), OTP-29.1.1: reference
// numbers to the magic binary, sharded like erts' per-scheduler tables. Creating a magic
// reference never touches it. It is filled only when the numbers leave the term
// (`term_to_binary`, `ref_to_list`), so that decoding or `list_to_ref` on this node finds the
// binary again, and the entry goes away when the binary is freed.
const TABLE_SHARDS: usize = 64;

struct Entry(usize);

type Shard = RwLock<HashMap<u64, Entry>>;

fn magic_ref_table(id: u64) -> &'static Shard {
    static TABLE: OnceLock<Vec<Shard>> = OnceLock::new();
    &TABLE.get_or_init(|| (0..TABLE_SHARDS).map(|_| RwLock::default()).collect())
        [(id as usize) % TABLE_SHARDS]
}

impl MagicBin {
    /// `erts_magic_ref_save_bin`: make the reference numbers resolvable on this node.
    pub fn save_in_table(&self) {
        let id = self.id();
        let shard = magic_ref_table(id);
        if shard
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&id)
        {
            return;
        }
        shard
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(id)
            .or_insert(Entry(self.0));
    }

    /// `erts_magic_ref_lookup_bin`: the live magic binary saved under this identity.
    pub fn lookup_saved(id: u64) -> Option<Self> {
        let shard = magic_ref_table(id)
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: an entry is removed under the write lock before its block is freed, so the
        // block is valid while the read lock is held.
        shard.get(&id).and_then(|entry| {
            let block = NonNull::new(entry.0 as *mut MagicRef).expect("magic table block");
            // SAFETY: an entry is removed under the write lock before its block is freed.
            unsafe { retain_unless_dead(block) }
        })
    }

    /// The live magic binary addressed by its local reference numbers.
    pub fn lookup_saved_numbers(refn: [u32; 3]) -> Option<Self> {
        Self::lookup_saved(refn_key(refn))
    }
}

/// `erts_magic_ref_remove_bin`: a read-locked lookup first, the write lock only for a saved entry.
fn magic_ref_remove_bin(id: u64) {
    let shard = magic_ref_table(id);
    if !shard
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains_key(&id)
    {
        return;
    }
    shard
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&id);
}

// Port of erl_bif_unique.h (erts_get_ref_numbers_value/erts_set_ref_numbers), OTP-29.1.1.
fn refn_key(refn: [u32; 3]) -> u64 {
    (u64::from(refn[1] & 0xffff) << 48)
        | (u64::from(refn[2]) << 32)
        | u64::from(refn[1] & 0xfffc_0000)
        | u64::from(refn[0] & 0x3ffff)
}

fn refn_for_key(id: u64) -> [u32; 3] {
    let value = id & 0x0000_ffff_ffff_ffff;
    let thr_id = (id >> 48) as u32;
    [
        value as u32 & 0x3ffff,
        (value as u32 & 0xfffc_0000) | thr_id | (1 << 17),
        (value >> 32) as u32,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    struct Counted(Arc<AtomicUsize>, u32);
    impl Drop for Counted {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    crate::magic_payload!(Counted => destroy_counted_layout_test);

    fn words(block: &MagicRef) -> [u64; 7] {
        // SAFETY: a live magic block has its 56-byte header at its address.
        unsafe { std::ptr::from_ref(block).cast::<[u64; 7]>().read() }
    }

    /// `ErtsMagicBinary` words (erl_binary.h), and the payload at `ERTS_MAGIC_BIN_DATA`.
    #[test]
    fn header_words_follow_erts_magic_binary() {
        let drops = Arc::new(AtomicUsize::new(0));
        let bin = MagicBin::with_erts_payload_size_and_refn(
            Counted(drops.clone(), 0x5a5a),
            size_of::<Counted>(),
            [1, 2, 3],
        );
        let block: &MagicRef = &bin;
        assert_eq!(std::ptr::from_ref(block) as usize % 8, 0);
        let w = words(block);
        assert_eq!(w[0], BIN_FLAG_MAGIC);
        assert_eq!(w[1], size_of::<Counted>() as u64);
        assert_eq!(w[2], 1, "the creator's reference is the first count");
        assert_eq!(w[3], (MAGIC_BIN_DATA_OFFSET + size_of::<Counted>()) as u64);
        assert_eq!(w[4], destroy_counted_fn_address());
        assert_eq!(w[5] as u32, 1);
        assert_eq!(w[5] >> 32, (2u64 | 1u64 << 17));
        assert_eq!(w[6] as u32, 3);
        assert_eq!(w[6] >> 32, u64::from(ErtsAlcType::BINARY.number()));
        let payload = block.downcast_ref::<Counted>().unwrap();
        assert_eq!(
            std::ptr::from_ref(payload) as usize - std::ptr::from_ref(block) as usize,
            56
        );
        assert_eq!(payload.1, 0x5a5a);
    }

    fn destroy_counted_fn_address() -> u64 {
        <Counted as MagicPayload>::DESTRUCTOR as usize as u64
    }

    /// The destructor runs once, at the last release, and the block is gone with it.
    #[test]
    fn destructor_runs_once_at_the_last_release() {
        let drops = Arc::new(AtomicUsize::new(0));
        let bin = MagicBin::new(Counted(drops.clone(), 0));
        let copy = bin.clone();
        assert_eq!(bin.refc(), 2);
        drop(bin);
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        assert_eq!(copy.refc(), 1);
        drop(copy);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    /// `ERTS_MAGIC_BIN_UNALIGNED_DATA` of an `ErtsResource`-sized head: user data at a fixed
    /// offset after the payload, which stays inside the allocation.
    #[test]
    fn trailing_data_follows_the_payload_at_a_fixed_offset() {
        let drops = Arc::new(AtomicUsize::new(0));
        let bin = MagicBin::with_trailing_and_refn(Counted(drops, 0), 24, 8, 0, [0; 3]);
        let base = std::ptr::from_ref::<MagicRef>(&bin) as usize;
        let data = bin.trailing_ptr::<Counted>(8).unwrap() as usize;
        assert_eq!(data - base, 56 + size_of::<Counted>().next_multiple_of(8));
        assert!(bin.trailing_ptr::<Counted>(16).is_none());
        // SAFETY: the trailing bytes were allocated zeroed and nothing else reads them.
        assert_eq!(unsafe { *(data as *const u8).add(23) }, 0);
    }
}
