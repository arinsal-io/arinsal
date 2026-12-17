//! Port of erts/emulator/beam/erl_alloc.c and erl_alloc_util.c.

pub(crate) mod mmap;
pub(crate) mod mseg;

use crate::alloc_util::{AllctrState, AllocError, CpoolStat};
use crate::ddq::DdTail;
use crate::instances::{ErtsThrAllocData, ThreadSpecificAllocators};
use crate::typed::{
    BinaryBlock, ErtsAllocatorFunctions, binary_alc_type, erts_realloc_enomem, erts_realloc_fnf,
};
use arinsal_thr_progress::InitOnceStatic;
use arinsal_thr_progress::ethread::{ErtsTsdKey, erts_tsd_get, erts_tsd_key_create, erts_tsd_set};
use std::cell::{Cell, UnsafeCell};
use std::marker::PhantomData;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};

const WORD_BYTES: usize = std::mem::size_of::<usize>();
const BIN_FLAG_WRITABLE: u64 = 1 << 2;

/// Copies disjoint, live payload ranges while the allocator owns both for realloc.
// Port of sys_memcpy in erl_alloc_util.c (mbc_realloc, realloc_thr_pref), OTP-29.1.1.
pub(crate) fn copy_payload(source: usize, target: usize, len: usize) {
    debug_assert!(source + len <= target || target + len <= source);
    // SAFETY: Realloc owns both payload ranges for the copy, and they are disjoint.
    unsafe { std::ptr::copy_nonoverlapping(source as *const u8, target as *mut u8, len) }
}

// Port of erts/emulator/beam/erl_alloc.c:100 (`lock_all_physical_memory`), OTP-29.1.1.
static LOCK_ALL_PHYSICAL_MEMORY: AtomicBool = AtomicBool::new(false);

// Port of erts/emulator/beam/erl_alloc.h:139 (`ErtsAllocatorInfo_t`) and
// erl_alloc.c:103 (`erts_allctrs_info`), OTP-29.1.1.
/// Runtime allocator info published by `erts_alloc_init` / `set_au_allocator`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct ErtsAllocatorInfo {
    /// Whether the allocator uses `alloc_util` (`erts_allctrs_info[i].alloc_util`).
    pub alloc_util: i32,
    /// Whether the allocator is enabled (`erts_allctrs_info[i].enabled`).
    pub enabled: i32,
    /// Number of thread-specific/preferred instances, or `0` if shared (`erts_allctrs_info[i].thr_spec`).
    pub thr_spec: i32,
    pub(crate) extra: usize,
}

impl ErtsAllocatorInfo {
    pub(crate) const EMPTY: Self = Self {
        alloc_util: 0,
        enabled: 0,
        thr_spec: 0,
        extra: 0,
    };
}

pub(crate) const ERTS_ALC_A_SYSTEM: usize = 1;
/// `ERTS_ALC_A_MIN`: `sys_alloc`, the first allocator number.
pub(crate) const ERTS_ALC_A_MIN: usize = ERTS_ALC_A_SYSTEM;
pub(crate) use arinsal_erts_process::erl_alloc::ERTS_ALC_A_MAX;
/// `ERTS_ALC_A_COUNT`: the allocator numbers `ERTS_ALC_A_MIN..=ERTS_ALC_A_MAX`.
pub(crate) const ERTS_ALC_A_COUNT: usize = ERTS_ALC_A_MAX + 1 - ERTS_ALC_A_MIN;

static ERTS_THR_ALLOC_DATA_KEY: InitOnceStatic<ErtsTsdKey> = InitOnceStatic::new();

// Port of erts/emulator/beam/erl_alloc.c (erts_alloc_init), OTP-29.1.1.
pub(crate) fn init_thr_alloc_data_key() {
    ERTS_THR_ALLOC_DATA_KEY.init(erts_tsd_key_create("erts_alc_data_key"));
}

// Port of erts/emulator/beam/erl_alloc.c (erts_alloc_register_scheduler,
// erts_alloc_register_delayed_dealloc_handler_thread), OTP-29.1.1.
pub(crate) fn set_thr_alloc_data(data: &'static ErtsThrAllocData, ix: usize, handler: bool) {
    // sys_alloc has no delayed-deallocation queue. The alloc_util table begins at temp_alloc.
    let first_alloc_util = ERTS_ALC_A_SYSTEM + 1;
    // SAFETY: scheduler and aux thread entry register their own permanent record. Each
    // published instance address is from the permanent allocator table for that record's ix.
    unsafe {
        data.set_registration(ix, handler);
        for aix in first_alloc_util..=ERTS_ALC_A_MAX {
            let allctr = if handler {
                allocator_entry(aix)
                    .filter(|entry| entry.has_delayed_dealloc() && ix < entry.instance_count())
                    .map_or(0, |entry| entry.allctr(ix))
            } else {
                0
            };
            data.set_deallctr(aix, allctr);
        }
    }
    erts_tsd_set(
        *ERTS_THR_ALLOC_DATA_KEY.get(),
        std::ptr::from_ref(data).cast_mut().cast(),
    );
}

// Port of erts/emulator/beam/erl_alloc.h (erts_get_thr_alloc_data), OTP-29.1.1.
#[inline]
pub(crate) fn erts_get_thr_alloc_data() -> Option<&'static ErtsThrAllocData> {
    let data = erts_tsd_get(*ERTS_THR_ALLOC_DATA_KEY.get()).cast::<ErtsThrAllocData>();
    // SAFETY: only this thread's registration publishes its permanent allocator record.
    unsafe { data.as_ref() }
}

// Port of erts/emulator/beam/erl_alloc.c (erts_allctrs_info, erts_allctr_thr_spec), OTP-29.1.1.
static ERTS_ALLCTRS_INFO: InitOnceStatic<[ErtsAllocatorInfo; ERTS_ALC_A_MAX + 1]> =
    InitOnceStatic::with_value([ErtsAllocatorInfo::EMPTY; ERTS_ALC_A_MAX + 1]);
static ERTS_ALLCTR_THR_SPEC: InitOnceStatic<[ThreadSpecificAllocators; ERTS_ALC_A_MAX + 1]> =
    InitOnceStatic::with_value([ThreadSpecificAllocators::EMPTY; ERTS_ALC_A_MAX + 1]);

// Port of erts/emulator/beam/erl_alloc.c:764-785,870-943 (`erts_alloc_init`, `set_au_allocator`),
// OTP-29.1.1.
pub(crate) fn init_allctr_info(info: [ErtsAllocatorInfo; ERTS_ALC_A_MAX + 1]) {
    ERTS_ALLCTRS_INFO.init(info);
}

pub(crate) fn init_allctr_thr_spec(spec: [ThreadSpecificAllocators; ERTS_ALC_A_MAX + 1]) {
    ERTS_ALLCTR_THR_SPEC.init(spec);
}

pub(crate) fn allctr_thr_spec(alloc_no: usize) -> &'static ThreadSpecificAllocators {
    &ERTS_ALLCTR_THR_SPEC.get()[alloc_no]
}

// Port of erts/emulator/beam/erl_alloc.c:103 (`erts_allctrs_info`), OTP-29.1.1.
#[inline]
pub(crate) fn allocator_info_entry(alloc_no: usize) -> ErtsAllocatorInfo {
    ERTS_ALLCTRS_INFO.get()[alloc_no]
}

/// Whether `erts_alloc_init` has enabled `sys_alloc` (the fallback for disabled allocators).
#[inline]
pub(crate) fn sys_alloc_enabled() -> bool {
    allocator_info_entry(ERTS_ALC_A_SYSTEM).enabled != 0
}

// Port of erts/emulator/beam/erl_alloc.c:100,1787-1790 (`lock_all_physical_memory`), OTP-29.1.1.
pub(crate) fn set_lock_all_physical_memory(enable: bool) {
    LOCK_ALL_PHYSICAL_MEMORY.store(enable, Ordering::Release);
}

// Port of erts/emulator/beam/erl_alloc.c:3004 (`lock_all_physical_memory`), OTP-29.1.1.
pub(crate) fn lock_all_physical_memory() -> bool {
    LOCK_ALL_PHYSICAL_MEMORY.load(Ordering::Acquire)
}

// Port of erts/emulator/beam/erl_alloc.c:683-695 (`mlockall(MCL_CURRENT|MCL_FUTURE)`), OTP-29.1.1.
pub(crate) fn mlockall_physical_memory() -> Result<(), (i32, String)> {
    #[cfg(unix)]
    {
        // SAFETY: `mlockall` with standard POSIX flags locks process memory pages; on failure
        // `last_os_error` and `strerror` report the OS error without modifying program memory.
        let rc = unsafe { libc::mlockall(libc::MCL_CURRENT | libc::MCL_FUTURE) };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        let errstr = if err != 0 {
            // SAFETY: `strerror` returns a NUL-terminated static/thread-local C string for `err`.
            let ptr = unsafe { libc::strerror(err) };
            if ptr.is_null() {
                "unknown".to_owned()
            } else {
                // SAFETY: `ptr` is a valid NUL-terminated C string from `strerror`.
                unsafe { std::ffi::CStr::from_ptr(ptr) }
                    .to_string_lossy()
                    .into_owned()
            }
        } else {
            "unknown".to_owned()
        };
        Err((err, errstr))
    }
    #[cfg(not(unix))]
    {
        Err((0, "Not supported".to_owned()))
    }
}

