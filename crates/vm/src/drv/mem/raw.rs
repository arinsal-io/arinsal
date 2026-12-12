//! Raw `ErlIOVec` helpers for tracing, `inet_drv`, and `dist_port_commandv`.
//!
//! Port of erts/emulator/beam/io.c, erl_trace.c (`am_commandv`), inet_drv.c
//! (`init_caller_iov`, `tcp_sendv`), and dist.c (`dist_port_commandv`), OTP-29.1.1.

use std::ffi::{CStr, c_char, c_int};
use std::ptr;

use crate::drv::{ErlDrvBinary, ErlIOVec, SMALL_WRITE_VEC, SysIOVec, binary};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_fnf, erts_free};

/// `len` elements at `ptr`; NULL or zero length is empty.
pub(crate) fn slice<'a, T>(ptr: *const T, len: usize) -> &'a [T] {
    if ptr.is_null() || len == 0 {
        return &[];
    }
    // SAFETY: the driver passes len initialized elements that stay readable for the call.
    unsafe { std::slice::from_raw_parts(ptr, len) }
}

/// `len` writable elements at `ptr`; NULL or zero length is empty.
pub(crate) fn slice_mut<'a, T>(ptr: *mut T, len: usize) -> &'a mut [T] {
    if ptr.is_null() || len == 0 {
        return &mut [];
    }
    // SAFETY: the driver lends len initialized writable elements exclusively for the call.
    unsafe { std::slice::from_raw_parts_mut(ptr, len) }
}

/// Shared view of the value at `ptr`, `None` for NULL.
pub(crate) fn deref<'a, T>(ptr: *const T) -> Option<&'a T> {
    // SAFETY: the driver passes NULL or a valid, initialized T for the call.
    unsafe { ptr.as_ref() }
}

/// Exclusive view of the value at `ptr`, `None` for NULL.
pub(crate) fn deref_mut<'a, T>(ptr: *mut T) -> Option<&'a mut T> {
    // SAFETY: the driver passes NULL or exclusively lends an initialized T for the call.
    unsafe { ptr.as_mut() }
}

/// NUL-terminated string at `ptr`, `None` for NULL.
pub(crate) fn cstr<'a>(ptr: *const c_char) -> Option<&'a CStr> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: the driver passes a NUL-terminated string for the call.
    Some(unsafe { CStr::from_ptr(ptr) })
}

/// Write the supplied queue segments while their binary references remain live.
// Port of erts/emulator/sys/unix/sys_drivers.c (ready_output), OTP-29.1.1.
pub(crate) fn writev(fd: i32, iov: &[SysIOVec]) -> isize {
    // SAFETY: SysIOVec has the libc iovec layout and the queue keeps each segment live for the write.
    unsafe { libc::writev(fd, iov.as_ptr().cast(), iov.len() as c_int) }
}

/// Non-empty byte segments and their live driver binaries, from the end of the vector.
// Port of erts/emulator/beam/erl_trace.c:2171 (trace_port_receive am_commandv), OTP-29.1.1.
pub(crate) fn iovec_segments(
    ev: &ErlIOVec,
) -> impl Iterator<Item = (arinsal_alloc::raw::BinaryView<'_>, usize, usize)> {
    let count = ev.vsize as usize;
    slice(ev.iov, count)
        .iter()
        .zip(slice(ev.binv, count))
        .rev()
        .filter(|(entry, _)| entry.iov_len != 0)
        .map(|(entry, &bin)| {
            let binary = binary::view(bin);
            let offset = entry.iov_base.addr() - binary.bytes_ptr().addr();
            (binary, offset, entry.iov_len)
        })
}

