//! Port of erts/emulator/beam/erl_io_queue.c and erl_io_queue.h (`ErtsIOQueue`,
//! `erts_ioq_init`, `erts_ioq_clear`, `erts_ioq_enqv`, `erts_ioq_pushqv`, `erts_ioq_deq`,
//! `erts_ioq_peekqv`, `erts_ioq_peekq`, `expandq`, `skip`), OTP-29.1.1.
//!
//! One queue serves driver ports (`driver_enq*`, io.c) and NIF queues (`enif_ioq_*`,
//! erl_nif.c). Its `SysIOVec` and `Binary*` arrays and the pointers between them are raw
//! as in erts: the arrays are handed out by `peekq`/`peekqv`, and the queue's own storage
//! `v_small`/`b_small` is addressed by `v_start`/`b_start`, so the record is pinned.

use std::ffi::{c_int, c_void};
use std::marker::PhantomPinned;
use std::mem::{MaybeUninit, size_of};
use std::pin::Pin;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU64, Ordering};

use arinsal_alloc::raw::{DRIVER_BINARY_OFFSET, erts_bin_release, header_of_driver_binary};
use arinsal_alloc::typed::{BinaryBlock, ErtsAlcType, erts_alloc_fnf, erts_free};

/// `ERTS_SMALL_IO_QUEUE`.
pub const ERTS_SMALL_IO_QUEUE: usize = 5;

/// `Binary.orig_bytes` and `ErlDrvBinary.orig_bytes`: the payload follows four header words.
const ORIG_BYTES_OFFSET: usize = 4 * size_of::<u64>();

/// `SysIOVec` (`struct iovec` on Unix).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SysIOVec {
    /// `iov_base`.
    pub iov_base: *mut c_void,
    /// `iov_len`.
    pub iov_len: usize,
}

const EMPTY_IOV: SysIOVec = SysIOVec {
    iov_base: ptr::null_mut(),
    iov_len: 0,
};

/// `ErtsIOQBinary`: an `ErlDrvBinary` for a driver queue, a `Binary` for a NIF queue.
#[repr(C)]
pub struct ErtsIOQBinary {
    _opaque: [u8; 0],
}

/// `ErtsIOVecCommon`: the leading fields `ErlIOVec` and `ErlNifIOVec` share.
///
/// The pointers are the caller's promise, as every `ErlIOVec` of the driver API: `iov` and
/// `binv` name `vsize` entries that stay valid for the call.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ErtsIOVec {
    /// `vsize` (driver) or `iovcnt` (NIF).
    pub vsize: c_int,
    /// Total size in bytes.
    pub size: usize,
    /// Segments.
    pub iov: *mut SysIOVec,
    /// Binary owning each segment, or NULL.
    pub binv: *mut *mut ErtsIOQBinary,
}

/// `ErtsIOQueue`: head/tail are the data in the queue, start/end the edges of the allocated
/// arrays, `*_small` the storage used while fewer than `ERTS_SMALL_IO_QUEUE` elements fit.
#[repr(C)]
pub struct ErtsIOQueue {
    alct: ErtsAlcType,
    driver: bool,
    /// Total size in bytes.
    pub size: usize,
    v_start: *mut SysIOVec,
    v_end: *mut SysIOVec,
    /// First queued element.
    pub v_head: *mut SysIOVec,
    /// One past the last queued element.
    pub v_tail: *mut SysIOVec,
    v_small: [SysIOVec; ERTS_SMALL_IO_QUEUE],
    b_start: *mut *mut ErtsIOQBinary,
    b_end: *mut *mut ErtsIOQBinary,
    /// The Binary of the first queued element.
    pub b_head: *mut *mut ErtsIOQBinary,
    b_tail: *mut *mut ErtsIOQBinary,
    b_small: [*mut ErtsIOQBinary; ERTS_SMALL_IO_QUEUE],
    _pinned: PhantomPinned,
}

// SAFETY: the queue owns its arrays and holds counts on the Binaries it names; both are
// released from whichever thread owns the queue (the port lock or the NIF's own sync).
unsafe impl Send for ErtsIOQueue {}