// Port of erts/emulator/beam/erl_alloc.c:770-772,886-888 (`erts_sys_alloc`, `erts_sys_realloc`,
// `erts_sys_free`), OTP-29.1.1.
// Port of erts/emulator/sys/unix/sys.c (erts_sys_alloc, erts_sys_realloc, erts_sys_free):
// on failure the mseg caches are cleared and the call is retried once.
#[inline]
pub(crate) fn erts_sys_alloc(bytes: usize) -> *mut u8 {
    // SAFETY: `libc::malloc` returns an aligned allocation of at least `bytes.max(1)` bytes
    // (or null on OOM).
    let res = unsafe { libc::malloc(bytes.max(1)).cast::<u8>() };
    if res.is_null() {
        crate::mseg::erts_mseg_clear_cache();
        // SAFETY: as above.
        return unsafe { libc::malloc(bytes.max(1)).cast::<u8>() };
    }
    res
}

#[inline]
pub(crate) fn erts_sys_realloc(ptr: *mut u8, bytes: usize) -> *mut u8 {
    // SAFETY: `ptr` is null or a live `libc::malloc` allocation; `libc::realloc` resizes it
    // preserving the prefix or returns null on OOM, leaving `ptr` live.
    let res = unsafe { libc::realloc(ptr.cast(), bytes.max(1)).cast::<u8>() };
    if res.is_null() {
        crate::mseg::erts_mseg_clear_cache();
        // SAFETY: as above; the failed call left `ptr` untouched.
        return unsafe { libc::realloc(ptr.cast(), bytes.max(1)).cast::<u8>() };
    }
    res
}

#[inline]
pub(crate) fn erts_sys_free(ptr: *mut u8) {
    if !ptr.is_null() {
        // SAFETY: `ptr` is a live `libc::malloc`/`libc::realloc` allocation owned by the caller.
        unsafe { libc::free(ptr.cast()) };
    }
}

// Port of erts/emulator/sys/unix/sys.c (erts_sys_aligned_alloc, erts_sys_aligned_free,
// erts_sys_aligned_realloc), OTP-29.1.1: `posix_memalign`.
pub(crate) fn erts_sys_aligned_alloc(alignment: usize, size: usize) -> *mut u8 {
    debug_assert!(alignment.is_power_of_two());
    let mut ptr = std::ptr::null_mut();
    // SAFETY: `ptr` is a valid out-pointer; `alignment` is a power of two multiple of
    // `sizeof(void *)`.
    let mut error = unsafe { libc::posix_memalign(&mut ptr, alignment, size) };
    if error != 0 || ptr.is_null() {
        crate::mseg::erts_mseg_clear_cache();
        // SAFETY: as above.
        error = unsafe { libc::posix_memalign(&mut ptr, alignment, size) };
    }
    if error != 0 {
        return std::ptr::null_mut();
    }
    ptr.cast()
}

pub(crate) fn erts_sys_aligned_free(alignment: usize, ptr: *mut u8) {
    debug_assert!(alignment.is_power_of_two());
    // SAFETY: `ptr` is a live `posix_memalign` allocation owned by the caller.
    unsafe { libc::free(ptr.cast()) };
}

pub(crate) fn erts_sys_aligned_realloc(
    alignment: usize,
    ptr: *mut u8,
    size: usize,
    old_size: usize,
) -> *mut u8 {
    let new_ptr = erts_sys_aligned_alloc(alignment, size);
    if !new_ptr.is_null() {
        // SAFETY: two distinct live allocations of at least `old_size` and `size` bytes.
        unsafe { std::ptr::copy_nonoverlapping(ptr, new_ptr, old_size.min(size)) };
        erts_sys_aligned_free(alignment, ptr);
    }
    new_ptr
}

// Port of erts/emulator/beam/erl_alloc.c:102 (erts_allctrs), OTP-29.1.1.
static ERTS_ALLCTRS: InitOnceStatic<[Option<ErtsAllocatorFunctions>; ERTS_ALC_A_MAX + 1]> =
    InitOnceStatic::with_value([None; ERTS_ALC_A_MAX + 1]);

// Port of erl_alloc.c (erts_alloc_init), OTP-29.1.1.
pub(crate) fn init_allctrs(entries: [Option<ErtsAllocatorFunctions>; ERTS_ALC_A_MAX + 1]) {
    ERTS_ALLCTRS.init(entries);
}

// Port of erl_alloc.h (erts_alloc_fnf, erts_realloc, erts_free), OTP-29.1.1.
#[inline(always)]
pub(crate) fn allocator_functions(alloc_no: usize) -> &'static ErtsAllocatorFunctions {
    ERTS_ALLCTRS
        .get()
        .get(alloc_no)
        .and_then(Option::as_ref)
        .unwrap_or_else(|| {
            crate::typed::allocator_abort(&format!(
                "erts_alloc: Unknown allocator type: {alloc_no}"
            ))
        })
}

// Port of erl_alloc.c (erts_allctr_thr_spec), OTP-29.1.1.
pub(crate) fn allocator_entry(alloc_no: usize) -> Option<&'static ThreadSpecificAllocators> {
    let tspec = allctr_thr_spec(alloc_no);
    tspec.enabled().then_some(tspec)
}

/// Read `tspec->allctr[ix]` beyond the erased allocator dispatch ABI.
// Port of erts/emulator/beam/erl_alloc_util.c (get_pref_allctr), OTP-29.1.1.
#[inline(always)]
pub(crate) fn thr_spec_from_extra(extra: usize) -> &'static ThreadSpecificAllocators {
    // SAFETY: the thread-specific/preferred dispatch entries alone interpret extra here.
    // Their extra is the address of an initialized, permanent ERTS_ALLCTR_THR_SPEC entry.
    unsafe { &*std::ptr::with_exposed_provenance::<ThreadSpecificAllocators>(extra) }
}

/// Set `ATAG_BLK_HDR_FLG` in the header of the block whose payload starts at `payload` and write
/// `tag` into its reserved `ATAG_SIZE` footer.
// Port of erts/emulator/beam/erl_alloc_util.c:802-854 (`set_alloc_tag`), OTP-29.1.1.
#[inline(always)]
pub(crate) fn write_block_alloc_tag(payload: *mut u64, tag: crate::alloc_util::AlcuAtag) {
    use crate::alloc_util::{
        ATAG_SIZE, BLOCK_HEADER, HIGH_BIT, MBC_ABLK_SZ_MASK, SBC_BLK_SZ_MASK, is_sbc_blk_hdr,
    };
    debug_assert!(!payload.is_null());
    let blk = (payload as usize) - BLOCK_HEADER;
    // SAFETY: `payload` is a live block payload allocated with `atags != 0` under the allocator's
    // ownership/lock, so `blk` points to its valid `bhdr` word and `blk + blk_sz - ATAG_SIZE`
    // lies within the block's reserved tag footer.
    unsafe {
        let bhdr = (blk as *const usize).read();
        let blk_sz = if is_sbc_blk_hdr(bhdr) {
            bhdr & SBC_BLK_SZ_MASK
        } else {
            bhdr & MBC_ABLK_SZ_MASK
        };
        debug_assert!(blk_sz >= BLOCK_HEADER + ATAG_SIZE);
        (blk as *mut usize).write(bhdr | HIGH_BIT);
        ((blk + blk_sz - ATAG_SIZE) as *mut crate::alloc_util::AlcuAtag).write(tag);
    }
}

/// Stable storage for `Allctr_t`. Foreign frees share its enqueue side while the owner
/// exclusively accesses the allocator state.
///
/// Word aligned: the cache-line placement comes from the storage, as in erts. The real instances
/// live in the cache-aligned `ErtsAllocatorState_t` array [`allctr_states_alloc`] gives out, the
/// `erts_alc_test` ones in a plain `erts_alloc(ERTS_ALC_T_TEST)` block; `dd.q.tail` is first and
/// padded to whole cache lines ([`DdTail`]).
// Port of erl_alloc_util.h (Allctr_t) and erl_alloc_util.c (get_used_allctr), OTP-29.1.1.
#[repr(C)]
pub(crate) struct Allctr {
    pub(crate) tail: DdTail,
    /// Everything only the owner touches, `dd.q.head` first, right after the padded tail as in
    /// `ErtsAllctrDDQueue_t`.
    state: UnsafeCell<AllctrState>,
    pub(crate) ix: usize,
    /// `allctr->thread_safe`: users other than the owner take `mutex` (`ts` of
    /// `erts_alcu_start`).
    pub(crate) thread_safe: bool,
    /// `allctr->mutex` (`erts_mtx_t`), taken around every operation on a thread-safe instance.
    mutex: crate::ethread::ErtsMtx,
    pub(crate) cpool_stat: CpoolStat,
    /// `allctr->try_set_dyn_param` and `allctr->sbc_threshold` are shared with the BIF.
    try_set_dyn_sbct: fn(&AtomicUsize, usize) -> bool,
    sbc_threshold: AtomicUsize,
    /// `ERTS_ALC_IS_CPOOL_ENABLED(allctr)`, fixed at start.
    cpool_enabled: bool,
    /// `allctr->cpool.sentinel`, fixed at start.
    pub(crate) cpool: Option<&'static crate::alloc_util::CarrierPool>,
    /// `allctr->largest_mbc_size` (`MAX(lmbcs, smbcs)`), `allctr->smallest_mbc_size`
    /// (`smbcs`) and `allctr->mbc_growth_stages` (`MAX(1, mbcgs)`), fixed at start.
    pub(crate) largest_mbc_size: usize,
    pub(crate) smallest_mbc_size: usize,
    pub(crate) mbc_growth_stages: usize,
    /// `allctr->mbcs` and `allctr->sbcs`, indexed by `sbc`: the owner updates them, and
    /// `erts_alcu_foreign_size` reads them racily.
    cstats: [crate::alloc_util::CarriersStats; 2],
    /// `allctr->fix`: the `ErtsAlcFixList_t` array, empty (erts' null) unless this is a
    /// `fix_alloc` instance.
    fix: Box<[crate::instances::FixList]>,
}

// SAFETY: AllocUtil is the only owner of state access. Foreign threads share only the
// immutable instance index and method, and the atomic enqueue, statistics and threshold fields.
unsafe impl Sync for Allctr {}

