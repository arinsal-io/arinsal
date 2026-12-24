//! Port of erts/emulator/beam/erl_io_queue.c and erl_io_queue.h (`ErtsIOQueue`,
//! `erts_ioq_init`, `erts_ioq_clear`, `erts_ioq_enqv`, `erts_ioq_pushqv`, `erts_ioq_deq`,
//! `erts_ioq_peekqv`, `erts_ioq_peekq`, `expandq`, `skip`, `erts_ioq_iodata_vec_len`,
//! `erts_ioq_iolist_vec_len`, `erts_ioq_iodata_to_vec`, `erts_ioq_iolist_to_vec`) and
//! erts/emulator/beam/erl_iolist.c (`erts_iolist_size`, `erts_iolist_to_buf`), OTP-29.1.1.
//!
//! One queue serves driver ports (`driver_enq*`, io.c) and NIF queues (`enif_ioq_*`,
//! erl_nif.c). Its `SysIOVec` and `Binary*` arrays and the pointers between them are raw
//! as in erts: the arrays are handed out by `peekq`/`peekqv`, and the queue's own storage
//! `v_small`/`b_small` is addressed by `v_start`/`b_start`, so the record is pinned.

use std::ffi::{c_int, c_void};
use std::marker::PhantomPinned;
use std::mem::{MaybeUninit, offset_of, size_of};
use std::pin::Pin;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU64, Ordering};

use arinsal_alloc::raw::{DRIVER_BINARY_OFFSET, erts_bin_release, header_of_driver_binary};
use arinsal_alloc::typed::{BinaryBlock, ErtsAlcType, erts_alloc_fnf, erts_free};
use arinsal_term::erl_bits::bitstring_bit_len;
use arinsal_term::raw::{BinRef, Cons, PinnedBitstring, bitstring_br_val, erts_pin_bitstring};
use arinsal_term::{EStack, Term, TermKind};

/// `ERTS_SMALL_IO_QUEUE`.
pub const ERTS_SMALL_IO_QUEUE: usize = 5;

/// `MAX_SYSIOVEC_IOVLEN` (erl_io_queue.h:41-42): maximum byte length of one `SysIOVec` entry.
pub const MAX_SYSIOVEC_IOVLEN: usize = i32::MAX as usize;

/// `Binary.orig_bytes` and `ErlDrvBinary.orig_bytes`: the payload follows four header words.
const ORIG_BYTES_OFFSET: usize = 4 * size_of::<u64>();
/// `offsetof(ErlDrvBinary, orig_bytes)` = `sizeof(isize)` = 8.
const DRV_ORIG_BYTES_OFFSET: usize = size_of::<isize>();

/// `SysIOVec` (`struct iovec` on Unix).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SysIOVec {
    /// `iov_base`.
    pub iov_base: *mut c_void,
    /// `iov_len`.
    pub iov_len: usize,
}

impl SysIOVec {
    /// An empty `SysIOVec` entry (`{ NULL, 0 }`).
    pub const EMPTY: Self = Self {
        iov_base: ptr::null_mut(),
        iov_len: 0,
    };
}

const _: () = assert!(size_of::<SysIOVec>() == size_of::<libc::iovec>());
const _: () = assert!(offset_of!(SysIOVec, iov_base) == offset_of!(libc::iovec, iov_base));
const _: () = assert!(offset_of!(SysIOVec, iov_len) == offset_of!(libc::iovec, iov_len));