/// Copy the next `len` bytes of `ev`'s segments into the writable allocation at `buf` and advance the segments
/// past them (emptied segments keep `iov_len == 0`); `ev.size` is the caller's to adjust.
/// The segments hold at least `buf.len()` bytes.
// Port of erts/emulator/drivers/common/inet_drv.c:1805 (iov_memmove), OTP-29.1.1.
pub(crate) fn iov_memmove(ev: &mut ErlIOVec, buf: *mut u8, len: usize) {
    let count = usize::try_from(ev.vsize).unwrap_or(0);
    let mut size = len;
    let mut out = 0;
    let mut i = 0;
    while size != 0 {
        assert!(i < count, "iov_memmove past the end of the ErlIOVec");
        // SAFETY: `i < ev.vsize`, so `ev.iov[i]` is a live entry whose `iov_len` bytes at
        // `iov_base` are readable; advancing the base by at most `iov_len` stays in bounds.
        // `buf` has room for `len` bytes and does not overlap the segments.
        unsafe {
            let seg = &mut *ev.iov.add(i);
            if seg.iov_len < size {
                if seg.iov_len != 0 {
                    let len = seg.iov_len;
                    ptr::copy_nonoverlapping(seg.iov_base.cast::<u8>(), buf.add(out), len);
                    out += len;
                    size -= len;
                    seg.iov_base = seg.iov_base.cast::<u8>().add(len).cast();
                    seg.iov_len = 0;
                }
            } else {
                ptr::copy_nonoverlapping(seg.iov_base.cast::<u8>(), buf.add(out), size);
                seg.iov_base = seg.iov_base.cast::<u8>().add(size).cast();
                seg.iov_len -= size;
                break;
            }
        }
        i += 1;
    }
}

/// Temporarily place `hdr` into `ev.iov[0]` (leaving `ev.binv[0] == NULL` so `ErtsIOQueue::enqv`
/// copies unwritten header bytes) and reset `ev.iov[0]` before returning so `hdr` never escapes.
// Port of erts/emulator/drivers/common/inet_drv.c:13765-13845 (tcp_sendv), OTP-29.1.1.
pub(crate) fn iovec_with_header<R>(
    ev: &mut ErlIOVec,
    hdr: &[u8],
    f: impl FnOnce(&mut ErlIOVec) -> R,
) -> R {
    debug_assert!(ev.vsize >= 1 && !ev.iov.is_null() && !ev.binv.is_null());
    if !hdr.is_empty() {
        // SAFETY: slot 0 is reserved for the driver header; reset before `hdr` goes out of scope.
        unsafe {
            (*ev.iov).iov_base = hdr.as_ptr().cast_mut().cast();
            (*ev.iov).iov_len = hdr.len();
            *ev.binv = ptr::null_mut();
        }
        ev.size += hdr.len();
    }
    let result = f(ev);
    // SAFETY: clear slot 0 before `hdr` drops so no dangling pointer can remain in `ev`.
    unsafe {
        (*ev.iov).iov_base = ptr::null_mut();
        (*ev.iov).iov_len = 0;
    }
    result
}

/// `ev->iov` with `vsize = min(ev->vsize, max)` entries, as `sock_sendv` / `writev` take it.
// Port of erts/emulator/drivers/common/inet_drv.c:13797 (tcp_sendv: vsize) and
// erts/emulator/sys/unix/sys_drivers.c (fd_async/outputv: MAX_VSIZE), OTP-29.1.1.
pub(crate) fn iovec_send_slice(ev: &ErlIOVec, max: usize) -> &[libc::iovec] {
    let count = usize::try_from(ev.vsize).unwrap_or(0).min(max);
    if count == 0 || ev.iov.is_null() {
        return &[];
    }
    // SAFETY: `ev.iov` holds `ev.vsize >= count` valid `SysIOVec` entries (same layout as
    // `libc::iovec`).
    unsafe { std::slice::from_raw_parts(ev.iov.cast::<libc::iovec>(), count) }
}