impl Allctr {
    // Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_start), OTP-29.1.1.
    pub(crate) fn abort_main_carrier_start(&self, allocation_type: &str) -> ! {
        if self.thread_safe {
            let mutex = std::ptr::from_ref(&self.mutex)
                .cast::<crate::ethread::EthrMutex>()
                .cast_mut();
            // SAFETY: ErtsMtx is transparent over EthrMutex. Startup owns this unlocked
            // mutex, and the fatal exit prevents any subsequent use or drop of the mutex.
            let result = unsafe { crate::ethread::ethr_mutex_destroy(mutex) };
            if result != 0 {
                crate::typed::allocator_abort("Failed to destroy allocator mutex at startup");
            }
        }
        crate::typed::allocator_abort(&format!(
            "Failed to create main carrier for {allocation_type}"
        ))
    }

    pub(crate) fn new(
        ix: usize,
        thread_safe: bool,
        try_set_dyn_sbct: fn(&AtomicUsize, usize) -> bool,
        options: &crate::alloc_util::AllocUtilOptions,
        cpool: Option<&'static crate::alloc_util::CarrierPool>,
        state: AllctrState,
    ) -> Self {
        Self {
            ix,
            thread_safe,
            mutex: crate::ethread::ErtsMtx::new(),
            tail: DdTail::new(),
            cpool_stat: CpoolStat::default(),
            try_set_dyn_sbct,
            sbc_threshold: AtomicUsize::new(options.sbct),
            cpool_enabled: state.cpool_enabled(),
            cpool,
            largest_mbc_size: options.lmbcs.max(options.smbcs),
            smallest_mbc_size: options.smbcs,
            mbc_growth_stages: options.mbcgs.max(1),
            cstats: Default::default(),
            fix: crate::instances::fix_lists(state.allocation_type()),
            state: UnsafeCell::new(state),
        }
    }

    pub(crate) fn try_set_dyn_sbct(&self, value: usize) -> bool {
        (self.try_set_dyn_sbct)(&self.sbc_threshold, value)
    }

    pub(crate) fn state(&self) -> &AllctrState {
        // SAFETY: The owning AllocUtil provides the shared borrow. The other accessible
        // allocator fields are outside the cell.
        unsafe { &*self.state.get() }
    }

    pub(crate) fn state_mut<'a>(
        &'a self,
        _owner: &'a mut crate::alloc_util::AllctrAccess,
    ) -> &'a mut AllctrState {
        // SAFETY: The owning AllocUtil provides its exclusive access token. The other
        // accessible allocator fields are outside the cell.
        unsafe { &mut *self.state.get() }
    }

    #[inline(always)]
    pub(crate) fn from_state(state: &AllctrState) -> usize {
        std::ptr::from_ref(state).addr() - std::mem::offset_of!(Self, state)
    }
}

/// Read the immutable delayed-deallocation fields through the decoded `Allctr_t *`.
#[inline(always)]
pub(crate) fn allctr_delayed(owner: usize) -> (usize, &'static DdTail) {
    let owner = carrier_allctr(owner);
    (owner.ix, &owner.tail)
}

/// The owner-only fields of the `Allctr_t *` at `owner`, read in place as `erts_alcu_test` and
/// `erts_aoffalc_test` read them: the caller is the instance's owner between two operations.
#[inline(always)]
pub(crate) fn allctr_state(owner: usize) -> &'static crate::alloc_util::AllctrState {
    carrier_allctr(owner).state()
}

/// The owner-only fields of the `Allctr_t *` at `owner` and the carrier at `crr`, for the
/// `erts_alcu_test` ops that change them: the caller is the instance's owner between two
/// operations, and `crr` is one of its multiblock carriers.
pub(crate) fn with_allctr_carrier<R>(
    owner: usize,
    crr: usize,
    f: impl FnOnce(&mut crate::alloc_util::AllctrState, CarrierRef) -> R,
) -> R {
    let allctr = carrier_allctr(owner);
    // SAFETY: the test op runs on the instance's owner, which holds no other borrow of its
    // state across the call (erts_alcu_test reads and writes `Allctr_t` in place); `crr` is a
    // live carrier of that instance.
    let (state, crr) = unsafe { (&mut *allctr.state.get(), CarrierRef::at(crr)) };
    f(state, crr)
}

/// The owner-only fields of the `Allctr_t *` at `owner`, changed in place without a lock, as an
/// `allctr->creating_mbc`/`destroying_mbc` callback and `erts_alc_test` op `0xf17` change them:
/// the callback runs inside an operation of the instance, which does not touch its state across
/// the call, and op `0xf17` runs while no thread uses the test allocator.
pub(crate) fn with_allctr_state<R>(
    owner: usize,
    f: impl FnOnce(&mut crate::alloc_util::AllctrState) -> R,
) -> R {
    // SAFETY: no other reference to the instance's state is used for the duration of the call
    // (the contract above): an operation calling a callback passes its own `Allctr_t *` and
    // resumes only after the callback returns.
    f(unsafe { &mut *carrier_allctr(owner).state.get() })
}

/// Runs `f` on the state of the `Allctr_t *` at `owner` under `allctr->mutex` when the
/// instance is thread safe, as `erts_alcu_alloc_ts` and its siblings do.
pub(crate) fn with_allctr_ts<R>(
    owner: usize,
    f: impl FnOnce(&mut crate::alloc_util::AllctrState) -> R,
) -> R {
    let allctr = carrier_allctr(owner);
    let _lock = allctr
        .thread_safe
        .then(|| std::pin::Pin::static_ref(&allctr.mutex).lock());
    // SAFETY: a thread-safe instance is only touched under its mutex, held above; any other
    // instance is touched only by its owner, the caller.
    f(unsafe { &mut *allctr.state.get() })
}

/// `ERTS_ALC_CACHE_LINE_ALIGN_SIZE(sizeof(Allctr_t))`: the stride of the `ErtsAllocatorState_t`
/// array of erl_alloc.c, whose union members pad each strategy's state to whole cache lines.
// Port of erts/emulator/beam/erl_alloc.c (ErtsAllocatorState_t), OTP-29.1.1.
pub(crate) const ALLCTR_STATE_SIZE: usize =
    crate::typed::erts_alc_cache_line_align_size(size_of::<Allctr>());

// Port of erts/emulator/beam/erl_alloc.c (ErtsAllocatorState_t, allocator state statics),
// OTP-29.1.1.
#[repr(align(64))]
struct GlobalAllocatorState(UnsafeCell<std::mem::MaybeUninit<Allctr>>);

// SAFETY: allocator startup initializes each state once. The initialized Allctr regulates
// subsequent accesses with scheduler ownership or its mutex.
unsafe impl Sync for GlobalAllocatorState {}

static GLOBAL_ALLOCATOR_STATES: [GlobalAllocatorState; ERTS_ALC_A_MAX + 1] =
    [const { GlobalAllocatorState(UnsafeCell::new(std::mem::MaybeUninit::uninit())) };
        ERTS_ALC_A_MAX + 1];

pub(crate) fn global_allocator_state(alloc_no: usize) -> usize {
    GLOBAL_ALLOCATOR_STATES[alloc_no]
        .0
        .get()
        .expose_provenance()
}

// Port of erts/emulator/beam/erl_alloc.c (start_au_allocator), OTP-29.1.1.
pub(crate) fn allctr_thr_spec_storage(size: usize, name: &str) -> (usize, usize) {
    let table_bytes = (size + 1) * size_of::<usize>();
    let block = erts_sys_alloc(
        table_bytes + size * ALLCTR_STATE_SIZE + crate::typed::ERTS_CACHE_LINE_SIZE - 1,
    );
    if block.is_null() {
        eprintln!("Failed to allocate allocator states for {name}");
        std::process::abort();
    }
    let table = block.expose_provenance();
    (table, align_allocator_state(table + table_bytes))
}

pub(crate) fn write_allctr_index(table: usize, ix: usize, owner: usize) {
    let table = std::ptr::with_exposed_provenance_mut::<usize>(table);
    // SAFETY: the startup caller owns the table and ix is within its allocated length.
    unsafe { table.add(ix).write(owner) };
}

pub(crate) fn allctr_indices(table: usize, size: usize) -> &'static [usize] {
    if size == 0 {
        return &[];
    }
    let table = std::ptr::with_exposed_provenance::<usize>(table);
    // SAFETY: descriptor construction initialized size entries before publishing it. The
    // pointer array is immutable and lives for the lifetime of the allocator states.
    unsafe { std::slice::from_raw_parts(table, size) }
}

// `erts_alloc` payloads are word aligned; op 0xf03 places an `Allctr_t` in one.
const _: () = assert!(align_of::<Allctr>() <= size_of::<usize>());

/// The `ErtsAllocatorState_t` storage of `count` instances, as `start_au_allocator` takes it:
/// one `erts_sys_alloc` block rounded up to a cache line, never freed. Instance `i` lives at
/// `base + i * ALLCTR_STATE_SIZE`.
// Port of erts/emulator/beam/erl_alloc.c (start_au_allocator), OTP-29.1.1.
pub(crate) fn allctr_states_alloc(count: usize, name_prefix: &str) -> usize {
    use crate::typed::ERTS_CACHE_LINE_SIZE;
    let states = erts_sys_alloc(count * ALLCTR_STATE_SIZE + ERTS_CACHE_LINE_SIZE - 1);
    if states.is_null() {
        eprintln!("Failed to allocate allocator states for {name_prefix}alloc");
        std::process::abort();
    }
    align_allocator_state(states.expose_provenance())
}

