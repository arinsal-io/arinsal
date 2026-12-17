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
};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};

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
/// [`crate::magic_payload!`] defines a distinct non-inlined destructor per type.
pub unsafe trait MagicPayload: Send + Sync + Sized + 'static {
    /// `ERTS_MAGIC_BIN_DESTRUCTOR` of binaries holding a `Self`.
    const DESTRUCTOR: MagicDestructor;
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
        // SAFETY: the destructor below is defined once for this type and only finalizes it.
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
        // SAFETY: the live magic binary stays rooted for the returned borrow.
        let payload = unsafe { Self::data_ptr::<T>(NonNull::from(self))? };
        // SAFETY: the destructor check identified T and the binary is borrowed for its lifetime.
        Some(unsafe { payload.as_ref() })
    }

    /// `ERTS_MAGIC_BIN_DATA` after checking `ERTS_MAGIC_BIN_DESTRUCTOR`.
    ///
    /// # Safety
    /// `bin` must point to a live magic binary for the call and any use of the result.
    // Port of erts/emulator/beam/erl_binary.h (ERTS_MAGIC_BIN_DATA), OTP-29.1.1.
    #[inline]
    pub unsafe fn data_ptr<T: MagicPayload>(bin: NonNull<Self>) -> Option<NonNull<T>> {
        // SAFETY: the caller keeps the binary header live.
        let destructor = unsafe { bin.as_ref() }.destructor;
        if !std::ptr::fn_addr_eq(destructor, T::DESTRUCTOR) {
            return None;
        }
        // SAFETY: the matching destructor identifies the aligned T payload in this block.
        Some(unsafe { bin.byte_add(data_offset::<T>()) }.cast())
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
        let payload = std::ptr::from_ref(self)
            .cast_mut()
            .cast::<u8>()
            .wrapping_add(data_offset::<T>())
            .cast::<T>();
        // SAFETY: the matching destructor identifies T, and only its owner process accesses it.
        let payload = unsafe { &mut *payload };
        Some(visit(payload))
    }

    /// Mutably accesses this block's `T` payload while its destructor is running.
    #[inline]
    pub fn downcast_mut<T: MagicPayload>(&mut self) -> Option<&mut T> {
        if !std::ptr::fn_addr_eq(self.destructor, T::DESTRUCTOR) {
            return None;
        }
        let payload = std::ptr::from_mut(self)
            .cast::<u8>()
            .wrapping_add(data_offset::<T>())
            .cast::<T>();
        // SAFETY: only the final destructor receives exclusive access to this live T payload.
        Some(unsafe { &mut *payload })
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

    /// `erts_refc_read(&bin->intern.refc, min)` as signed `erts_aint_t`.
    // Port of erts/emulator/beam/erl_node_tables.c (de_refc_read), OTP-29.1.1.
    pub fn signed_refc(&self) -> isize {
        self.refc.load(Ordering::Acquire) as isize
    }

    /// `erts_refc_inctest(&bin->intern.refc, min)` as signed `erts_aint_t`.
    // Port of erts/emulator/beam/erl_node_tables.c (de_refc_inc_read), OTP-29.1.1.
    pub fn inc_refc_read(&self) -> isize {
        self.refc.fetch_add(1, Ordering::AcqRel).wrapping_add(1) as isize
    }

    /// `erts_refc_inc(&bin->intern.refc, min)`.
    // Port of erts/emulator/beam/erl_node_tables.c (de_refc_inc), OTP-29.1.1.
    pub fn inc_refc(&self) {
        self.refc.fetch_add(1, Ordering::AcqRel);
    }

    /// `erts_refc_inc_if(&bin->intern.refc, 0, 0)` renews a pending table deletion.
    // Port of erts/emulator/beam/sys.h (erts_refc_inc_if), OTP-29.1.1.
    pub fn inc_refc_if_zero(&self) {
        if self.refc.load(Ordering::Relaxed) == 0 {
            // A racing lookup or retain can already have renewed it.
            let _renewed = self
                .refc
                .compare_exchange(0, 1, Ordering::Relaxed, Ordering::Relaxed);
        }
    }

    /// `erts_refc_dectest(&bin->intern.refc, min)` as signed `erts_aint_t`, without freeing.
    // Port of erts/emulator/beam/erl_node_tables.c (de_refc_dec_read), OTP-29.1.1.
    pub fn dec_refc_read(&self) -> isize {
        self.refc.fetch_sub(1, Ordering::AcqRel).wrapping_sub(1) as isize
    }
}