const EMPTY_IOV: SysIOVec = SysIOVec::EMPTY;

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

    /// `q->size = size`: io.c (driver_failure_term) zeroes `prt->ioq.size` so the port exit
    /// does not wait for the queue to drain; the elements stay for `erts_ioq_clear`.
    pub fn set_size(self: Pin<&mut Self>, size: usize) {
        self.record().size = size;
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

    /// Copy `bytes` into a new queue element at the tail (`driver_enq`).
    // Port of erts/emulator/beam/io.c (driver_enq), OTP-29.1.1.
    pub fn enq_bytes(self: Pin<&mut Self>, bytes: &[u8]) -> c_int {
        if bytes.is_empty() {
            return 0;
        }
        let mut iov = SysIOVec {
            iov_base: bytes.as_ptr().cast_mut().cast(),
            iov_len: bytes.len(),
        };
        let mut bin: *mut ErtsIOQBinary = ptr::null_mut();
        let ev = ErtsIOVec {
            vsize: 1,
            size: bytes.len(),
            iov: &mut iov,
            binv: &mut bin,
        };
        self.enqv(ev, 0)
    }

    /// First queued segment's bytes (`driver_peekq` entry 0), or `None` when empty.
    pub fn head_bytes(&self) -> Option<&[u8]> {
        if self.v_head == self.v_tail {
            return None;
        }
        // SAFETY: `v_head` points to the live head segment owned by this queue.
        unsafe {
            let len = (*self.v_head).iov_len;
            if len == 0 {
                return Some(&[]);
            }
            Some(std::slice::from_raw_parts(
                (*self.v_head).iov_base.cast::<u8>(),
                len,
            ))
        }
    }

    /// Borrow up to `max` queued `iovec` entries directly from the queue without copying.
    pub fn peekq_iov(&self, max: usize) -> &[libc::iovec] {
        let vlen = count(self.v_tail, self.v_head).min(max);
        if vlen == 0 {
            return &[];
        }
        // SAFETY: `v_head..v_tail` holds `count(v_tail, v_head)` live `SysIOVec` entries,
        // whose layout is statically verified to match `libc::iovec`.
        unsafe { std::slice::from_raw_parts(self.v_head.cast::<libc::iovec>(), vlen) }
    }
}

/// Counts returned by [`erts_ioq_iodata_vec_len`] and [`erts_ioq_iolist_vec_len`].
// Port of erts/emulator/beam/erl_io_queue.c:632-645 (erts_ioq_iolist_vec_len), OTP-29.1.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IodataVecLen {
    /// `SysIOVec` entries needed without packing small binaries.
    pub vsize: usize,
    /// Bytes to copy into the common binary without packing.
    pub csize: usize,
    /// `SysIOVec` entries needed when packing binaries below `blimit`.
    pub pvsize: usize,
    /// Bytes to copy into the common binary when packing binaries below `blimit`.
    pub pcsize: usize,
    /// Total byte length of the iodata.
    pub total_size: usize,
}

#[inline(always)]
fn header_to_qbin(header: *mut u64, driver: bool) -> *mut ErtsIOQBinary {
    if driver {
        header
            .cast::<u8>()
            .wrapping_add(DRIVER_BINARY_OFFSET)
            .cast()
    } else {
        header.cast()
    }
}

#[inline(always)]
fn qbin_bytes_ptr(cbin: *mut ErtsIOQBinary, driver: bool) -> *mut u8 {
    let offset = if driver {
        DRV_ORIG_BYTES_OFFSET
    } else {
        ORIG_BYTES_OFFSET
    };
    cbin.cast::<u8>().wrapping_add(offset)
}

#[inline(always)]
unsafe fn qbin_orig_size(cbin: *mut ErtsIOQBinary, driver: bool) -> usize {
    if driver {
        // SAFETY: `cbin` points to a live `ErlDrvBinary` whose word 0 is `orig_size`.
        unsafe { (*cbin.cast::<isize>()) as usize }
    } else {
        // SAFETY: `cbin` points to a live `Binary` whose word 3 is `orig_size`.
        unsafe { (*cbin.cast::<u64>().add(3)) as usize }
    }
}

/// Copy `pinned.size / 8` bytes from `pinned` into `dst` (which may be uninitialized).
///
/// # Safety
/// `pinned.size` must be a multiple of 8, `pinned` must point to live bitstring bytes, and
/// `dst` must be writable for `pinned.size / 8` bytes disjoint from `pinned`.
#[inline]
unsafe fn copy_pinned_bytes(dst: *mut u8, pinned: PinnedBitstring) {
    let nbytes = pinned.size >> 3;
    if nbytes == 0 {
        return;
    }
    let src = (pinned.base as *const u8).wrapping_add(pinned.offset >> 3);
    let shift = pinned.offset & 7;
    if shift == 0 {
        // SAFETY: byte-aligned non-overlapping copy of `nbytes` live bytes into `dst`.
        unsafe { ptr::copy_nonoverlapping(src, dst, nbytes) };
    } else {
        let rshift = 8 - shift;
        // SAFETY: `shift != 0` and `size % 8 == 0` guarantee `nbytes + 1` readable source bytes.
        unsafe {
            for i in 0..nbytes {
                let lo = *src.add(i);
                let hi = *src.add(i + 1);
                *dst.add(i) = (lo << shift) | (hi >> rshift);
            }
        }
    }
}