fn align_allocator_state(addr: usize) -> usize {
    use crate::typed::ERTS_CACHE_LINE_SIZE;
    if addr & (ERTS_CACHE_LINE_SIZE - 1) != 0 {
        (addr & !(ERTS_CACHE_LINE_SIZE - 1)) + ERTS_CACHE_LINE_SIZE
    } else {
        addr
    }
}

/// Writes `allctr` into the `Allctr_t` storage at `at` (an [`allctr_states_alloc`] slot or an
/// `erts_alloc` block of at least `size_of::<Allctr>()` bytes) and returns it there, where it
/// stays: carrier owner words and the delayed-dealloc marker name that address.
pub(crate) fn allctr_init_at(at: usize, allctr: Allctr) -> &'static Allctr {
    let ptr = std::ptr::with_exposed_provenance_mut::<Allctr>(at);
    assert!(ptr.is_aligned() && !ptr.is_null());
    // SAFETY: `at` is aligned (checked) writable storage of `size_of::<Allctr>()` bytes the
    // caller hands over: it is not freed while the instance is in use ([`allctr_drop_at`]).
    unsafe {
        ptr.write(allctr);
        &*ptr
    }
}

/// Drops the `Allctr_t` at `owner` in place, before op `0xf04` frees its `erts_alloc` block.
pub(crate) fn allctr_drop_at(owner: usize) {
    // SAFETY: `owner` holds an `Allctr` [`allctr_init_at`] wrote (op 0xf03), stopped and no
    // longer referenced; op 0xf04 is its one release.
    unsafe { std::ptr::with_exposed_provenance_mut::<Allctr>(owner).drop_in_place() }
}

/// `allctr->thread_safe` of the `Allctr_t *` at `owner`.
#[inline(always)]
pub(crate) fn allctr_thread_safe(owner: usize) -> bool {
    carrier_allctr(owner).thread_safe
}

/// `allctr->mutex` of the `Allctr_t *` at `owner`.
#[inline(always)]
pub(crate) fn allctr_mutex(owner: usize) -> std::pin::Pin<&'static crate::ethread::ErtsMtx> {
    std::pin::Pin::static_ref(&carrier_allctr(owner).mutex)
}

/// Statistics held at `allctr->cpool.stat`.
#[inline(always)]
pub(crate) fn allctr_cpool_stat(owner: usize) -> &'static CpoolStat {
    &carrier_allctr(owner).cpool_stat
}

/// `allctr->mbcs` (`sbc == false`) or `allctr->sbcs` of the `Allctr_t *` at `owner`.
#[inline(always)]
pub(crate) fn allctr_cstats(owner: usize, sbc: bool) -> &'static crate::alloc_util::CarriersStats {
    &carrier_allctr(owner).cstats[usize::from(sbc)]
}

/// `allctr->fix` of the `Allctr_t *` at `owner`.
#[inline(always)]
pub(crate) fn allctr_fix(owner: usize) -> &'static [crate::instances::FixList] {
    &carrier_allctr(owner).fix
}

/// `ERTS_ALC_IS_CPOOL_ENABLED` of the `Allctr_t *` at `owner`.
#[inline(always)]
pub(crate) fn allctr_cpool_enabled(owner: usize) -> bool {
    carrier_allctr(owner).cpool_enabled
}

/// The `Allctr_t` fields fixed at start, for the owner and foreign readers alike.
#[inline(always)]
pub(crate) fn allctr(owner: usize) -> &'static Allctr {
    carrier_allctr(owner)
}

/// Read `allctr->sbc_threshold` as an allocator operation observes it.
#[inline(always)]
pub(crate) fn allctr_sbct(owner: usize) -> usize {
    carrier_allctr(owner).sbc_threshold.load(Ordering::Relaxed)
}

/// Apply `allctr->try_set_dyn_param` for `sbct` without accessing the owner-only fields.
pub(crate) fn allctr_try_set_dyn_sbct(owner: usize, value: usize) -> bool {
    carrier_allctr(owner).try_set_dyn_sbct(value)
}

#[inline(always)]
fn carrier_allctr(owner: usize) -> &'static Allctr {
    // SAFETY: The enclosing allocator or the live block retains the allocator instance
    // while callers access its shared fields.
    unsafe { &*std::ptr::with_exposed_provenance::<Allctr>(owner) }
}

/// Superaligned mapping bit shift (`ERTS_MMAP_SUPERALIGNED_BITS = 14` on 64-bit).
/// Port of erts/emulator/sys/common/erl_mmap.h:30, OTP-29.1.1.
pub const ERTS_MMAP_SUPERALIGNED_BITS: u32 = 14;

/// Superaligned mapping unit in bytes (`1 << ERTS_MMAP_SUPERALIGNED_BITS`, 16 KiB on 64-bit).
/// Port of erts/emulator/sys/common/erl_mseg.h:51 (`MSEG_ALIGNED_SIZE`), OTP-29.1.1.
pub const ERTS_MMAP_SUPERALIGNED_SIZE: usize = 1usize << ERTS_MMAP_SUPERALIGNED_BITS;

/// Words of a free-block tree node, header included: the bestfit and aoff layout of
/// erl_bestfit_alloc.c and erl_ao_firstfit_alloc.c.
pub(crate) const NODE_WORDS: usize = 7;

/// A free-block or carrier tree node: a few consecutive machine words at a known address.
///
/// Port of the intrusive `AOFF_RBTree_t`/`RBTree_t` node access of erl_ao_firstfit_alloc.c and
/// erl_bestfit_alloc.c: the node's fields are read and written through plain pointers, like the
/// C code does.
#[derive(Clone, Copy)]
pub(crate) struct NodeRef {
    ptr: usize,
}

impl NodeRef {
    /// The node at `key`, without any check.
    ///
    /// # Safety
    ///
    /// `key` must be the address of a tree node of a live carrier of the calling allocator: all
    /// `NODE_WORDS` words from `key` lie inside that carrier and `key` is word aligned. The links
    /// of a tree the allocator itself maintains satisfy this by construction, because a node is
    /// linked only while its free block, which holds the node, is intact in an indexed carrier.
    #[inline(always)]
    pub(crate) unsafe fn at(key: usize) -> Self {
        Self { ptr: key }
    }

    /// Whether the full word range of a node at `key` lies in `carrier` (debug checks).
    pub(crate) fn lies_within(carrier: CarrierRef, key: usize) -> bool {
        let start = carrier.start();
        let size = carrier.load(start) & !7;
        let (Some(end), Some(node_end)) = (
            start.checked_add(size),
            key.checked_add(NODE_WORDS * WORD_BYTES),
        ) else {
            return false;
        };
        key.is_multiple_of(WORD_BYTES) && key >= start && node_end <= end
    }

    /// The address of the node.
    #[inline(always)]
    pub(crate) fn key(self) -> usize {
        self.ptr
    }

    /// The `T` at byte offset `byte` of the node.
    #[inline(always)]
    pub(crate) fn load<T: Copy>(self, byte: usize) -> T {
        assert!(byte + std::mem::size_of::<T>() <= NODE_WORDS * WORD_BYTES);
        // SAFETY: `at` requires that `NODE_WORDS` words from `ptr` lie inside a live carrier, and
        // the access stays inside them. The read is unaligned, which costs nothing on the targets
        // of this runtime and does not depend on the alignment half of that contract.
        unsafe {
            (self.ptr as *const u8)
                .add(byte)
                .cast::<T>()
                .read_unaligned()
        }
    }

    /// Stores `value` at byte offset `byte` of the node.
    #[inline(always)]
    pub(crate) fn store<T: Copy>(self, byte: usize, value: T) {
        assert!(byte + std::mem::size_of::<T>() <= NODE_WORDS * WORD_BYTES);
        // SAFETY: as in `load`; the allocator owns its carriers exclusively while it is borrowed.
        unsafe {
            (self.ptr as *mut u8)
                .add(byte)
                .cast::<T>()
                .write_unaligned(value)
        }
    }

    /// Word `index` of the node.
    #[inline(always)]
    pub(crate) fn word(self, index: usize) -> usize {
        self.load::<usize>(index * WORD_BYTES)
    }

    /// Stores `value` into word `index` of the node.
    #[inline(always)]
    pub(crate) fn set_word(self, index: usize, value: usize) {
        self.store::<usize>(index * WORD_BYTES, value)
    }
}

/// A carrier of the calling allocator by its address: the `Carrier_t *` that erts reaches from a
/// block header (`ABLK_TO_MBC`, `FBLK_TO_MBC`), from a carrier tree node or from its own carrier
/// list, then dereferences for header fields, block headers, size footers and free block fields.
///
/// Port of the `Carrier_t` pointer use of erts/emulator/beam/erl_alloc_util.c, OTP-29.1.1.
#[derive(Clone, Copy)]
pub(crate) struct CarrierRef {
    start: usize,
}

impl CarrierRef {
    /// The carrier starting at `start`, without any check.
    ///
    /// # Safety
    ///
    /// `start` must be the first address of a live carrier of the calling allocator, word
    /// aligned, and the carrier must stay mapped while the result is used. Every address later
    /// passed to `load` or `store` must be word aligned and lie inside that carrier: the allocator
    /// derives them from the header words and size footers it wrote itself (block address plus
    /// block size, minus a footer size) and from the links of its own free index.
    #[inline(always)]
    pub(crate) unsafe fn at(start: usize) -> Self {
        Self { start }
    }

    /// The address of the carrier (`Carrier_t *`).
    #[inline(always)]
    pub(crate) fn start(self) -> usize {
        self.start
    }

    /// The owner-exclusive word at the root of a carrier's AOFF free-block tree.
    #[inline(always)]
    pub(crate) fn tree_root(&self, addr: usize) -> &Cell<usize> {
        debug_assert!(self.contains(addr));
        // SAFETY: The live carrier contains this word. The allocator reads or modifies its
        // block tree only under ownership or a successful BUSY claim while pooled.
        unsafe { &*(addr as *const Cell<usize>) }
    }