/// Elements between two pointers into one array.
fn count<T>(hi: *mut T, lo: *mut T) -> usize {
    (hi as usize).wrapping_sub(lo as usize) / size_of::<T>()
}

/// `Binary2ErlDrvBinary` or the `Binary` itself: the header word pointer of `b`.
fn header(b: *mut ErtsIOQBinary, driver: bool) -> NonNull<u64> {
    let header = if driver {
        header_of_driver_binary(b.cast::<u8>()).cast_mut()
    } else {
        b.cast::<u64>()
    };
    NonNull::new(header).expect("a queued Binary is not NULL")
}

/// `driver_free_binary` or `erts_refc_dectest` and `erts_bin_free`: one count off `b`.
fn free_binary(b: *mut ErtsIOQBinary, driver: bool) {
    // SAFETY: the queue holds one count on `b`, which names a live Binary.
    unsafe { erts_bin_release(header(b, driver)) }
}

/// `driver_binary_inc_refc` or `erts_refc_inc(&b->nif.intern.refc, 1)`.
fn inc_refc(b: *mut ErtsIOQBinary, driver: bool) {
    // SAFETY: `b` names a live Binary and `refc` is word 2 of every Binary header.
    let refc = unsafe { &*header(b, driver).as_ptr().add(2).cast::<AtomicU64>() };
    refc.fetch_add(1, Ordering::Relaxed);
}

/// `alloc_binary`: a Binary of `size` bytes holding a copy of `source`, and the address of
/// its bytes.
fn alloc_binary(
    size: usize,
    source: *const c_void,
    driver: bool,
) -> Option<(*mut ErtsIOQBinary, *mut c_void)> {
    // `driver_alloc_binary` and `erts_bin_nrml_alloc`: both start with one count.
    let block = if driver {
        BinaryBlock::drv_alloc_fnf(size)
    } else {
        BinaryBlock::new_fnf(size, 0, size)
    }
    .ok()?;
    let header = block.into_raw().cast_mut();
    let bin = if driver {
        header.cast::<u8>().wrapping_add(DRIVER_BINARY_OFFSET)
    } else {
        header.cast::<u8>()
    };
    let bytes = header.cast::<u8>().wrapping_add(ORIG_BYTES_OFFSET);
    // SAFETY: the new Binary holds `size` bytes and `source` is readable for `size` bytes.
    unsafe { ptr::copy_nonoverlapping(source.cast::<u8>(), bytes, size) };
    Some((bin.cast(), bytes.cast()))
}

impl ErtsIOQueue {
    /// `erts_ioq_init` on a record of the caller's, which must not move afterwards.
    pub fn init(place: &mut MaybeUninit<Self>, alct: ErtsAlcType, driver: bool) -> Pin<&mut Self> {
        let q = place.write(Self {
            alct,
            driver,
            size: 0,
            v_start: ptr::null_mut(),
            v_end: ptr::null_mut(),
            v_head: ptr::null_mut(),
            v_tail: ptr::null_mut(),
            v_small: [EMPTY_IOV; ERTS_SMALL_IO_QUEUE],
            b_start: ptr::null_mut(),
            b_end: ptr::null_mut(),
            b_head: ptr::null_mut(),
            b_tail: ptr::null_mut(),
            b_small: [ptr::null_mut(); ERTS_SMALL_IO_QUEUE],
            _pinned: PhantomPinned,
        });
        let v_small = q.v_small.as_mut_ptr();
        let b_small = q.b_small.as_mut_ptr();
        q.v_head = v_small;
        q.v_tail = v_small;
        q.v_start = v_small;
        q.v_end = v_small.wrapping_add(ERTS_SMALL_IO_QUEUE);
        q.b_head = b_small;
        q.b_tail = b_small;
        q.b_start = b_small;
        q.b_end = b_small.wrapping_add(ERTS_SMALL_IO_QUEUE);
        // SAFETY: the record is initialized above and the caller keeps it in place.
        unsafe { Pin::new_unchecked(q) }
    }

    /// A queue in its own allocation, the record `prt->ioq` that erts embeds in the port.
    pub fn boxed(alct: ErtsAlcType, driver: bool) -> Pin<Box<Self>> {
        let mut place = Box::<Self>::new_uninit();
        Self::init(&mut place, alct, driver);
        // SAFETY: `init` initialized the record; the Box keeps it at one address.
        Box::into_pin(unsafe { place.assume_init() })
    }