#[inline(always)]
unsafe fn io_list_to_vec_set_vec(
    iov: &mut *mut SysIOVec,
    binv: &mut *mut *mut ErtsIOQBinary,
    bin: *mut ErtsIOQBinary,
    mut base: *mut u8,
    mut len: usize,
    vlen: &mut c_int,
) {
    // SAFETY: caller sized `iov` and `binv` from `erts_ioq_iodata_vec_len` (including splits).
    unsafe {
        while len > MAX_SYSIOVEC_IOVLEN {
            (**iov).iov_base = base.cast();
            (**iov).iov_len = MAX_SYSIOVEC_IOVLEN;
            base = base.wrapping_add(MAX_SYSIOVEC_IOVLEN);
            len -= MAX_SYSIOVEC_IOVLEN;
            *iov = (*iov).add(1);
            *vlen += 1;
            **binv = bin;
            *binv = (*binv).add(1);
        }
        (**iov).iov_base = base.cast();
        (**iov).iov_len = len;
        **binv = bin;
        *binv = (*binv).add(1);
        *iov = (*iov).add(1);
        *vlen += 1;
    }
}

/// Port of erts/emulator/beam/erl_io_queue.c:568 (`io_list_vec_count`), OTP-29.1.1.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn io_list_vec_count(
    obj: Term,
    v_size: &mut usize,
    c_size: &mut usize,
    b_size: &mut usize,
    in_clist: &mut bool,
    p_v_size: &mut usize,
    p_c_size: &mut usize,
    p_in_clist: &mut bool,
    blimit: usize,
) -> bool {
    let Ok(view) = BinRef::try_from(obj) else {
        return false;
    };
    let bits = view.bit_len();
    if bits & 7 != 0 {
        return false;
    }
    let size = bits >> 3;
    if view.is_off_heap() && (view.start_bit() & 7 == 0) {
        let Some(sum) = b_size.checked_add(size) else {
            return false;
        };
        *b_size = sum;
        *in_clist = false;
        let splits = size / MAX_SYSIOVEC_IOVLEN;
        *v_size += 1 + splits;
        if size >= blimit {
            *p_in_clist = false;
            *p_v_size += 1 + splits;
        } else {
            let Some(psum) = p_c_size.checked_add(size) else {
                return false;
            };
            *p_c_size = psum;
            if !*p_in_clist {
                *p_in_clist = true;
                *p_v_size += 1;
            }
        }
    } else {
        let Some(sum) = c_size.checked_add(size) else {
            return false;
        };
        *c_size = sum;
        if !*in_clist {
            *in_clist = true;
            *v_size += 1;
        }
        let Some(psum) = p_c_size.checked_add(size) else {
            return false;
        };
        *p_c_size = psum;
        if !*p_in_clist {
            *p_in_clist = true;
            *p_v_size += 1;
        }
    }
    true
}

/// Port of erts/emulator/beam/erl_io_queue.h:126 (`erts_ioq_iodata_vec_len`), OTP-29.1.1.
#[inline]
pub fn erts_ioq_iodata_vec_len(obj: Term, blimit: usize) -> Option<IodataVecLen> {
    if let Ok(view) = BinRef::try_from(obj) {
        let bits = view.bit_len();
        if (view.start_bit() & 7 == 0) && (bits & 7 == 0) {
            let size = bits >> 3;
            if size < MAX_SYSIOVEC_IOVLEN {
                let csize = if view.is_off_heap() { 0 } else { size };
                return Some(IodataVecLen {
                    vsize: 1,
                    csize,
                    pvsize: 1,
                    pcsize: csize,
                    total_size: size,
                });
            }
        }
    }
    erts_ioq_iolist_vec_len(obj, blimit)
}