    /// Whether `addr` is a word aligned address inside the carrier, for debug checks. Word 0 of
    /// a carrier is its size with flag bits below the 8-byte alignment (`CARRIER_SZ`).
    /// Dummy cursor carriers inserted by yielding `blockscan` have `CARRIER_SZ == 0` and hold a
    /// full `CarrierLayout` (`DUMMY_CARRIER_SIZE`).
    fn contains(self, addr: usize) -> bool {
        let raw_size = self.read(self.start) & !7;
        let size = if raw_size == 0 {
            crate::alloc_util::DUMMY_CARRIER_SIZE
        } else {
            raw_size
        };
        addr.is_multiple_of(WORD_BYTES)
            && addr >= self.start
            && addr + WORD_BYTES <= self.start + size
    }

    /// The word at address `addr` of the carrier, as one plain load like the pointer
    /// dereference of the C code.
    #[inline(always)]
    pub(crate) fn load(self, addr: usize) -> usize {
        debug_assert!(
            self.contains(addr),
            "word {addr:#x} outside {:#x}",
            self.start
        );
        self.read(addr)
    }

    #[inline(always)]
    fn read(self, addr: usize) -> usize {
        // SAFETY: `at` requires that `addr` be word aligned and inside the live carrier; the
        // carrier's first word, its header word, is inside it too.
        unsafe { (addr as *const usize).read() }
    }

    /// The `len` bytes at address `addr` of the carrier, for the payload copies of realloc and
    /// the checked byte API. The caller ties `'a` to its borrow of the allocator.
    #[inline]
    pub(crate) fn bytes<'a>(self, addr: usize, len: usize) -> &'a [u8] {
        debug_assert!(
            addr >= self.start && addr + len <= self.start + (self.read(self.start) & !7)
        );
        // SAFETY: `at` requires that the carrier stay mapped while the result is used, and the
        // range lies inside it; the allocator hands out the slice only under its own borrow.
        unsafe { std::slice::from_raw_parts(addr as *const u8, len) }
    }

    /// Exclusive version of `bytes`: the caller holds `&mut AllocUtil` for `'a`.
    #[inline]
    #[allow(clippy::mut_from_ref)]
    pub(crate) fn bytes_mut<'a>(self, addr: usize, len: usize) -> &'a mut [u8] {
        debug_assert!(
            addr >= self.start && addr + len <= self.start + (self.read(self.start) & !7)
        );
        // SAFETY: as in `bytes`; the allocator owns its carriers exclusively while it is
        // borrowed mutably, which the caller's `'a` borrow stands for.
        unsafe { std::slice::from_raw_parts_mut(addr as *mut u8, len) }
    }

    /// `sys_memcpy` in `mbc_realloc`, erl_alloc_util.c, OTP-29.1.1.
    pub(crate) fn copy_bytes(self, to: Self, source: usize, target: usize, len: usize) {
        debug_assert!(
            source >= self.start && source + len <= self.start + (self.read(self.start) & !7)
        );
        debug_assert!(target >= to.start && target + len <= to.start + (to.read(to.start) & !7));
        copy_payload(source, target, len);
    }

    /// `sys_memmove` in `mbc_realloc`, erl_alloc_util.c, OTP-29.1.1.
    pub(crate) fn move_bytes(self, source: usize, target: usize, len: usize) {
        debug_assert!(target >= self.start && target < source);
        debug_assert!(source + len <= self.start + (self.read(self.start) & !7));
        // SAFETY: Realloc owns both payload ranges in this carrier. They can overlap.
        unsafe { std::ptr::copy(source as *const u8, target as *mut u8, len) }
    }

    /// Stores `value` into the word at address `addr` of the carrier; see `load`.
    #[inline(always)]
    pub(crate) fn store(self, addr: usize, value: usize) {
        debug_assert!(
            self.contains(addr),
            "word {addr:#x} outside {:#x}",
            self.start
        );
        // SAFETY: as in `load`; the allocator owns its carriers exclusively while it is borrowed
        // mutably, and every caller of `store` holds `&mut AllocUtil`.
        unsafe { (addr as *mut usize).write(value) }
    }
}

impl CarrierRef {
    /// The header word at address `addr` of the carrier as an atomic (`crr->allctr`,
    /// `crr->cpool.max_size`, the `crr->cpool.next/prev` links): words other threads read or
    /// write while the carrier is in the pool, like the `erts_atomic_t` fields of `Carrier_t`.
    #[inline(always)]
    pub(crate) fn atomic<'a>(self, addr: usize) -> &'a AtomicUsize {
        debug_assert!(
            self.contains(addr),
            "word {addr:#x} outside {:#x}",
            self.start
        );
        // SAFETY: `at` requires that `addr` be word aligned and inside the live carrier, which
        // stays mapped while the result is used; header words shared between threads are only
        // ever accessed through atomics once the carrier is published.
        unsafe { &*(addr as *const AtomicUsize) }
    }
}

/// A node of a carrier pool list (`ErtsAlcCPoolData_t *`): the pool's sentinel or the `cpool`
/// field of a pooled carrier. Its `next` and `prev` words are atomics any managed thread reads
/// and marks.
///
/// Port of the `ErtsAlcCPoolData_t` pointer use of erts/emulator/beam/erl_alloc_util.c,
/// OTP-29.1.1.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CpoolRef {
    addr: usize,
}

impl CpoolRef {
    /// The pool node at `addr`.
    ///
    /// # Safety
    ///
    /// `addr` must be the address of a carrier pool sentinel that outlives every use of the
    /// result, or of the `cpool` field of a carrier that stays mapped while the result and
    /// every node reached from it through `link` are used: the list protocol (`cpool_unlink`
    /// sets `thr_prgr`, and a carrier is reinserted or freed only after thread progress has
    /// passed it) guarantees this for the nodes a managed thread reaches from the sentinel.
    #[inline(always)]
    pub(crate) unsafe fn at(addr: usize) -> Self {
        Self { addr }
    }

    /// The sentinel `node` of a pool, which the caller keeps alive (an `Arc` it holds) while
    /// the result is used.
    #[inline(always)]
    pub(crate) fn of_sentinel<T>(node: &T) -> Self {
        Self {
            addr: node as *const T as usize,
        }
    }

    /// The `cpool` field, at `cpool_offset`, of carrier `crr`.
    #[inline(always)]
    pub(crate) fn of_carrier(crr: CarrierRef, cpool_offset: usize) -> Self {
        Self {
            addr: crr.start + cpool_offset,
        }
    }
}

/// Heap-owned dummy `Carrier_t` inserted into `mbc_list`, `sbc_list`, or `cpool` as a yielding
/// blockscan cursor (`blockscan_t.dummy_carriers[2]`).
// Port of erts/emulator/beam/erl_alloc_util.c:7109 (`blockscan_t.dummy_carriers`), OTP-29.1.1.
#[repr(C, align(8))]
pub(crate) struct DummyCarrier(UnsafeCell<crate::alloc_util::CarrierLayout>);

impl DummyCarrier {
    pub(crate) fn new() -> Self {
        Self(UnsafeCell::new(crate::alloc_util::CarrierLayout::zeroed()))
    }

    #[inline(always)]
    pub(crate) fn carrier_ref(&self) -> CarrierRef {
        CarrierRef {
            start: self.0.get() as usize,
        }
    }

    #[inline(always)]
    pub(crate) fn cpool_ref(&self, cpool_offset: usize) -> CpoolRef {
        CpoolRef {
            addr: (self.0.get() as usize) + cpool_offset,
        }
    }
}

impl CpoolRef {
    /// The address of the node.
    #[inline(always)]
    pub(crate) fn addr(self) -> usize {
        self.addr
    }

    /// The atomic word at byte `offset` of the node (`next`, `prev`, `max_size`).
    #[inline(always)]
    pub(crate) fn word<'a>(self, offset: usize) -> &'a AtomicUsize {
        debug_assert!((self.addr + offset).is_multiple_of(WORD_BYTES));
        // SAFETY: `at` requires the node to stay live while it is used, and `offset` names one
        // of its word-aligned fields.
        unsafe { &*((self.addr + offset) as *const AtomicUsize) }
    }

    /// The node a link word of this node names, with the mark bits already cleared.
    #[inline(always)]
    pub(crate) fn link(self, target: usize) -> Self {
        // SAFETY: a link of a pool node names the sentinel or a pooled carrier's `cpool` field,
        // live under the protocol `at` describes.
        unsafe { Self::at(target) }
    }

    /// The carrier whose `cpool` field this node is (`ErtsContainerStruct(cpdp, Carrier_t,
    /// cpool)`); the caller has checked that the node is not the sentinel.
    #[inline(always)]
    pub(crate) fn carrier(self, cpool_offset: usize) -> CarrierRef {
        // SAFETY: a pool node other than the sentinel is the `cpool` field, at `cpool_offset`
        // from the start, of a carrier live under the protocol `at` describes.
        unsafe { CarrierRef::at(self.addr - cpool_offset) }
    }
}

/// Pointer and extent for a typed allocator block.
pub(crate) struct WordView {
    ptr: usize,
    len: usize,
}

// SAFETY: The owning typed block controls the allocation lifetime, and access remains borrowed.
unsafe impl Send for WordView {}

impl WordView {
    pub(crate) fn new(ptr: *mut u64, len: usize) -> Self {
        Self {
            ptr: ptr as usize,
            len,
        }
    }

    pub(crate) fn reset(&mut self, ptr: *mut u64, len: usize) {
        self.ptr = ptr as usize;
        self.len = len;
    }

    pub(crate) fn as_ptr(&self) -> *const u64 {
        self.ptr as *const u64
    }

    pub(crate) const fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn as_mut_ptr(&mut self) -> *mut u64 {
        self.ptr as *mut u64
    }

