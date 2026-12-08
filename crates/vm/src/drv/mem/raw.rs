//! Raw `ErlIOVec` helpers for tracing, `inet_drv`, and `dist_port_commandv`.
//!
//! Port of erts/emulator/beam/io.c, erl_trace.c (`am_commandv`), inet_drv.c
//! (`init_caller_iov`, `tcp_sendv`), and dist.c (`dist_port_commandv`), OTP-29.1.1.

use std::ffi::c_int;
use std::ptr;

use crate::drv::{ErlDrvBinary, ErlIOVec, SMALL_WRITE_VEC, SysIOVec, binary};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_fnf, erts_free};

/// Non-empty byte segments of an `ErlIOVec` in order (`0..ev.vsize`).
// Port of erts/emulator/beam/erl_trace.c:2171 (trace_port_receive am_commandv), OTP-29.1.1.
pub(crate) fn iovec_segments(ev: &ErlIOVec) -> impl Iterator<Item = &[u8]> {
    let count = usize::try_from(ev.vsize).unwrap_or(0);
    let iov = if count == 0 || ev.iov.is_null() {
        &[]
    } else {
        // SAFETY: `ev` is a live `ErlIOVec` whose `iov` array holds `ev.vsize` valid entries.
        unsafe { std::slice::from_raw_parts(ev.iov, count) }
    };
    iov.iter()
        .filter(|entry| entry.iov_len > 0)
        .map(|entry| super::slice(entry.iov_base.cast(), entry.iov_len))
}

/// First payload segment (`ev.iov[1]`, after the reserved header slot 0).
// Port of erts/emulator/drivers/common/inet_drv.c (init_caller_iov), OTP-29.1.1.
pub(crate) fn iovec_first_payload(ev: &ErlIOVec) -> Option<&[u8]> {
    if ev.vsize < 2 || ev.iov.is_null() {
        return None;
    }
    // SAFETY: `ev.vsize >= 2` guarantees `ev.iov[1]` is valid for the duration of this borrow.
    let first = unsafe { &*ev.iov.add(1) };
    Some(super::slice(first.iov_base.cast(), first.iov_len))
}

/// Advance `ev.iov[1]` by `skip` bytes and subtract `skip` from `ev.size` (skipping the
/// `inet_drv` caller-ref prefix without mutating `ev.binv` or `ev.vsize`).
// Port of erts/emulator/drivers/common/inet_drv.c (init_caller_iov), OTP-29.1.1.
pub(crate) fn iovec_advance_first(ev: &mut ErlIOVec, skip: usize) {
    if skip == 0 {
        return;
    }
    debug_assert!(ev.vsize >= 2 && !ev.iov.is_null());
    // SAFETY: `ev.vsize >= 2` guarantees `ev.iov[1]` is valid and `skip <= iov[1].iov_len`.
    unsafe {
        let first = &mut *ev.iov.add(1);
        assert!(skip <= first.iov_len);
        first.iov_base = first.iov_base.cast::<u8>().add(skip).cast();
        first.iov_len -= skip;
    }
    ev.size -= skip;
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

/// Borrow up to `max` `libc::iovec` entries from `ev`, skipping leading empty entries.
pub(crate) fn iovec_send_slice(ev: &ErlIOVec, max: usize) -> &[libc::iovec] {
    let count = usize::try_from(ev.vsize).unwrap_or(0);
    if count == 0 || ev.iov.is_null() || max == 0 {
        return &[];
    }
    // SAFETY: `ev.iov` holds `count` valid `SysIOVec` entries (same layout as `libc::iovec`).
    unsafe {
        let mut start = 0;
        while start < count && (*ev.iov.add(start)).iov_len == 0 {
            start += 1;
        }
        let len = (count - start).min(max);
        if len == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(ev.iov.add(start).cast::<libc::iovec>(), len)
        }
    }
}

/// Build an inline `ErlIOVec` from live distribution output buffer parts (`(owner, base, len)`)
/// on the stack for `< SMALL_WRITE_VEC` entries, invoking `f` while the caller owns the binaries.
// Port of erts/emulator/beam/dist.c (dist_port_commandv), OTP-29.1.1.
pub(crate) fn with_dist_iovec<R>(
    parts: &[(arinsal_alloc::raw::OwnedBinaryRef, *const u8, usize)],
    size: usize,
    f: impl FnOnce(&mut ErlIOVec) -> R,
) -> R {
    let entries = parts.len() + 1;
    if entries <= SMALL_WRITE_VEC {
        let mut iov = [SysIOVec::EMPTY; SMALL_WRITE_VEC];
        let mut binv = [ptr::null_mut::<ErlDrvBinary>(); SMALL_WRITE_VEC];
        for (idx, (owner, base, len)) in parts.iter().enumerate() {
            iov[idx + 1] = SysIOVec {
                iov_base: base.cast_mut().cast(),
                iov_len: *len,
            };
            binv[idx + 1] = binary::driver_binary(owner.header_ptr());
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
        for (owner, base, len) in parts {
            iov.push(SysIOVec {
                iov_base: base.cast_mut().cast(),
                iov_len: *len,
            });
            binv.push(binary::driver_binary(owner.header_ptr()));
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