/// Port of erts/emulator/beam/erl_io_queue.c:643 (`erts_ioq_iolist_vec_len`), OTP-29.1.1.
pub fn erts_ioq_iolist_vec_len(mut obj: Term, blimit: usize) -> Option<IodataVecLen> {
    let mut estack = EStack::<16>::new();
    let mut v_size = 0usize;
    let mut c_size = 0usize;
    let mut b_size = 0usize;
    let mut in_clist = false;
    let mut p_v_size = 0usize;
    let mut p_c_size = 0usize;
    let mut p_in_clist = false;

    loop {
        if let Ok(mut cons) = Cons::try_from(obj) {
            loop {
                let (head, tail) = cons.pair();
                if let Some(byte) = head.as_small() {
                    if !(0..=255).contains(&byte) {
                        return None;
                    }
                    c_size = c_size.checked_add(1)?;
                    if !in_clist {
                        in_clist = true;
                        v_size += 1;
                    }
                    p_c_size = p_c_size.checked_add(1)?;
                    if !p_in_clist {
                        p_in_clist = true;
                        p_v_size += 1;
                    }
                } else if head.classify() == TermKind::Bitstring {
                    if !io_list_vec_count(
                        head,
                        &mut v_size,
                        &mut c_size,
                        &mut b_size,
                        &mut in_clist,
                        &mut p_v_size,
                        &mut p_c_size,
                        &mut p_in_clist,
                        blimit,
                    ) {
                        return None;
                    }
                } else if let Ok(head_cons) = Cons::try_from(head) {
                    estack.push(tail);
                    cons = head_cons;
                    continue;
                } else if head != Term::NIL {
                    return None;
                }

                if let Ok(tail_cons) = Cons::try_from(tail) {
                    cons = tail_cons;
                    continue;
                } else if tail.classify() == TermKind::Bitstring {
                    if !io_list_vec_count(
                        tail,
                        &mut v_size,
                        &mut c_size,
                        &mut b_size,
                        &mut in_clist,
                        &mut p_v_size,
                        &mut p_c_size,
                        &mut p_in_clist,
                        blimit,
                    ) {
                        return None;
                    }
                } else if tail != Term::NIL {
                    return None;
                }
                break;
            }
        } else if obj.classify() == TermKind::Bitstring {
            if !io_list_vec_count(
                obj,
                &mut v_size,
                &mut c_size,
                &mut b_size,
                &mut in_clist,
                &mut p_v_size,
                &mut p_c_size,
                &mut p_in_clist,
                blimit,
            ) {
                return None;
            }
        } else if obj != Term::NIL {
            return None;
        }

        match estack.pop() {
            Some(next) => obj = next,
            None => break,
        }
    }

    let total_size = c_size.checked_add(b_size)?;
    // `vsize` plus the driver header slot must fit in `c_int` (`ErlIOVec.vsize`).
    if v_size >= (c_int::MAX as usize) - 1 || p_v_size >= (c_int::MAX as usize) - 1 {
        return None;
    }
    Some(IodataVecLen {
        vsize: v_size,
        csize: c_size,
        pvsize: p_v_size,
        pcsize: p_c_size,
        total_size,
    })
}

/// Port of erts/emulator/beam/erl_io_queue.h:164 (`erts_ioq_iodata_to_vec`), OTP-29.1.1.
///
/// # Safety
/// - `iov` and `binv` must point to writable storage with enough slots for the iodata
///   (as sized by [`erts_ioq_iodata_vec_len`], excluding the driver header slot 0).
/// - If `cbin` is non-null, it must be a live `ErlDrvBinary` (`driver == true`) or `Binary`
///   (`driver == false`) with at least `csize` writable payload bytes.
/// - `obj` must live on an unmoved heap for the duration of this call.
#[inline]
pub unsafe fn erts_ioq_iodata_to_vec(
    obj: Term,
    iov: *mut SysIOVec,
    binv: *mut *mut ErtsIOQBinary,
    cbin: *mut ErtsIOQBinary,
    bin_limit: usize,
    driver: bool,
) -> c_int {
    if obj.classify() == TermKind::Bitstring {
        let pinned = erts_pin_bitstring(obj);
        if pinned.size & 7 != 0 {
            return -2;
        }
        let size_in_bytes = pinned.size >> 3;
        if size_in_bytes < MAX_SYSIOVEC_IOVLEN {
            if pinned.is_off_heap() && (pinned.offset & 7 == 0) {
                let Some(header) = bitstring_br_val(obj) else {
                    return -2;
                };
                let qbin = header_to_qbin(header.as_ptr(), driver);
                let base = (pinned.base as *mut u8).wrapping_add(pinned.offset >> 3);
                // SAFETY: caller provides at least 1 slot in `iov` and `binv`.
                unsafe {
                    (*iov).iov_base = base.cast();
                    (*iov).iov_len = size_in_bytes;
                    *binv = qbin;
                }
                return 1;
            } else if !pinned.is_off_heap() {
                let buf = if cbin.is_null() {
                    ptr::null_mut()
                } else {
                    qbin_bytes_ptr(cbin, driver)
                };
                if size_in_bytes > 0 {
                    if cbin.is_null() {
                        return -1;
                    }
                    // SAFETY: `cbin` has room for `size_in_bytes` bytes (sized by vec_len).
                    unsafe { copy_pinned_bytes(buf, pinned) };
                }
                // SAFETY: caller provides at least 1 slot in `iov` and `binv`.
                unsafe {
                    (*iov).iov_base = buf.cast();
                    (*iov).iov_len = size_in_bytes;
                    *binv = cbin;
                }
                return 1;
            }
        }
    }
    // SAFETY: same preconditions as `erts_ioq_iodata_to_vec`.
    unsafe { erts_ioq_iolist_to_vec(obj, iov, binv, cbin, bin_limit, driver) }
}