    pub(crate) fn read_word(&self, index: usize) -> Option<u64> {
        if index >= self.len {
            return None;
        }
        // SAFETY: callers read only initialized words within the live typed block.
        Some(unsafe { (self.ptr as *const u64).add(index).read() })
    }

    pub(crate) fn write_word(&mut self, index: usize, value: u64) -> bool {
        if index >= self.len {
            return false;
        }
        // SAFETY: callers write an initialized word within the exclusively borrowed block.
        unsafe { (self.ptr as *mut u64).add(index).write(value) };
        true
    }

    pub(crate) fn binary_view_at(&self, header_word: usize) -> Option<BinaryView<'_>> {
        if header_word >= self.len || self.len - header_word < 4 {
            return None;
        }
        Some(BinaryView {
            ptr: (self.ptr as *const u64).wrapping_add(header_word) as usize,
            _owner: PhantomData,
        })
    }

    pub(crate) fn as_slice(&self) -> &[u64] {
        words_at(self.ptr as *const u64, self.len)
    }

    pub(crate) fn as_mut_slice(&mut self) -> &mut [u64] {
        words_at_mut(self.ptr as *mut u64, self.len)
    }
    pub(crate) fn atomic_load(&self, index: usize, order: Ordering) -> Option<u64> {
        Some(self.atomic(index)?.load(order))
    }

    /// Atomically stores one aligned header word.
    pub(crate) fn atomic_store(&self, index: usize, value: u64, order: Ordering) -> bool {
        let Some(word) = self.atomic(index) else {
            return false;
        };
        word.store(value, order);
        true
    }

    /// Atomically sets bits in one aligned header word and returns its previous value.
    pub(crate) fn atomic_fetch_or(&self, index: usize, value: u64, order: Ordering) -> Option<u64> {
        Some(self.atomic(index)?.fetch_or(value, order))
    }

    /// Atomically clears bits in one aligned header word and returns its previous value.
    pub(crate) fn atomic_fetch_and(
        &self,
        index: usize,
        value: u64,
        order: Ordering,
    ) -> Option<u64> {
        Some(self.atomic(index)?.fetch_and(value, order))
    }

    fn atomic(&self, index: usize) -> Option<&AtomicU64> {
        if index >= self.len {
            return None;
        }
        let ptr = (self.ptr as *const u64).wrapping_add(index);
        // SAFETY: the view is word-aligned and bounded; header words were initialized as atomics.
        Some(unsafe { &*ptr.cast::<AtomicU64>() })
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        // SAFETY: the typed block owns this live, word-aligned payload; every u64 is initialized.
        unsafe {
            std::slice::from_raw_parts(self.ptr as *const u8, self.len * std::mem::size_of::<u64>())
        }
    }

    pub(crate) fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: the typed block owns this live payload exclusively; every u64 is initialized.
        unsafe {
            std::slice::from_raw_parts_mut(
                self.ptr as *mut u8,
                self.len * std::mem::size_of::<u64>(),
            )
        }
    }
}

/// `offsetof(ErtsBinary, driver.binary)`: where the `ErlDrvBinary` (`orig_size`, `orig_bytes`)
/// of a driver `Binary` starts, from its header, so that it overlaps `Binary.orig_size`.
// Port of erts/emulator/beam/erl_binary.h (Binary2ErlDrvBinary, ErlDrvBinary2Binary), OTP-29.1.1.
pub const DRIVER_BINARY_OFFSET: usize = 3 * WORD_BYTES;

/// `ErlDrvBinary2Binary`: the `Binary` header of a pointer to its `ErlDrvBinary`.
pub fn header_of_driver_binary(driver_binary: *const u8) -> *const u64 {
    driver_binary.wrapping_sub(DRIVER_BINARY_OFFSET).cast()
}

/// `ERTS_MAGIC_BIN_DESTRUCTOR` as `erts_bin_free` calls it: the zero-count magic `Binary *`.
/// `true` (erts 1) lets `erts_bin_free` free the block; `false` (erts 0) means the destructor
/// took over the deallocation.
pub type MagicDestructorFn = fn(std::ptr::NonNull<u64>) -> bool;

/// Byte offsets of `ErtsMagicBinary` fields on 64-bit targets (erl_binary.h `struct
/// magic_binary`): `destructor`, `refn` and `alloc_type`.
const MAGIC_DESTRUCTOR_OFFSET: usize = 32;
const MAGIC_REFN_OFFSET: usize = 40;
const MAGIC_ATYPE_OFFSET: usize = 52;

/// Resize the uniquely owned Binary, leaving it live at its original address on failure.
///
/// # Safety
/// `bp` must be a live normal or driver Binary. The caller must exclusively own its
/// reference and replace any stored address if the allocation moves.
// Port of erts/emulator/beam/erl_binary.h:321 (erts_bin_realloc_fnf), OTP-29.1.1.
#[inline]
pub unsafe fn erts_bin_realloc_fnf(
    bp: NonNull<u64>,
    size: usize,
) -> Result<NonNull<u64>, AllocError> {
    // SAFETY: the caller keeps the Binary live and exclusively owns its header.
    let flags = unsafe { bp.as_ptr().read() };
    debug_assert_eq!(flags & crate::typed::BIN_FLAG_MAGIC, 0);
    let bytes = BinaryBlock::allocation_size(size, flags)?;
    let resized = erts_realloc_fnf(binary_alc_type(flags), bp.cast(), bytes)?.cast::<u64>();
    // SAFETY: the resized allocation starts with the same Binary header, with orig_size
    // at word 3, and is still exclusively owned by the caller.
    unsafe { resized.as_ptr().add(3).write(size as u64) };
    Ok(resized)
}

/// Resize the uniquely owned Binary, aborting the node on allocation failure.
///
/// # Safety
/// The caller must satisfy the requirements of [`erts_bin_realloc_fnf`].
// Port of erts/emulator/beam/erl_binary.h:350 (erts_bin_realloc), OTP-29.1.1.
#[inline]
pub unsafe fn erts_bin_realloc(bp: NonNull<u64>, size: usize) -> NonNull<u64> {
    // SAFETY: the caller guarantees the Binary is live and uniquely owned.
    match unsafe { erts_bin_realloc_fnf(bp, size) } {
        Ok(resized) => resized,
        Err(_) => {
            // SAFETY: a failed realloc leaves the original Binary and flags live.
            let flags = unsafe { bp.as_ptr().read() };
            erts_realloc_enomem(binary_alc_type(flags), size)
        }
    }
}

impl BinaryBlock {
    /// Resize the Binary while this is its unique owner (`erts_bin_realloc_fnf`).
    // Port of erts/emulator/beam/erl_binary.h:321 (erts_bin_realloc_fnf), OTP-29.1.1.
    pub fn realloc_fnf(&mut self, size: usize) -> Result<(), AllocError> {
        if self.reference_count() != 1 {
            crate::typed::allocator_abort("Cannot reallocate a binary with multiple owners");
        }
        let bp = NonNull::new(self.memory.as_mut_ptr()).expect("live binary payload");
        // SAFETY: this live Binary handle has exclusive access and its count is one.
        let resized = unsafe { erts_bin_realloc_fnf(bp, size)? };
        self.memory.reset(resized.as_ptr(), Self::HEADER_WORDS);
        Ok(())
    }
}

/// `erts_bin_release`: drop one count of the `Binary` at `bp` and free it at zero.
///
/// # Safety
/// `bp` is a live `Binary` header (ordinary, driver or magic) and the caller owns one count.
// Port of erts/emulator/beam/erl_binary.h (erts_bin_release), OTP-29.1.1.
#[inline]
pub unsafe fn erts_bin_release(bp: std::ptr::NonNull<u64>) {
    // SAFETY: the caller's count keeps the header live; `refc` is word 2 of every Binary.
    let refc = unsafe { &*bp.as_ptr().add(2).cast::<AtomicU64>() };
    // sys.h: erts_refc_dectest uses erts_atomic_dec_read_nob.
    if refc.fetch_sub(1, Ordering::Relaxed) == 1 {
        // SAFETY: the count reached zero here, so this release is the one that frees.
        unsafe { erts_bin_free(bp) }
    }
}

/// `erts_bin_free`: free a `Binary` whose count is zero. A magic binary runs its destructor
/// first, which may take over the deallocation.
///
/// # Safety
/// The count of `bp` is zero and the caller is the one entitled to free it.
// Port of erts/emulator/beam/erl_binary.h (erts_bin_free), OTP-29.1.1.
#[inline]
pub unsafe fn erts_bin_free(bp: std::ptr::NonNull<u64>) {
    // SAFETY: the zero-count header stays allocated until this call frees it.
    let flags = unsafe { bp.as_ptr().read() };
    if flags & crate::typed::BIN_FLAG_MAGIC != 0 {
        // SAFETY: a magic header stores its `MagicDestructorFn` at this offset
        // (`erts_create_magic_binary_x`); the destructor gets the disposal authority.
        let destructor = unsafe {
            bp.as_ptr()
                .cast::<u8>()
                .add(MAGIC_DESTRUCTOR_OFFSET)
                .cast::<MagicDestructorFn>()
                .read()
        };
        if !destructor(bp) {
            // The destructor took control of the deallocation.
            return;
        }
        // SAFETY: the destructor returned the authority with the payload finalized.
        unsafe { erts_magic_binary_free(bp) }
    } else if flags & crate::typed::BIN_FLAG_DRV != 0 {
        crate::typed::erts_free(crate::typed::ErtsAlcType::DRV_BINARY, bp.cast());
    } else {
        crate::typed::erts_free(crate::typed::ErtsAlcType::BINARY, bp.cast());
    }
}

