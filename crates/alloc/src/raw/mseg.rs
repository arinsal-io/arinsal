//! Port of erts/emulator/sys/common/erl_mseg.c (ErtsMsegAllctr_t, ErtsAlgndMsegAllctr_t,
//! aligned_mseg_allctr, ERTS_MSEG_ALLCTR_IX, ERTS_MSEG_LOCK/ERTS_MSEG_UNLOCK), OTP-29.1.1.

use crate::ethread::ErtsMtx;
use crate::mseg::ErtsMsegAllctrState;
use std::cell::UnsafeCell;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// `ErtsMsegAllctr_t`: `is_thread_safe` and `mtx`, read before the lock is taken; every other
/// field is behind `ERTS_MSEG_LOCK` (or owned by the scheduler of index `ix`).
pub(crate) struct ErtsMsegAllctr {
    is_thread_safe: bool,
    mtx: ErtsMtx,
    state: UnsafeCell<ErtsMsegAllctrState>,
}

// SAFETY: `state` is reached only through [`with_mseg_allctr`]: under `mtx` for a thread-safe
// instance, by the scheduler owning its index otherwise (`ERTS_DBG_MA_CHK_THR_ACCESS`).
unsafe impl Sync for ErtsMsegAllctr {}

/// `sizeof(ErtsAlgndMsegAllctr_t)`: `ErtsMsegAllctr_t` in a union with
/// `char align__[ERTS_ALC_CACHE_LINE_ALIGN_SIZE(sizeof(ErtsMsegAllctr_t))]`.
const ALGND_MSEG_ALLCTR_SIZE: usize =
    crate::typed::erts_alc_cache_line_align_size(size_of::<ErtsMsegAllctr>());

const _: () = assert!(align_of::<ErtsMsegAllctr>() <= crate::typed::ERTS_CACHE_LINE_SIZE);

/// `aligned_mseg_allctr`: the cache-line aligned `ErtsAlgndMsegAllctr_t` array.
static ALIGNED_MSEG_ALLCTR: AtomicUsize = AtomicUsize::new(0);
/// `no_mseg_allocators`.
static NO_MSEG_ALLOCATORS: AtomicUsize = AtomicUsize::new(0);

/// The `ErtsAlgndMsegAllctr_t` array of `erts_mseg_init`: `no` instances in one `malloc` block
/// rounded up to a cache line, never freed; instance `i` is `init(i)`. Thread-safe instances
/// get their `erts_mtx_init`.
// Port of erts/emulator/sys/common/erl_mseg.c (erts_mseg_init), OTP-29.1.1.
pub(crate) fn aligned_mseg_allctr_init(
    no: usize,
    mut init: impl FnMut(usize) -> (bool, ErtsMsegAllctrState),
) {
    use crate::typed::ERTS_CACHE_LINE_SIZE;
    assert_eq!(ALIGNED_MSEG_ALLCTR.load(Relaxed), 0, "erts_mseg_init ran");
    let block = crate::raw::erts_sys_alloc(ALGND_MSEG_ALLCTR_SIZE * no + ERTS_CACHE_LINE_SIZE - 1);
    assert!(!block.is_null(), "erts_mseg_init: out of memory");
    let mut x = block.expose_provenance();
    if x & (ERTS_CACHE_LINE_SIZE - 1) != 0 {
        x = (x & !(ERTS_CACHE_LINE_SIZE - 1)) + ERTS_CACHE_LINE_SIZE;
    }
    for i in 0..no {
        let (is_thread_safe, state) = init(i);
        let ma =
            std::ptr::with_exposed_provenance_mut::<ErtsMsegAllctr>(x + i * ALGND_MSEG_ALLCTR_SIZE);
        // SAFETY: slot `i` lies inside the block allocated above (`no` slots of
        // `ALGND_MSEG_ALLCTR_SIZE` after the cache-line round-up) and is cache-line aligned;
        // nothing reads it before `ALIGNED_MSEG_ALLCTR` is published below.
        unsafe {
            ma.write(ErtsMsegAllctr {
                is_thread_safe,
                mtx: ErtsMtx::new(),
                state: UnsafeCell::new(state),
            })
        };
    }
    NO_MSEG_ALLOCATORS.store(no, Relaxed);
    ALIGNED_MSEG_ALLCTR.store(x, Relaxed);
}

/// The instances whose cache the aux work thread `ix` checks: its own if it is a scheduler. The
/// aux thread (0) checks all that belong to no scheduler: instance 0 and those of the dirty
/// schedulers, which follow the instances of the schedulers.
// Beyond erts, which never checks the caches of the dirty alloc instances
// (docs/runtime/segment-cache.md).
pub(crate) fn mseg_allctrs_checked_by(ix: usize) -> impl Iterator<Item = &'static ErtsMsegAllctr> {
    let others = if ix == 0 {
        1..NO_MSEG_ALLOCATORS.load(Relaxed)
    } else {
        0..0
    };
    std::iter::once(ix)
        .chain(others)
        .map(erts_mseg_allctr_ix)
        .filter(move |ma| ix != 0 || ma.is_thread_safe)
}

/// `ERTS_MSEG_ALLCTR_IX(IX)`.
#[inline]
pub(crate) fn erts_mseg_allctr_ix(ix: usize) -> &'static ErtsMsegAllctr {
    let base = ALIGNED_MSEG_ALLCTR.load(Relaxed);
    assert!(base != 0 && ix < NO_MSEG_ALLOCATORS.load(Relaxed));
    // SAFETY: `aligned_mseg_allctr_init` wrote instance `ix` at this address and the array is
    // never freed or moved.
    unsafe {
        &*std::ptr::with_exposed_provenance::<ErtsMsegAllctr>(base + ix * ALGND_MSEG_ALLCTR_SIZE)
    }
}

/// `ERTS_MSEG_LOCK(ma)`, `f` on the instance, `ERTS_MSEG_UNLOCK(ma)`.
#[inline]
pub(crate) fn with_mseg_allctr<R>(
    ma: &'static ErtsMsegAllctr,
    f: impl FnOnce(&mut ErtsMsegAllctrState) -> R,
) -> R {
    let _lock = ma.is_thread_safe.then(|| Pin::static_ref(&ma.mtx).lock());
    // SAFETY: a thread-safe instance is only touched under its `mtx`, held above; the others
    // only by the scheduler of their index, the caller (erl_mseg.c ERTS_DBG_MA_CHK_THR_ACCESS).
    // mseg never reenters itself while `f` runs.
    f(unsafe { &mut *ma.state.get() })
}