/// Port of erts/emulator/beam/erl_io_queue.c:442 (`erts_ioq_iolist_to_vec`), OTP-29.1.1.
///
/// # Safety
/// Same as [`erts_ioq_iodata_to_vec`].
pub unsafe fn erts_ioq_iolist_to_vec(
    mut obj: Term,
    mut iov: *mut SysIOVec,
    mut binv: *mut *mut ErtsIOQBinary,
    cbin: *mut ErtsIOQBinary,
    bin_limit: usize,
    driver: bool,
) -> c_int {
    let mut estack = EStack::<16>::new();
    let (mut buf, mut len) = if !cbin.is_null() {
        // SAFETY: `cbin` is a live `ErlDrvBinary` or `Binary`.
        (qbin_bytes_ptr(cbin, driver), unsafe {
            qbin_orig_size(cbin, driver)
        })
    } else {
        (ptr::null_mut(), 0usize)
    };
    let mut cptr = buf;
    let mut csize = 0usize;
    let mut vlen: c_int = 0;

    let handle_binary = |bin_term: Term,
                         buf: &mut *mut u8,
                         len: &mut usize,
                         cptr: &mut *mut u8,
                         csize: &mut usize,
                         iov: &mut *mut SysIOVec,
                         binv: &mut *mut *mut ErtsIOQBinary,
                         vlen: &mut c_int|
     -> c_int {
        let pinned = erts_pin_bitstring(bin_term);
        if pinned.size & 7 != 0 {
            return -2;
        }
        let size_in_bytes = pinned.size >> 3;
        if !pinned.is_off_heap() || (pinned.offset & 7 != 0) || size_in_bytes < bin_limit {
            if *len < size_in_bytes {
                return -1;
            }
            if size_in_bytes > 0 {
                // SAFETY: `*buf` has at least `size_in_bytes` writable bytes in `cbin`.
                unsafe { copy_pinned_bytes(*buf, pinned) };
                *csize += size_in_bytes;
                *buf = buf.wrapping_add(size_in_bytes);
                *len -= size_in_bytes;
            }
        } else {
            if *csize != 0 {
                // SAFETY: caller sized `iov`/`binv` for every flushed copied run.
                unsafe { io_list_to_vec_set_vec(iov, binv, cbin, *cptr, *csize, vlen) };
                *cptr = *buf;
                *csize = 0;
            }
            let Some(header) = bitstring_br_val(bin_term) else {
                return -2;
            };
            let qbin = header_to_qbin(header.as_ptr(), driver);
            let base = (pinned.base as *mut u8).wrapping_add(pinned.offset >> 3);
            // SAFETY: caller sized `iov`/`binv` for this binary (including splits).
            unsafe { io_list_to_vec_set_vec(iov, binv, qbin, base, size_in_bytes, vlen) };
        }
        0
    };

    loop {
        if let Ok(mut cons) = Cons::try_from(obj) {
            loop {
                let (head, tail) = cons.pair();
                if let Some(byte) = head.as_small() {
                    if !(0..=255).contains(&byte) {
                        return -2;
                    }
                    if len == 0 {
                        return -1;
                    }
                    // SAFETY: `len > 0` guarantees `*buf` is inside `cbin`'s payload.
                    unsafe { *buf = byte as u8 };
                    buf = buf.wrapping_add(1);
                    csize += 1;
                    len -= 1;
                } else if head.classify() == TermKind::Bitstring {
                    let rc = handle_binary(
                        head, &mut buf, &mut len, &mut cptr, &mut csize, &mut iov, &mut binv,
                        &mut vlen,
                    );
                    if rc < 0 {
                        return rc;
                    }
                } else if let Ok(head_cons) = Cons::try_from(head) {
                    estack.push(tail);
                    cons = head_cons;
                    continue;
                } else if head != Term::NIL {
                    return -2;
                }

                if let Ok(tail_cons) = Cons::try_from(tail) {
                    cons = tail_cons;
                    continue;
                } else if tail.classify() == TermKind::Bitstring {
                    let rc = handle_binary(
                        tail, &mut buf, &mut len, &mut cptr, &mut csize, &mut iov, &mut binv,
                        &mut vlen,
                    );
                    if rc < 0 {
                        return rc;
                    }
                } else if tail != Term::NIL {
                    return -2;
                }
                break;
            }
        } else if obj.classify() == TermKind::Bitstring {
            let rc = handle_binary(
                obj, &mut buf, &mut len, &mut cptr, &mut csize, &mut iov, &mut binv, &mut vlen,
            );
            if rc < 0 {
                return rc;
            }
        } else if obj != Term::NIL {
            return -2;
        }

        match estack.pop() {
            Some(next) => obj = next,
            None => break,
        }
    }

    if csize != 0 {
        // SAFETY: caller sized `iov`/`binv` for the trailing copied run.
        unsafe { io_list_to_vec_set_vec(&mut iov, &mut binv, cbin, cptr, csize, &mut vlen) };
    }
    vlen
}