/// `erts_magic_binary_free`: remove the block's reference numbers from the magic reference
/// table, then free it with its own allocation type.
///
/// # Safety
/// `bp` is a zero-count magic header whose payload has been finalized; nothing else frees it.
// Port of erts/emulator/beam/erl_binary.h (erts_magic_binary_free), OTP-29.1.1.
pub unsafe fn erts_magic_binary_free(bp: std::ptr::NonNull<u64>) {
    let base = bp.as_ptr().cast::<u8>();
    // SAFETY: the header is still allocated; `refn` and `alloc_type` are plain fields.
    let (refn, atype) = unsafe {
        (
            base.add(MAGIC_REFN_OFFSET).cast::<[u32; 3]>().read(),
            base.add(MAGIC_ATYPE_OFFSET).cast::<u32>().read(),
        )
    };
    crate::magic_ref::erts_magic_ref_remove_bin(refn);
    let alloc_type =
        crate::typed::ErtsAlcType::from_number(atype).expect("magic binary allocation type");
    crate::typed::erts_free(alloc_type, bp.cast());
}

/// Borrowed view of an erts `Binary` allocation.
// Port of erts/emulator/beam/erl_binary.h (Binary), OTP-29.1.1.
#[derive(Clone, Copy)]
pub struct BinaryView<'a> {
    ptr: usize,
    _owner: PhantomData<&'a u64>,
}

impl<'a> BinaryView<'a> {
    /// Rebuild a view from a live `Binary` header address.
    ///
    /// # Safety
    /// `header` points to a live, aligned `Binary` for `'a`. For normal and driver binaries,
    /// `orig_size` bounds the byte payload that follows the header.
    pub unsafe fn from_header(header: *const u64) -> Self {
        Self {
            ptr: header as usize,
            _owner: PhantomData,
        }
    }

    /// `erts_bin_release` of the count the caller owns on this Binary: ordinary, driver and
    /// magic Binaries alike.
    // Port of erts/emulator/beam/erl_binary.h (erts_bin_release), OTP-29.1.1.
    #[inline]
    pub fn release_count(self) {
        let header = std::ptr::NonNull::new(self.ptr as *mut u64).expect("Binary header");
        // SAFETY: the view's constructor contract keeps the header live, and releasing is
        // only asked by the owner of one count (a swept BinRef, a dropped handle).
        unsafe { erts_bin_release(header) }
    }

    /// Binary header address stored in a heap `BinRef`.
    pub fn header_ptr(&self) -> *const u64 {
        self.ptr as *const u64
    }

    /// `Binary2ErlDrvBinary`: the address of the `ErlDrvBinary` inside this Binary, which the
    /// driver ABI passes around and which reaches the same `orig_size` and bytes.
    pub fn driver_binary_ptr(&self) -> *const u8 {
        self.header_ptr()
            .cast::<u8>()
            .wrapping_add(DRIVER_BINARY_OFFSET)
    }

    /// Address of the first binary payload byte.
    pub fn bytes_ptr(&self) -> *const u8 {
        self.header_ptr().wrapping_add(4).cast()
    }

    /// Current allocated payload capacity in bytes (`Binary.orig_size`).
    pub fn capacity(&self) -> Option<usize> {
        Some(self.load(3, Ordering::Relaxed)? as usize)
    }

    /// Apparent payload size in bytes (`Binary.intern.apparent_size`).
    pub fn apparent_size(&self) -> Option<usize> {
        Some(self.load(1, Ordering::Relaxed)? as usize)
    }

    /// Current logical size in bytes.
    pub fn len(&self) -> Option<usize> {
        self.apparent_size()
    }

    /// Whether the apparent payload size is zero.
    pub fn is_empty(&self) -> bool {
        self.len() == Some(0)
    }

    /// Binary flags from `Binary.intern.flags`.
    pub fn flags(&self) -> Option<u64> {
        self.load(0, Ordering::Relaxed)
    }

    /// Whether all bits in `flags` are set in the binary header.
    pub fn has_flags(&self, flags: u64) -> bool {
        self.flags().is_some_and(|current| current & flags == flags)
    }

    /// Clear binary flags with a plain read-modify-write, as `refc_binary->intern.flags = 0`.
    ///
    /// Only the owner of the writable Binary edits `WRITABLE`/`ACTIVE_WRITER`, so erts takes no
    /// lock-prefixed RMW here.
    // Port of erts/emulator/beam/erl_bits.c:2066 (`erts_pin_writable_binary`), OTP-29.1.1.
    pub fn clear_flags(&self, flags: u64) -> bool {
        match self.load(0, Ordering::Relaxed) {
            Some(current) => self.store(0, current & !flags, Ordering::Relaxed),
            None => false,
        }
    }

    /// Set binary flags with a plain read-modify-write, as `binp->intern.flags |= ...`.
    // Port of erts/emulator/beam/erl_bits.c:1813 (`erts_bs_append_checked`), OTP-29.1.1.
    pub fn set_flags(&self, flags: u64) -> bool {
        match self.load(0, Ordering::Relaxed) {
            Some(current) => self.store(0, current | flags, Ordering::Relaxed),
            None => false,
        }
    }

    /// Replace the apparent binary size.
    pub fn set_apparent_size(&self, size: usize) -> bool {
        self.store(1, size as u64, Ordering::Relaxed)
    }

    /// Mutably borrow the payload when this is its only erts reference.
    pub fn bytes_mut_unique(&self, len: usize) -> Option<&'a mut [u8]> {
        if self.load(2, Ordering::Relaxed)? != 1 || len > self.payload_capacity()? {
            return None;
        }
        // SAFETY: a refcount of one grants the caller exclusive access to this binary payload.
        Some(unsafe { std::slice::from_raw_parts_mut(self.bytes_ptr().cast_mut(), len) })
    }

    /// Read one atomic binary-header word.
    pub fn load(&self, index: usize, order: Ordering) -> Option<u64> {
        Some(self.atomic(index)?.load(order))
    }

    /// Store one atomic binary-header word.
    pub fn store(&self, index: usize, value: u64, order: Ordering) -> bool {
        let Some(word) = self.atomic(index) else {
            return false;
        };
        word.store(value, order);
        true
    }

    /// Add to one atomic binary-header word.
    pub fn fetch_add(&self, index: usize, value: u64, order: Ordering) -> Option<u64> {
        Some(self.atomic(index)?.fetch_add(value, order))
    }

    /// Subtract from one atomic binary-header word.
    pub fn fetch_sub(&self, index: usize, value: u64, order: Ordering) -> Option<u64> {
        Some(self.atomic(index)?.fetch_sub(value, order))
    }

    /// Set bits in one atomic binary-header word.
    pub fn fetch_or(&self, index: usize, value: u64, order: Ordering) -> Option<u64> {
        Some(self.atomic(index)?.fetch_or(value, order))
    }

    /// Clear bits in one atomic binary-header word.
    pub fn fetch_and(&self, index: usize, value: u64, order: Ordering) -> Option<u64> {
        Some(self.atomic(index)?.fetch_and(value, order))
    }

    /// Shared view of initialized binary payload bytes.
    pub fn bytes(&self, len: usize) -> Option<&'a [u8]> {
        if len > self.payload_capacity()? {
            return None;
        }
        // SAFETY: the constructor's contract keeps the header and `len` payload bytes live.
        Some(unsafe { std::slice::from_raw_parts(self.bytes_ptr(), len) })
    }

    fn payload_capacity(&self) -> Option<usize> {
        if self.has_flags(crate::typed::BIN_FLAG_MAGIC) {
            Some(0)
        } else {
            self.capacity()
        }
    }

    fn atomic(&self, index: usize) -> Option<&AtomicU64> {
        if index >= 4 {
            return None;
        }
        let ptr = self.header_ptr().wrapping_add(index);
        // SAFETY: the constructor guarantees an aligned live header; fields are initialized atomics.
        Some(unsafe { &*ptr.cast::<AtomicU64>() })
    }
}

/// An owned `Binary *`. The Binary's embedded refcount keeps its allocation alive.
// Port of erts/emulator/beam/erl_binary.h (Binary, erts_bin_release), OTP-29.1.1.
#[repr(transparent)]
pub struct OwnedBinaryRef(std::ptr::NonNull<u64>);

const _: () = assert!(size_of::<Option<OwnedBinaryRef>>() == size_of::<*const u64>());

// SAFETY: the retained count may be transferred between the same threads as the Binary.
unsafe impl Send for OwnedBinaryRef {}
// SAFETY: a shared handle keeps the Binary live and updates its refcount atomically.
unsafe impl Sync for OwnedBinaryRef {}

impl OwnedBinaryRef {
    pub(crate) fn from_owned_view(view: BinaryView<'_>) -> Self {
        // SAFETY: the view names a live Binary. The caller transfers its count to this handle.
        unsafe { Self::from_raw_held(view.header_ptr()) }
    }

    /// Take over one count the caller already holds on the `Binary` at `header`: the
    /// `erts_refc_inc` before `erts_wrap_refc_bitstring` was made by the caller.
    ///
    /// # Safety
    /// `header` is a live ordinary, driver or magic `Binary` with one count owned by the caller.
    pub unsafe fn from_raw_held(header: *const u64) -> Self {
        // SAFETY: a live Binary with a count held by the caller has a non-null header.
        Self(unsafe { std::ptr::NonNull::new_unchecked(header.cast_mut()) })
    }