    /// The record for in-place updates; no function here moves it out.
    fn record(self: Pin<&mut Self>) -> &mut Self {
        // SAFETY: nothing moves out of the record.
        unsafe { self.get_unchecked_mut() }
    }

    /// `erts_ioq_size`.
    pub fn size(&self) -> usize {
        self.size
    }

    /// `erts_ioq_clear`: free the arrays and the Binaries still queued. The queue is empty
    /// of storage afterwards, as in erts.
    pub fn clear(self: Pin<&mut Self>) {
        let q = self.record();
        let v_small = q.v_small.as_mut_ptr();
        let b_small = q.b_small.as_mut_ptr();
        if q.v_start != v_small
            && let Some(start) = NonNull::new(q.v_start.cast::<u8>())
        {
            erts_free(q.alct, start);
        }
        let mut binp = q.b_head;
        while binp < q.b_tail {
            // SAFETY: `binp` lies in `b_head..b_tail`, the queued elements.
            let b = unsafe { *binp };
            if !b.is_null() {
                free_binary(b, q.driver);
            }
            binp = binp.wrapping_add(1);
        }
        if q.b_start != b_small
            && let Some(start) = NonNull::new(q.b_start.cast::<u8>())
        {
            erts_free(q.alct, start);
        }
        q.v_start = ptr::null_mut();
        q.v_end = ptr::null_mut();
        q.v_head = ptr::null_mut();
        q.v_tail = ptr::null_mut();
        q.b_start = ptr::null_mut();
        q.b_end = ptr::null_mut();
        q.b_head = ptr::null_mut();
        q.b_tail = ptr::null_mut();
        q.size = 0;
    }

    /// `expandq`: room for `n` elements in the tail (`tail`) or in the head. `false` is
    /// out of memory.
    fn expandq(&mut self, n: usize, tail: bool) -> bool {
        let h_sz = count(self.v_head, self.v_start); // room before head
        let t_sz = count(self.v_end, self.v_tail); // room after tail
        let q_sz = count(self.v_tail, self.v_head); // occupied
        let v_small = self.v_small.as_mut_ptr();
        let b_small = self.b_small.as_mut_ptr();

        // Do we need to expand the tail (or the head)?
        if (tail && n <= t_sz) || (!tail && n <= h_sz) {
            return true;
        } else if n > h_sz + t_sz {
            // We may get a little extra but it is ok.
            let nvsz = count(self.v_end, self.v_start) + n;
            let Ok(niov) = erts_alloc_fnf(self.alct, nvsz * size_of::<SysIOVec>()) else {
                return false;
            };
            let Ok(nbinv) = erts_alloc_fnf(self.alct, nvsz * size_of::<*mut ErtsIOQBinary>())
            else {
                erts_free(self.alct, niov);
                return false;
            };
            let niov = niov.as_ptr().cast::<SysIOVec>();
            let nbinv = nbinv.as_ptr().cast::<*mut ErtsIOQBinary>();
            // SAFETY: `head..head+q_sz` are the queued elements of the old arrays, the new
            // arrays hold `nvsz >= q_sz` elements, and old and new do not overlap.
            unsafe {
                let (voff, boff) = if tail {
                    (0, 0)
                } else {
                    (nvsz - q_sz, nvsz - q_sz)
                };
                ptr::copy_nonoverlapping(self.v_head, niov.add(voff), q_sz);
                ptr::copy_nonoverlapping(self.b_head, nbinv.add(boff), q_sz);
            }
            if self.v_start != v_small
                && let Some(start) = NonNull::new(self.v_start.cast::<u8>())
            {
                erts_free(self.alct, start);
            }
            if self.b_start != b_small
                && let Some(start) = NonNull::new(self.b_start.cast::<u8>())
            {
                erts_free(self.alct, start);
            }
            self.v_start = niov;
            self.v_end = niov.wrapping_add(nvsz);
            self.b_start = nbinv;
            self.b_end = nbinv.wrapping_add(nvsz);
            if tail {
                self.v_head = self.v_start;
                self.v_tail = self.v_head.wrapping_add(q_sz);
                self.b_head = self.b_start;
                self.b_tail = self.b_head.wrapping_add(q_sz);
            } else {
                self.v_tail = self.v_end;
                self.v_head = self.v_tail.wrapping_sub(q_sz);
                self.b_tail = self.b_end;
                self.b_head = self.b_tail.wrapping_sub(q_sz);
            }
        } else if tail {
            // Move to the beginning to make room in the tail.
            // SAFETY: the queued elements and the destination are inside the arrays.
            unsafe {
                ptr::copy(self.v_head, self.v_start, q_sz);
                ptr::copy(self.b_head, self.b_start, q_sz);
            }
            self.v_head = self.v_start;
            self.v_tail = self.v_head.wrapping_add(q_sz);
            self.b_head = self.b_start;
            self.b_tail = self.b_head.wrapping_add(q_sz);
        } else {
            // Move to the end to make room.
            // SAFETY: as above.
            unsafe {
                ptr::copy(self.v_head, self.v_end.wrapping_sub(q_sz), q_sz);
                ptr::copy(self.b_head, self.b_end.wrapping_sub(q_sz), q_sz);
            }
            self.v_tail = self.v_end;
            self.v_head = self.v_tail.wrapping_sub(q_sz);
            self.b_tail = self.b_end;
            self.b_head = self.b_tail.wrapping_sub(q_sz);
        }
        true
    }