/// The zero-count `Binary *` passed to a magic destructor, with disposal authority.
// Port of erts/emulator/beam/erl_binary.h (erts_bin_free), OTP-29.1.1.
#[repr(transparent)]
pub struct ZeroCountMagicBin(NonNull<MagicRef>);

// `erts_bin_free` (arinsal_alloc::raw) calls the stored destructor as a
// `fn(NonNull<u64>) -> bool`: `ZeroCountMagicBin` is a transparent `NonNull`, so the two
// function types are ABI-compatible.
const _: () =
    assert!(size_of::<MagicDestructor>() == size_of::<arinsal_alloc::raw::MagicDestructorFn>());

// SAFETY: the last release delegates disposal once. A destructor may transfer it to an aux
// thread. Monitor targets can read the existing header until they acknowledge their counts.
unsafe impl Send for ZeroCountMagicBin {}

impl ZeroCountMagicBin {
    /// Allocate a magic binary before its first reference is made.
    // Port of erts/emulator/beam/erl_binary.h (erts_create_magic_binary_x), OTP-29.1.1.
    pub fn create<T: MagicPayload>(payload: T, trailing: usize) -> (Self, NonNull<T>) {
        let (mut block, data) = MagicBin::create_x_block(
            ErtsAlcType::BINARY,
            payload,
            trailing,
            1,
            MAGIC_BIN_DATA_OFFSET + size_of::<T>() + trailing,
            [0; 3],
            false,
            0,
        );
        // SAFETY: this new binary has not been published and the creator owns its header.
        arinsal_erts_process::unique::erts_make_magic_ref_in_array(unsafe {
            &mut block.as_mut().refn
        });
        (Self(block), data)
    }

    /// Take the first count for the heap's magic reference.
    // Port of erts/emulator/beam/erl_bif_unique.h (erts_mk_magic_ref_get_refc), OTP-29.1.1.
    pub fn into_ref(self) -> MagicBin {
        self.header().refc.fetch_add(1, Ordering::Relaxed);
        MagicBin(self.0.as_ptr() as usize)
    }

    /// Dispose of a magic binary whose first reference was never made.
    // Port of erts/emulator/beam/erl_binary.h (erts_bin_free), OTP-29.1.1.
    pub fn bin_free(self) {
        // SAFETY: this token owns disposal of the zero-count magic binary.
        unsafe { MagicBin::bin_free(self.0) };
    }

    /// Transfer the destructor's disposal authority as the opaque `Binary *`.
    pub fn into_raw(self) -> NonNull<MagicRef> {
        self.0
    }