    /// `erts_refc_inc(&bin->intern.refc, 2)`: one more count on the `Binary` a live BinRef
    /// names, owned by the returned reference. The live BinRef already holds a count, so the
    /// increment cannot meet a released Binary.
    ///
    /// # Safety
    /// `header` is a live ordinary, driver or magic `Binary` that a live BinRef retains.
    // Port of erts/emulator/beam/copy.c (copy_struct_x, copy_shallow_x, copy_shared_perform:
    // the BIN_REF case), OTP-29.1.1.
    #[inline]
    pub unsafe fn inc_from_header(header: *const u64) -> Self {
        // SAFETY: the caller supplies a live Binary header; word two is `intern.refc`.
        let refc = unsafe { &*header.add(2).cast::<AtomicU64>() };
        let previous = refc.fetch_add(1, Ordering::Relaxed);
        debug_assert!(previous >= 1, "erts_refc_inc on a released Binary");
        // SAFETY: the count taken above is owned by the returned reference.
        unsafe { Self::from_raw_held(header) }
    }

    /// Give up this count without releasing it: the `Binary*` a NIF `ref_bin`, an I/O vector
    /// entry or a queue element holds. [`Self::from_raw_held`] takes it back.
    pub fn into_raw(self) -> *const u64 {
        let header = self.header_ptr();
        std::mem::forget(self);
        header
    }

    /// Retain one reference to a binary view and own its eventual release.
    pub fn retain(view: BinaryView<'_>) -> Self {
        // SAFETY: a live Binary backs the view for the duration of the increment.
        unsafe { Self::inc_from_header(view.header_ptr()) }
    }

    /// `len` payload bytes from `offset`, valid while this reference is held (the refcount
    /// keeps the Binary allocated). `None` when the range lies outside the allocation.
    // Port of erts/emulator/beam/erl_driver.h (ErlIOVec.iov of a refc binary in binv), OTP-29.1.1.
    pub fn payload(&self, offset: usize, len: usize) -> Option<&[u8]> {
        let all = self.view().bytes(offset.checked_add(len)?)?;
        Some(&all[offset..])
    }

    /// Address of the first payload byte, to place a slice of the Binary inside it.
    pub fn payload_ptr(&self) -> *const u8 {
        self.view().bytes_ptr()
    }

    /// Whether the Binary is writable and so may be modified or reallocated.
    pub fn is_writable(&self) -> bool {
        self.view().has_flags(BIN_FLAG_WRITABLE)
    }

    /// The retained Binary's header and payload.
    pub fn view(&self) -> BinaryView<'_> {
        BinaryView {
            ptr: self.0.as_ptr() as usize,
            _owner: PhantomData,
        }
    }

    /// Header address of the retained Binary.
    pub fn header_ptr(&self) -> *const u64 {
        self.0.as_ptr()
    }

    /// Binary header flags.
    pub fn flags(&self) -> Option<u64> {
        self.view().flags()
    }

    /// Binary's allocated payload capacity.
    pub fn capacity(&self) -> Option<usize> {
        self.view().capacity()
    }

    /// Current erts reference count for this Binary.
    pub fn ref_count(&self) -> Option<usize> {
        self.view()
            .load(2, Ordering::Relaxed)
            .map(|count| count as usize)
    }
}

impl Clone for OwnedBinaryRef {
    // Port of erts/emulator/beam/erl_binary.h (`Binary.intern.refc`), OTP-29.1.1.
    fn clone(&self) -> Self {
        Self::retain(self.view())
    }
}

impl Drop for OwnedBinaryRef {
    fn drop(&mut self) {
        // Port of erts/emulator/beam/erl_binary.h:390 (erts_bin_release), OTP-29.1.1.
        // SAFETY: this handle owns one count. Reallocations of an exclusive BinRef change
        // its own pointer after this handle has given up ownership via `into_raw`.
        unsafe { erts_bin_release(self.0) }
    }
}

/// Words of a live, aligned payload that outlives `'a`.
pub(crate) fn words_at<'a>(ptr: *const u64, len: usize) -> &'a [u64] {
    // SAFETY: callers pass a live, aligned payload of `len` words that outlives `'a`.
    unsafe { std::slice::from_raw_parts(ptr, len) }
}

/// Exclusive words of a live, aligned payload for `'a`.
pub(crate) fn words_at_mut<'a>(ptr: *mut u64, len: usize) -> &'a mut [u64] {
    // SAFETY: callers pass a live, aligned payload of `len` words and exclusive access for `'a`.
    unsafe { std::slice::from_raw_parts_mut(ptr, len) }
}

/// Values `sys_alloc_stat` reports after `sys_alloc_opt` of erts `utils.c`.
// Port of erts/emulator/beam/sys.h (`SysAllocStat`), OTP-29.1.1.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SysAllocStat {
    /// `M_TRIM_THRESHOLD` in bytes, or -1 when `mallopt` is unavailable or refused it.
    pub trim_threshold: i32,
    /// `M_TOP_PAD` in bytes, or -1 when `mallopt` is unavailable or refused it.
    pub top_pad: i32,
}

/// `erts_init_utils_mem`: the mallopt-backed tunables start unknown.
static TRIM_THRESHOLD: AtomicI32 = AtomicI32::new(-1);
static TOP_PAD: AtomicI32 = AtomicI32::new(-1);

/// Default `+MYtt` (`ERTS_DEFAULT_TRIM_THRESHOLD`).
// Port of erts/emulator/beam/sys.h:940, OTP-29.1.1.
pub const ERTS_DEFAULT_TRIM_THRESHOLD: i32 = 128 * 1024;
/// Default `+MYtp` (`ERTS_DEFAULT_TOP_PAD`).
// Port of erts/emulator/beam/sys.h:941, OTP-29.1.1.
pub const ERTS_DEFAULT_TOP_PAD: i32 = 0;

/// `sys_alloc_stat` of utils.c: the last values `sys_alloc_opt` stored.
// Port of erts/emulator/beam/utils.c:3159 (`sys_alloc_stat`), OTP-29.1.1.
pub fn sys_alloc_stat() -> SysAllocStat {
    apply_default_sys_alloc_opts();
    SysAllocStat {
        trim_threshold: TRIM_THRESHOLD.load(Ordering::Relaxed),
        top_pad: TOP_PAD.load(Ordering::Relaxed),
    }
}

/// `erts_alloc_init` applies the configured trim threshold and top pad through `sys_alloc_opt`.
// Port of erts/emulator/beam/erl_alloc.c:799-800, OTP-29.1.1.
pub(crate) fn apply_sys_alloc_opts(trim_threshold: i32, top_pad: i32) {
    let _ = sys_alloc_opt(SysAllocOpt::TrimThreshold, trim_threshold);
    let _ = sys_alloc_opt(SysAllocOpt::TopPad, top_pad);
}

/// `erts_alloc_init` applies the default trim threshold and top pad through `sys_alloc_opt`.
// Port of erts/emulator/beam/erl_alloc.c:799-800, OTP-29.1.1.
pub fn apply_default_sys_alloc_opts() {
    if TRIM_THRESHOLD.load(Ordering::Relaxed) >= 0 || TOP_PAD.load(Ordering::Relaxed) >= 0 {
        return;
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        apply_sys_alloc_opts(ERTS_DEFAULT_TRIM_THRESHOLD, ERTS_DEFAULT_TOP_PAD);
    });
}

/// `SYS_ALLOC_OPT_*` keys of utils.c `sys_alloc_opt`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SysAllocOpt {
    TrimThreshold,
    TopPad,
}

/// `sys_alloc_opt` of utils.c: `mallopt` on glibc, then remember the value.
// Port of erts/emulator/beam/utils.c:3105-3156, OTP-29.1.1.
fn sys_alloc_opt(opt: SysAllocOpt, value: i32) -> bool {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        let key = match opt {
            SysAllocOpt::TrimThreshold => libc::M_TRIM_THRESHOLD,
            SysAllocOpt::TopPad => libc::M_TOP_PAD,
        };
        // SAFETY: `mallopt` only updates glibc malloc tunables; erts passes these same
        // `M_TRIM_THRESHOLD` / `M_TOP_PAD` keys from `erts_alloc_init`.
        if unsafe { libc::mallopt(key, value) } == 0 {
            return false;
        }
        match opt {
            SysAllocOpt::TrimThreshold => TRIM_THRESHOLD.store(value, Ordering::Relaxed),
            SysAllocOpt::TopPad => TOP_PAD.store(value, Ordering::Relaxed),
        }
        true
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    {
        let _ = (opt, value);
        false
    }
}

/// A system page size in bytes on the current host.
pub fn page_size() -> usize {
    // SAFETY: sysconf is a pure query and requires no pointer arguments.
    let value = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if value <= 0 { 4096 } else { value as usize }
}

/// `erts_alloc(type, size)` for erl_thr_progress.c, which sits in `arinsal_thr_progress`
/// below this crate and calls it through its `extern "Rust"` declaration.
// Port of erts/emulator/beam/erl_alloc.h (erts_alloc), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_alloc(
    type_: arinsal_thr_progress::raw::ErtsAlcType_t,
    size: usize,
) -> std::ptr::NonNull<std::ffi::c_void> {
    let allocation_type = crate::typed::ErtsAlcType::from_type_value(type_);
    crate::typed::erts_alloc_fnf(allocation_type, size)
        .unwrap_or_else(|_| crate::typed::erts_alloc_enomem(allocation_type, size))
        .cast()
}
const _: arinsal_thr_progress::raw::ErtsAllocFn = erts_alloc;

/// `erts_free(type, ptr)` for erl_thr_progress.c (see [`erts_alloc`]).
///
/// # Safety
/// `ptr` came from [`erts_alloc`] with the same `type_` and is not used again.
// Port of erts/emulator/beam/erl_alloc.h (erts_free), OTP-29.1.1.
#[unsafe(no_mangle)]
pub unsafe extern "Rust" fn erts_free(
    type_: arinsal_thr_progress::raw::ErtsAlcType_t,
    ptr: std::ptr::NonNull<std::ffi::c_void>,
) {
    crate::typed::erts_free(
        crate::typed::ErtsAlcType::from_type_value(type_),
        ptr.cast(),
    );
}
const _: arinsal_thr_progress::raw::ErtsFreeFn = erts_free;