    /// `erts_ioq_enqv`: put the elements of `eiov` after the first `skipbytes` bytes at the
    /// tail, referencing their Binaries. `-1` on failure.
    pub fn enqv(self: Pin<&mut Self>, eiov: ErtsIOVec, skipbytes: usize) -> c_int {
        let q = self.record();
        let size = eiov.size.wrapping_sub(skipbytes);
        if eiov.size <= skipbytes {
            return 0;
        }
        let Some((mut iov, mut binv, n)) = skip(eiov, skipbytes) else {
            return -1;
        };
        if count(q.v_end, q.v_tail) <= n && !q.expandq(n, true) {
            return -1;
        }
        // Queue and reference all binaries (remove zero length items).
        for _ in 0..n {
            // SAFETY: `iov` and `binv` walk the `n` remaining entries of the caller's vector;
            // `v_tail`/`b_tail` have room for `n` more elements after `expandq`.
            unsafe {
                let len = (*iov).iov_len;
                if len > 0 {
                    let mut b = *binv;
                    if b.is_null() {
                        // Special case: create the binary.
                        let Some((nb, base)) = alloc_binary(len, (*iov).iov_base, q.driver) else {
                            return -1;
                        };
                        b = nb;
                        (*q.v_tail).iov_base = base;
                    } else {
                        inc_refc(b, q.driver);
                        *q.v_tail = *iov;
                    }
                    *q.b_tail = b;
                    q.b_tail = q.b_tail.add(1);
                    (*q.v_tail).iov_len = len;
                    q.v_tail = q.v_tail.add(1);
                }
                iov = iov.add(1);
                binv = binv.add(1);
            }
        }
        q.size += size; // update total size in queue
        0
    }

    /// `erts_ioq_pushqv`: as [`Self::enqv`] but at the head. `-1` on failure.
    pub fn pushqv(self: Pin<&mut Self>, vec: ErtsIOVec, skipbytes: usize) -> c_int {
        let q = self.record();
        let size = vec.size.wrapping_sub(skipbytes);
        if vec.size <= skipbytes {
            return 0;
        }
        let Some((iov, binv, n)) = skip(vec, skipbytes) else {
            return -1;
        };
        if count(q.v_head, q.v_start) < n && !q.expandq(n, false) {
            return -1;
        }
        // Queue and reference all binaries (remove zero length items).
        // SAFETY: the walk covers the `n` remaining entries, from the last to the first.
        let (mut iov, mut binv) =
            unsafe { (iov.add(n).wrapping_sub(1), binv.add(n).wrapping_sub(1)) };
        for _ in 0..n {
            // SAFETY: as above; `v_head`/`b_head` have room for `n` more elements in front.
            unsafe {
                let len = (*iov).iov_len;
                if len > 0 {
                    let mut b = *binv;
                    if b.is_null() {
                        // Special case: create the binary. As in erts only a driver queue
                        // copies; a NIF queue leaves the element's base as it was.
                        if q.driver {
                            let Some((nb, base)) = alloc_binary(len, (*iov).iov_base, true) else {
                                return -1;
                            };
                            b = nb;
                            (*q.v_head.sub(1)).iov_base = base;
                        }
                        q.b_head = q.b_head.sub(1);
                        *q.b_head = b;
                        q.v_head = q.v_head.sub(1);
                    } else {
                        inc_refc(b, q.driver);
                        q.b_head = q.b_head.sub(1);
                        *q.b_head = b;
                        q.v_head = q.v_head.sub(1);
                        *q.v_head = *iov;
                    }
                    (*q.v_head).iov_len = len;
                }
                iov = iov.wrapping_sub(1);
                binv = binv.wrapping_sub(1);
            }
        }
        q.size += size; // update total size in queue
        0
    }