    /// Take disposal authority previously passed through `into_raw`.
    ///
    /// # Safety
    /// The pointer must be live and this caller must own the single pending destructor call.
    pub unsafe fn from_raw(ptr: NonNull<MagicRef>) -> Self {
        Self(ptr)
    }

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
        let payload = self
            .0
            .as_ptr()
            .cast::<u8>()
            .wrapping_add(data_offset::<T>())
            .cast::<T>();
        // SAFETY: the named destructor proves the payload type and has exclusive access.
        if !finalize(header, unsafe { &mut *payload }) {
            return false;
        }
        // SAFETY: finalization completed and this destructor still owns the live payload.
        unsafe { payload.drop_in_place() };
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
            false,
        )
    }

    // Port of erts/emulator/beam/erl_binary.h (erts_create_magic_binary_x), OTP-29.1.1: one
    // allocation, header then aligned payload; the creator holds the first count.
    fn create<T: MagicPayload>(payload: T, orig_size: usize, refn: [u32; 3]) -> Self {
        Self::create_x(ErtsAlcType::BINARY, payload, 0, 1, orig_size, refn, false)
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
            true,
        )
    }

    /// `erts_create_magic_binary(size, ...)` with trailing data initialized by its owner.
    // Port of erts/emulator/beam/erl_binary.h (erts_create_magic_binary_x), OTP-29.1.1.
    pub fn with_uninit_trailing_and_refn<T: MagicPayload>(
        payload: T,
        trailing: usize,
        trailing_align: usize,
        orig_size: usize,
        refn: [u32; 3],
    ) -> Self {
        Self::with_uninit_trailing_x_and_refn(
            ErtsAlcType::BINARY,
            payload,
            trailing,
            trailing_align,
            orig_size,
            refn,
        )
    }

    /// [`Self::with_uninit_trailing_and_refn`] with the `alloc_type` of
    /// `erts_create_magic_binary_x`.
    // Port of erts/emulator/beam/erl_binary.h (erts_create_magic_binary_x), OTP-29.1.1.
    pub fn with_uninit_trailing_x_and_refn<T: MagicPayload>(
        alloc_type: ErtsAlcType,
        payload: T,
        trailing: usize,
        trailing_align: usize,
        orig_size: usize,
        mut refn: [u32; 3],
    ) -> Self {
        refn[1] |= 1 << 17;
        Self::create_x(
            alloc_type,
            payload,
            trailing,
            trailing_align,
            orig_size,
            refn,
            false,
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

    /// `erts_create_magic_binary_x(sizeof(T), T::DESTRUCTOR, alloc_type, 0)` for a table-owned
    /// magic binary whose `intern.refc` starts at `initial_refc` (e.g. `-1` in
    /// `erl_node_tables.c:dist_table_alloc`), returning `ERTS_MAGIC_BIN_DATA(bin)`.
    // Port of erts/emulator/beam/erl_binary.h (erts_create_magic_binary_x) and
    // erts/emulator/beam/erl_node_tables.c (dist_table_alloc), OTP-29.1.1.
    pub fn create_table_owned<T: MagicPayload>(
        alloc_type: ErtsAlcType,
        payload: T,
        mut refn: [u32; 3],
        initial_refc: isize,
    ) -> NonNull<T> {
        refn[1] |= 1 << 17;
        let (_, payload_ptr) = Self::create_x_block(
            alloc_type,
            payload,
            0,
            1,
            MAGIC_BIN_DATA_OFFSET + size_of::<T>(),
            refn,
            false,
            initial_refc as usize,
        );
        payload_ptr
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
        zero_trailing: bool,
    ) -> Self {
        let (block, _) = Self::create_x_block(
            alloc_type,
            payload,
            trailing,
            trailing_align,
            orig_size,
            refn,
            zero_trailing,
            1,
        );
        Self(block.as_ptr() as usize)
    }

    #[allow(clippy::too_many_arguments)]
    fn create_x_block<T: MagicPayload>(
        alloc_type: ErtsAlcType,
        payload: T,
        trailing: usize,
        trailing_align: usize,
        orig_size: usize,
        refn: [u32; 3],
        zero_trailing: bool,
        initial_refc: usize,
    ) -> (NonNull<MagicRef>, NonNull<T>) {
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
                flags: usize::from_ne_bytes(BIN_FLAG_MAGIC.to_ne_bytes()),
                apparent_size: size - MAGIC_BIN_HEADER_SIZE,
                refc: AtomicUsize::new(initial_refc),
                orig_size,
                destructor: T::DESTRUCTOR,
                refn,
                alloc_type: alloc_type.number(),
            })
        };
        // SAFETY: the payload offset stays in the live allocator block.
        let payload_ptr = unsafe { raw.byte_add(data_offset::<T>()) }.cast::<T>();
        // SAFETY: the exclusive block has an aligned slot for T at its payload offset.
        unsafe { payload_ptr.write(payload) };
        if zero_trailing {
            // SAFETY: the rest of the exclusive block is the reserved trailing area.
            unsafe { raw.as_ptr().wrapping_add(tail).write_bytes(0, size - tail) };
        }
        (block, payload_ptr)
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
        let raw = data.wrapping_sub(trailing_offset::<T>(trailing_align));
        let block = NonNull::new(raw.cast::<MagicRef>()).expect("magic binary data");
        // SAFETY: the caller's count on the trailing-data pointer keeps the header live.
        std::ptr::fn_addr_eq(unsafe { block.as_ref() }.destructor, T::DESTRUCTOR)
            .then_some(Self(block.as_ptr() as usize))
    }

    /// `ERTS_MAGIC_BIN_UNALIGNED_DATA` of the counted block, when it has a `T` payload.
    pub fn payload_ptr<T: MagicPayload>(&self) -> Option<NonNull<T>> {
        self.downcast_ref::<T>()?;
        // SAFETY: this block has a live T at the known payload offset.
        Some(unsafe { self.payload_ptr_unchecked::<T>() })
    }

    /// Address the payload of a magic binary whose type is already known.
    ///
    /// # Safety
    /// The caller must own a live binary with an initialized payload of type `T`.
    // Port of erts/emulator/beam/erl_binary.h (ERTS_MAGIC_BIN_UNALIGNED_DATA), OTP-29.1.1.
    #[inline(always)]
    pub unsafe fn payload_ptr_unchecked<T: MagicPayload>(&self) -> NonNull<T> {
        let payload = Self::as_ptr(self)
            .cast::<u8>()
            .wrapping_add(data_offset::<T>())
            .cast_mut()
            .cast::<T>();
        // SAFETY: the live binary contains the validated payload at this offset.
        unsafe { NonNull::new_unchecked(payload) }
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

    /// `erts_bin_free` of a block whose count reached zero.
    ///
    /// # Safety
    /// `block`'s count is zero, and the caller is the one entitled to free it (the destructor
    /// handed the deallocation to it).
    unsafe fn bin_free(block: NonNull<MagicRef>) {
        // SAFETY: forwarded caller contract; the header is a magic `Binary`.
        unsafe { arinsal_alloc::raw::erts_bin_free(block.cast()) }
    }

    /// `erts_magic_binary_free`: remove the block's reference numbers from the magic ref table
    /// and free it with its allocation type. The payload must already have been dropped by the
    /// destructor.
    ///
    /// # Safety
    /// The count is zero, the payload is dropped, and no other code frees this block.
    unsafe fn magic_binary_free(block: NonNull<MagicRef>) {
        // SAFETY: forwarded caller contract.
        unsafe { arinsal_alloc::raw::erts_magic_binary_free(block.cast()) }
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

    /// `erts_refc_inc_unless(&bin->intern.refc, 0, 0)` of the magic binary holding `payload`:
    /// a new count unless the last one is gone.
    ///
    /// # Safety
    /// `payload` must be the inline payload of a magic binary that stays allocated for the
    /// duration of this call.
    // Port of erts/emulator/beam/erl_binary.h (ERTS_MAGIC_BIN_FROM_DATA) and erl_threads.h
    // (erts_refc_inc_unless), OTP-29.1.1.
    pub unsafe fn retain_payload_unless_dead<T: MagicPayload>(payload: NonNull<T>) -> Option<Self> {
        // SAFETY: the caller identified a payload within its live magic block.
        let block = unsafe { payload.byte_sub(data_offset::<T>()) }.cast::<MagicRef>();
        // SAFETY: the caller keeps this inline payload and its block allocated.
        unsafe { retain_unless_dead(block) }
    }

    /// `erts_bin_free(ERTS_MAGIC_BIN_FROM_DATA(payload))` for a table-owned magic binary
    /// whose entry has just been unlinked at `refc == -1`.
    ///
    /// # Safety
    /// The caller must own the sole remaining disposal authority for this block (`refc == -1`,
    /// unlinked from its table, no live references remain).
    // Port of erts/emulator/beam/erl_node_tables.c (dist_table_free: erts_bin_free), OTP-29.1.1.
    pub unsafe fn free_table_owned<T: MagicPayload>(payload: NonNull<T>) {
        // SAFETY: the owned allocation begins exactly this far before payload.
        let block = unsafe { payload.byte_sub(data_offset::<T>()) }.cast::<MagicRef>();
        // SAFETY: the caller transfers sole disposal authority for the block containing payload.
        unsafe { Self::bin_free(block) };
    }

    /// Recover the owner's magic binary count from `ERTS_MAGIC_BIN_DATA`.
    ///
    /// # Safety
    /// `payload` must be the live inline payload of a magic binary, and the caller
    /// must transfer one count on that binary to the returned owner.
    // Port of erts/emulator/beam/erl_binary.h (ERTS_MAGIC_BIN_FROM_DATA), OTP-29.1.1.
    pub unsafe fn from_payload_ptr_held<T: MagicPayload>(payload: NonNull<T>) -> Self {
        // SAFETY: the live inline payload and its header belong to the same allocation.
        let block = unsafe { payload.byte_sub(data_offset::<T>()).cast::<MagicRef>() };
        // SAFETY: the caller transferred a count on the recovered header.
        unsafe { Self::from_raw_held(block.as_ptr()) }
    }

    /// Give up this count to a raw pointer word (an `ErtsMRefThing` taking over the count).
    pub(crate) fn into_raw(this: Self) -> *const MagicRef {
        let ptr = this.0 as *const MagicRef;
        std::mem::forget(this);
        ptr
    }

    /// Give up this count to a `Binary*` holder: the `erts_refc_inc` of
    /// `enif_make_resource_binary` before `erts_wrap_refc_bitstring` hands the magic Binary
    /// to a BinRef, whose release is `erts_bin_release`.
    pub fn into_binary_ref(this: Self) -> arinsal_alloc::raw::OwnedBinaryRef {
        let ptr = Self::into_raw(this);
        // SAFETY: the count this owner held moves to the result; the block is a live magic
        // Binary whose header starts with the `Binary` words.
        unsafe { arinsal_alloc::raw::OwnedBinaryRef::from_raw_held(ptr.cast()) }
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
        // SAFETY: this handle owns one count of the live magic `Binary`.
        unsafe { arinsal_alloc::raw::erts_bin_release(self.block().cast()) }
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
    /// Recover the magic binary from the resource pointer carried by a monitor target.
    ///
    /// # Safety
    /// `payload` must hold a live monitor count on its magic binary. The count must
    /// cover all uses of this token, up to and including the last acknowledgement.
    // Port of erts/emulator/beam/erl_nif.c (erts_fire_nif_monitor), OTP-29.1.1.
    pub unsafe fn from_payload_ptr<T: MagicPayload>(payload: NonNull<T>) -> Self {
        // SAFETY: the live target count protects the header at this known offset.
        let block = unsafe { payload.byte_sub(data_offset::<T>()).cast::<MagicRef>() };
        Self(block.as_ptr() as usize)
    }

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
        if (current as isize) <= 0 {
            return None;
        }
        match refc.compare_exchange_weak(current, current + 1, Ordering::Acquire, Ordering::Relaxed)
        {
            Ok(_) => return Some(MagicBin(block.as_ptr() as usize)),
            Err(seen) => current = seen,
        }
    }
}

impl crate::Term {
    /// Borrow the magic binary of a live reference term.
    ///
    /// # Safety
    /// The term's heap and its off-heap owners must stay live for the borrow.
    pub unsafe fn magic_ref<'a>(self) -> Option<&'a MagicRef> {
        // SAFETY: the caller keeps the term and its magic binary live for the borrow.
        let bin = unsafe { self.magic_ref2bin()? };
        // SAFETY: the live magic reference roots the binary for the returned lifetime.
        Some(unsafe { bin.as_ref() })
    }

    /// The allocation pointer in a live `ErtsMRefThing`.
    ///
    /// # Safety
    /// The term's heap and its off-heap owners must stay live for any use of the pointer.
    // Port of erts/emulator/beam/erl_bif_unique.h (erts_magic_ref2bin), OTP-29.1.1.
    #[inline]
    pub unsafe fn magic_ref2bin(self) -> Option<NonNull<MagicRef>> {
        let word = self.magic_word()?;
        // SAFETY: a live magic reference holds the nonnull allocation pointer.
        Some(unsafe { NonNull::new_unchecked(word as *mut MagicRef) })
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

// Port of erts/emulator/beam/erl_bif_unique.c (erts_magic_ref_save_bin,
// erts_magic_ref_lookup_bin), OTP-29.1.1: the table itself is `arinsal_alloc::magic_ref`, where
// `erts_magic_binary_free` removes the entries of freed blocks. Creating a magic reference never
// touches it. It is filled only when the numbers leave the term (`term_to_binary`,
// `ref_to_list`), so that decoding or `list_to_ref` on this node finds the binary again.
impl MagicBin {
    /// `erts_magic_ref_save_bin`: make the reference numbers resolvable on this node.
    pub fn save_in_table(&self) {
        arinsal_alloc::magic_ref::erts_magic_ref_save_bin(self.ref_numbers(), self.0);
    }

    /// `erts_magic_ref_lookup_bin`: the live magic binary saved under this identity.
    pub fn lookup_saved(id: u64) -> Option<Self> {
        Self::lookup_saved_numbers(refn_for_key(id))
    }

    /// The live magic binary addressed by its local reference numbers.
    pub fn lookup_saved_numbers(refn: [u32; 3]) -> Option<Self> {
        arinsal_alloc::magic_ref::erts_magic_ref_lookup_bin(refn, |block| {
            let block = NonNull::new(block as *mut MagicRef).expect("magic table block");
            // SAFETY: an entry is removed under the write lock before its block is freed, and
            // the lookup runs under the read lock.
            unsafe { retain_unless_dead(block) }
        })
    }
}

use arinsal_alloc::magic_ref::{refn_for_key, refn_key};