/// The vector [`erts_ioq_small_iodata_to_vec`] built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SmallIodataVec {
    /// Entries of `iov` and `binv` written.
    pub vlen: usize,
    /// Bytes of all entries.
    pub total_size: usize,
    /// Bytes copied to `buf`.
    pub copied: usize,
}

/// The vector [`erts_ioq_small_iodata_to_vec`] is building.
struct SmallVecWriter {
    iov: *mut SysIOVec,
    binv: *mut *mut ErtsIOQBinary,
    vmax: usize,
    vlen: usize,
    buf: *mut u8,
    bmax: usize,
    /// Bytes copied to `buf`.
    copied: usize,
    /// The copied bytes before this offset have their entry.
    run: usize,
    /// Bytes of the entries that name a binary.
    referenced: usize,
}

impl SmallVecWriter {
    #[inline(always)]
    fn entry(&mut self, base: *mut u8, len: usize, bin: *mut ErtsIOQBinary) -> Option<()> {
        if self.vlen == self.vmax {
            return None;
        }
        // SAFETY: `vlen < vmax`, and both arrays have `vmax` entries.
        unsafe {
            self.iov.add(self.vlen).write(SysIOVec {
                iov_base: base.cast(),
                iov_len: len,
            });
            self.binv.add(self.vlen).write(bin);
        }
        self.vlen += 1;
        Some(())
    }

    /// Give the bytes copied since the last entry an entry of their own.
    #[inline(always)]
    fn end_run(&mut self) -> Option<()> {
        if self.copied != self.run {
            let base = self.buf.wrapping_add(self.run);
            self.entry(base, self.copied - self.run, ptr::null_mut())?;
            self.run = self.copied;
        }
        Some(())
    }

    #[inline(always)]
    fn byte(&mut self, byte: u8) -> Option<()> {
        if self.copied == self.bmax {
            return None;
        }
        // SAFETY: `copied < bmax`, and `buf` has `bmax` bytes.
        unsafe { self.buf.add(self.copied).write(byte) };
        self.copied += 1;
        Some(())
    }