    /// `erts_ioq_deq`: remove `size` bytes from the head. `-1` when fewer are queued.
    pub fn deq(self: Pin<&mut Self>, mut size: usize) -> c_int {
        let q = self.record();
        if q.size < size {
            return -1;
        }
        q.size -= size;
        while size > 0 {
            debug_assert!(q.v_head != q.v_tail);
            // SAFETY: `size` bytes are queued, so `v_head` names a queued element.
            unsafe {
                let len = (*q.v_head).iov_len;
                if len <= size {
                    size -= len;
                    free_binary(*q.b_head, q.driver);
                    *q.b_head = ptr::null_mut();
                    q.b_head = q.b_head.add(1);
                    q.v_head = q.v_head.add(1);
                } else {
                    (*q.v_head).iov_base = (*q.v_head).iov_base.cast::<u8>().add(size).cast();
                    (*q.v_head).iov_len -= size;
                    size = 0;
                }
            }
        }
        // Restart pointers (optimised for enq).
        if q.v_head == q.v_tail {
            q.v_head = q.v_start;
            q.v_tail = q.v_start;
            q.b_head = q.b_start;
            q.b_tail = q.b_start;
        }
        0
    }

    /// `erts_ioq_peekqv`: describe the queue in `ev`; the bytes queued.
    pub fn peekqv(&self, ev: &mut ErtsIOVec) -> usize {
        ev.vsize = count(self.v_tail, self.v_head) as c_int;
        if ev.vsize == 0 {
            ev.size = 0;
            ev.iov = ptr::null_mut();
            ev.binv = ptr::null_mut();
        } else {
            ev.size = self.size;
            ev.iov = self.v_head;
            ev.binv = self.b_head;
        }
        self.size
    }

    /// `erts_ioq_peekq`: the queued elements and their number; NULL when none.
    pub fn peekq(&self) -> (*mut SysIOVec, c_int) {
        let vlen = count(self.v_tail, self.v_head) as c_int;
        if vlen == 0 {
            (ptr::null_mut(), 0)
        } else {
            (self.v_head, vlen)
        }
    }
}

/// `skip`: strip `skipbytes` bytes from the front of `vec`, editing its `iov` in place; the
/// first remaining entries and their number. `None` when `vec` holds no more.
fn skip(
    vec: ErtsIOVec,
    mut skipbytes: usize,
) -> Option<(*mut SysIOVec, *mut *mut ErtsIOQBinary, usize)> {
    if vec.size <= skipbytes {
        return None;
    }
    let (mut iov, mut binv, mut n) = (vec.iov, vec.binv, vec.vsize as usize);
    // We use a do-while to strip iov_len=0 from the beginning.
    loop {
        // SAFETY: `size > skipbytes` keeps the loop inside the vector's `vsize` entries.
        unsafe {
            let len = (*iov).iov_len;
            if len <= skipbytes {
                skipbytes -= len;
                iov = iov.add(1);
                binv = binv.add(1);
                n -= 1;
            } else {
                (*iov).iov_base = (*iov).iov_base.cast::<u8>().add(skipbytes).cast();
                (*iov).iov_len -= skipbytes;
                skipbytes = 0;
            }
        }
        if skipbytes == 0 {
            return Some((iov, binv, n));
        }
    }
}