/// Build an inline `ErlIOVec` from live distribution output buffer parts (`(bytes, binary)`)
/// on the stack for `< SMALL_WRITE_VEC` entries, invoking `f` while the caller owns the binaries.
// Port of erts/emulator/beam/dist.c (dist_port_commandv), OTP-29.1.1.
pub(crate) fn with_dist_iovec<R>(
    parts: &[(&[u8], *const u64)],
    size: usize,
    f: impl FnOnce(&mut ErlIOVec) -> R,
) -> R {
    let entries = parts.len() + 1;
    if entries <= SMALL_WRITE_VEC {
        let mut iov = [SysIOVec::EMPTY; SMALL_WRITE_VEC];
        let mut binv = [ptr::null_mut::<ErlDrvBinary>(); SMALL_WRITE_VEC];
        for (idx, (bytes, header)) in parts.iter().enumerate() {
            iov[idx + 1] = SysIOVec {
                iov_base: bytes.as_ptr().cast_mut().cast(),
                iov_len: bytes.len(),
            };
            binv[idx + 1] = binary::driver_binary(*header);
        }
        let mut ev = ErlIOVec {
            vsize: entries as c_int,
            size,
            iov: iov.as_mut_ptr(),
            binv: binv.as_mut_ptr(),
        };
        f(&mut ev)
    } else {
        let mut iov = Vec::with_capacity(entries);
        let mut binv = Vec::with_capacity(entries);
        iov.push(SysIOVec::EMPTY);
        binv.push(ptr::null_mut());
        for (bytes, header) in parts {
            iov.push(SysIOVec {
                iov_base: bytes.as_ptr().cast_mut().cast(),
                iov_len: bytes.len(),
            });
            binv.push(binary::driver_binary(*header));
        }
        let mut ev = ErlIOVec {
            vsize: entries as c_int,
            size,
            iov: iov.as_mut_ptr(),
            binv: binv.as_mut_ptr(),
        };
        f(&mut ev)
    }
}

/// `desc = ALLOC(sizeof(T))` in a driver's `start` (inet_drv.c inet_start: `driver_alloc`;
/// sys_drivers.c create_driver_data: `erts_alloc(ERTS_ALC_T_DRV_TAB)`): the descriptor in
/// memory of type `ty`; its address is the `ErlDrvData` the driver returns. NULL when the
/// allocation fails.
pub(crate) fn drv_data_alloc<T>(ty: ErtsAlcType, value: T) -> crate::drv::DrvData {
    const {
        assert!(
            std::mem::align_of::<T>() <= 8,
            "erts_alloc aligns to a word"
        );
    }
    let Ok(block) = erts_alloc_fnf(ty, std::mem::size_of::<T>().max(1)) else {
        return ptr::null_mut();
    };
    let ptr = block.as_ptr().cast::<T>();
    // SAFETY: `ptr` is a fresh, word-aligned block of `size_of::<T>()` bytes.
    unsafe { ptr.write(value) };
    ptr.cast()
}

/// `(T *) drv_data` in a driver callback: the descriptor `start` allocated. Callbacks of
/// one port run one at a time under the port lock; a callback that ends the port
/// (`driver_failure_*` runs `stop` nested) does not touch the descriptor afterwards, as C
/// does not after `FREE(desc)`.
pub(crate) fn drv_data_mut<'a, T>(data: crate::drv::DrvData) -> &'a mut T {
    // SAFETY: `data` is the live descriptor [`drv_data_alloc`] returned to `start`, freed only
    // by the port's `stop` (`drv_data_free`); the port lock serializes its callbacks.
    unsafe { &mut *data.cast::<T>() }
}

/// `FREE(desc)` in `stop`: drop the descriptor and give its memory back.
pub(crate) fn drv_data_free<T>(ty: ErtsAlcType, data: crate::drv::DrvData) {
    let Some(block) = ptr::NonNull::new(data.cast::<T>()) else {
        return;
    };
    // SAFETY: `data` came from [`drv_data_alloc::<T>`] with `ty` and `stop` runs once per port.
    unsafe { block.as_ptr().drop_in_place() };
    erts_free(ty, block.cast());
}