    #[inline(always)]
    fn bitstring(&mut self, term: Term, driver: bool) -> Option<()> {
        let pinned = erts_pin_bitstring(term);
        if pinned.size & 7 != 0 {
            return None;
        }
        let size = pinned.size >> 3;
        if pinned.is_off_heap() && pinned.offset & 7 == 0 {
            if size >= MAX_SYSIOVEC_IOVLEN {
                return None;
            }
            self.end_run()?;
            self.referenced += size;
            let base = (pinned.base as *mut u8).wrapping_add(pinned.offset >> 3);
            let bin = header_to_qbin(bitstring_br_val(term)?.as_ptr(), driver);
            return self.entry(base, size, bin);
        }
        if size > self.bmax - self.copied {
            return None;
        }
        // SAFETY: `buf` has `bmax` bytes, of which `copied` are used.
        unsafe { copy_pinned_bytes(self.buf.add(self.copied), pinned) };
        self.copied += size;
        Some(())
    }
}

/// Beyond erts (docs/runtime/immediate-port-calls.md): the entries `erts_ioq_iolist_vec_len` and
/// [`erts_ioq_iolist_to_vec`] give for a short command, made in one walk. What they copy to
/// `cbin` goes to `buf`, and those entries have no binary. `None` when the command has more than
/// `vmax` entries or more than `bmax` bytes to copy, or is not iodata: the two passes decide.
///
/// # Safety
/// - `iov` and `binv` must have room for `vmax` entries and `buf` for `bmax` bytes.
/// - `obj` must live on an unmoved heap for the duration of this call.
pub unsafe fn erts_ioq_small_iodata_to_vec(
    mut obj: Term,
    iov: *mut SysIOVec,
    binv: *mut *mut ErtsIOQBinary,
    vmax: usize,
    buf: *mut u8,
    bmax: usize,
    driver: bool,
) -> Option<SmallIodataVec> {
    let mut estack = EStack::<16>::new();
    let mut vec = SmallVecWriter {
        iov,
        binv,
        vmax,
        vlen: 0,
        buf,
        bmax,
        copied: 0,
        run: 0,
        referenced: 0,
    };
    loop {
        while let Ok(cons) = Cons::try_from(obj) {
            let (head, tail) = cons.pair();
            obj = tail;
            if arinsal_term::raw::is_byte(head) {
                vec.byte((head.tagged_word() >> 4) as u8)?;
            } else if head.is_list() {
                if tail != Term::NIL {
                    estack.push(tail);
                }
                obj = head;
            } else if head.is_bitstring() {
                vec.bitstring(head, driver)?;
            } else if head != Term::NIL {
                return None;
            }
        }
        if obj != Term::NIL {
            if !obj.is_bitstring() {
                return None;
            }
            vec.bitstring(obj, driver)?;
        }
        match estack.pop() {
            Some(next) => obj = next,
            None => break,
        }
    }
    vec.end_run()?;
    Some(SmallIodataVec {
        vlen: vec.vlen,
        total_size: vec.referenced + vec.copied,
        copied: vec.copied,
    })
}

/// Outcome of [`erts_iolist_to_buf`] / [`erts_iolist_to_buf_raw`].
// Port of erts/emulator/beam/erl_iolist.c (ERTS_IOLIST_TO_BUF_*), OTP-29.1.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IolistToBuf {
    /// Flattened the entire iodata into the buffer; holds the number of bytes written.
    Ok(usize),
    /// The iodata exceeded the buffer capacity (`ERTS_IOLIST_TO_BUF_OVERFLOW`).
    Overflow,
    /// Invalid iodata (`ERTS_IOLIST_TO_BUF_TYPE_ERROR`).
    TypeError,
}

/// Port of erts/emulator/beam/erl_iolist.c (`erts_iolist_size`), OTP-29.1.1.
pub fn erts_iolist_size(mut obj: Term) -> Option<usize> {
    if let Some(bits) = bitstring_bit_len(obj) {
        return (bits & 7 == 0).then_some(bits >> 3);
    }
    let mut estack = EStack::<16>::new();
    let mut total = 0usize;
    loop {
        if let Ok(mut cons) = Cons::try_from(obj) {
            loop {
                let (head, tail) = cons.pair();
                if let Some(byte) = head.as_small() {
                    if !(0..=255).contains(&byte) {
                        return None;
                    }
                    total = total.checked_add(1)?;
                } else if let Some(bits) = bitstring_bit_len(head) {
                    if bits & 7 != 0 {
                        return None;
                    }
                    total = total.checked_add(bits >> 3)?;
                } else if let Ok(head_cons) = Cons::try_from(head) {
                    estack.push(tail);
                    cons = head_cons;
                    continue;
                } else if head != Term::NIL {
                    return None;
                }

                if let Ok(tail_cons) = Cons::try_from(tail) {
                    cons = tail_cons;
                    continue;
                } else if let Some(bits) = bitstring_bit_len(tail) {
                    if bits & 7 != 0 {
                        return None;
                    }
                    total = total.checked_add(bits >> 3)?;
                } else if tail != Term::NIL {
                    return None;
                }
                break;
            }
        } else if let Some(bits) = bitstring_bit_len(obj) {
            if bits & 7 != 0 {
                return None;
            }
            total = total.checked_add(bits >> 3)?;
        } else if obj != Term::NIL {
            return None;
        }

        match estack.pop() {
            Some(next) => obj = next,
            None => return Some(total),
        }
    }
}

/// Copy the byte-sized bitstring `obj` to `buf`, which has `rem` bytes. Out of line, so that
/// only the byte loop is in the frame of [`erts_iolist_to_buf_raw`].
///
/// # Safety
/// As for [`erts_iolist_to_buf_raw`]; `obj` is a bitstring.
// Port of erts/emulator/beam/erl_iolist.c (generic_iolist_copy_bitstring), OTP-29.1.1.
#[inline(never)]
unsafe fn iolist_copy_bitstring(obj: Term, buf: *mut u8, rem: usize) -> IolistToBuf {
    let pinned = erts_pin_bitstring(obj);
    if pinned.size & 7 != 0 {
        return IolistToBuf::TypeError;
    }
    let nbytes = pinned.size >> 3;
    if nbytes > rem {
        return IolistToBuf::Overflow;
    }
    // SAFETY: `buf` has `rem >= nbytes` writable bytes, disjoint from the payload.
    unsafe { copy_pinned_bytes(buf, pinned) };
    IolistToBuf::Ok(nbytes)
}

/// Port of erts/emulator/beam/erl_iolist.c (`erts_iolist_to_buf`, `generic_iolist_copy`),
/// OTP-29.1.1.
///
/// # Safety
/// `buf` must point to `limit` writable bytes (which may be uninitialized) disjoint from any
/// binary payload referenced by `obj`, and `obj` must live on an unmoved heap for the call.
pub unsafe fn erts_iolist_to_buf_raw(mut obj: Term, buf: *mut u8, limit: usize) -> IolistToBuf {
    let mut len = 0;
    let mut estack = EStack::<16>::new();
    let copy_bitstring = |obj, len| {
        // SAFETY: `len <= limit`, and the caller vouches for the buffer and the term.
        unsafe { iolist_copy_bitstring(obj, buf.add(len), limit - len) }
    };
    loop {
        // L_start
        while let Ok(cons) = Cons::try_from(obj) {
            let (head, tail) = cons.pair();
            obj = tail;
            if arinsal_term::raw::is_byte(head) {
                if len == limit {
                    return IolistToBuf::Overflow;
                }
                // SAFETY: `len < limit` keeps the byte inside the caller's buffer.
                unsafe { *buf.add(len) = (head.tagged_word() >> 4) as u8 };
                len += 1;
            } else if head.is_list() {
                estack.push(tail);
                obj = head;
            } else if head.is_bitstring() {
                match copy_bitstring(head, len) {
                    IolistToBuf::Ok(nbytes) => len += nbytes,
                    error => return error,
                }
            } else if head != Term::NIL {
                return IolistToBuf::TypeError;
            }
        }
        if obj != Term::NIL {
            if !obj.is_bitstring() {
                return IolistToBuf::TypeError;
            }
            match copy_bitstring(obj, len) {
                IolistToBuf::Ok(nbytes) => len += nbytes,
                error => return error,
            }
        }
        match estack.pop() {
            Some(next) => obj = next,
            None => return IolistToBuf::Ok(len),
        }
    }
}

/// Safe wrapper over [`erts_iolist_to_buf_raw`] for an initialized destination slice.
pub fn erts_iolist_to_buf(obj: Term, buf: &mut [u8]) -> IolistToBuf {
    // SAFETY: `buf` is a live mutable slice disjoint from immutable Erlang terms.
    unsafe { erts_iolist_to_buf_raw(obj, buf.as_mut_ptr(), buf.len()) }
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
