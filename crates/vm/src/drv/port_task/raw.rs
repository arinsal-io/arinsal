// Port of erts/emulator/beam/erl_port_task.c (ErtsPortTask, ErtsPortTaskHandle,
// ErtsPortTaskHandleList, port_task_alloc, port_task_free, schedule_port_task_free,
// set_handle, set_tmp_handle, reset_handle, handle2task, reset_port_task_handle,
// schedule_port_task_handle_list_free), OTP-29.1.1.
//
// The raw-memory side of port tasks: a task is one block of the thread-preferred `port_task`
// pool (or `erts_alloc(ERTS_ALC_T_PORT_TASK)` when the pool has none) linked through `u.alive.next` into exactly one task queue; a handle is an atomic pointer to
// the task. The queue that pops a task frees it with a thread-progress later op, so a thread
// that read the pointer from a handle under a thread-progress delay may still dereference it.

use arinsal_alloc::ethread::{ErtsMtx, EthrMutexGuard};
use arinsal_alloc::sspa::SspaPool;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_drv::erl_io_queue::{
    IolistToBuf, SysIOVec, erts_iolist_size, erts_iolist_to_buf_raw, erts_ioq_iodata_to_vec,
    erts_ioq_iodata_vec_len, erts_ioq_small_iodata_to_vec,
};
use arinsal_term::Term;
use arinsal_thr_progress::{ErtsThrPrgrLaterOp, InitOnceStatic};
use std::alloc::Layout;
use std::cell::{Cell, UnsafeCell};
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::pin::Pin;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};

use super::{PortTaskInQueue, STATE_SCHEDULED, SigCallback, SigOp};
use crate::drv::{ERL_SMALL_IO_BIN_LIMIT, ErlDrvBinary, ErlIOVec, Port, SMALL_WRITE_VEC, binary};
use crate::port::drv_sig::ProcSigData;

mod input_slot;
pub(super) mod intrusive;
pub(crate) use input_slot::{InputEvent, InputSlot};
pub(super) use intrusive::init_busy_caller_table_alloc;

/// `ErtsPortTaskType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum ErtsPortTaskType {
    /// `ERTS_PORT_TASK_INPUT`.
    Input = 0,
    /// `ERTS_PORT_TASK_OUTPUT`.
    Output = 1,
    /// `ERTS_PORT_TASK_TIMEOUT`.
    Timeout,
    /// `ERTS_PORT_TASK_DIST_CMD`.
    DistCmd,
    /// `ERTS_PORT_TASK_PROC_SIG`.
    ProcSig,
}

/// `ErtsPortTaskTypeData`.
pub(super) enum ErtsPortTaskTypeData {
    /// Timeout and dist command tasks carry no data.
    None,
    /// `td.io`: the event and whether a scheduler pollset reported it (`is_scheduler_event`).
    Io { fd: i32, is_scheduler_event: bool },
    /// `td.psig`: the callback and its `ErtsProc2PortSigData`.
    Psig {
        callback: SigCallback,
        data: ProcSigData,
    },
}

/// Layout of `[ErlIOVec | SysIOVec[entries] | *mut ErlDrvBinary[entries]]` placed in `TMP` or
/// after an `ErtsPortTask` (`erts_port_task_alloc_p2p_sig_data_extra`).
// Port of erts/emulator/beam/io.c:1620,1793 (erts_port_output_async, erts_port_output), OTP-29.1.1.
fn iovec_extra_layout(entries: usize) -> (Layout, usize, usize) {
    let ev_layout = Layout::new::<ErlIOVec>();
    let iov_layout = Layout::array::<SysIOVec>(entries).expect("SysIOVec array layout");
    let binv_layout = Layout::array::<*mut ErlDrvBinary>(entries).expect("binv array layout");
    let (l1, iov_offset) = ev_layout.extend(iov_layout).expect("ev + iov layout");
    let (l2, binv_offset) = l1.extend(binv_layout).expect("ev + iov + binv layout");
    (l2, iov_offset, binv_offset)
}

// Port of erts/emulator/beam/erl_port_task.c (erts_port_task_alloc_p2p_sig_data_extra).
fn port_task_alloc_p2p_sig_data_extra(layout: Layout) -> (NonNull<ErtsPortTask>, NonNull<u8>) {
    let (total, offset) = Layout::new::<ErtsPortTask>()
        .extend(layout)
        .expect("port task + outputv layout");
    let block = erts_alloc_fnf(ErtsAlcType::PORT_TASK, total.size())
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::PORT_TASK, total.size()));
    // SAFETY: the allocated block includes the aligned extra tail at offset.
    let extra = unsafe { block.add(offset) };
    (block.cast(), extra)
}

fn alloc_cbin(csize: usize) -> *mut ErlDrvBinary {
    if csize == 0 {
        return ptr::null_mut();
    }
    let cbin = binary::alloc_binary(csize);
    if cbin.is_null() {
        erts_alloc_enomem(ErtsAlcType::DRV_BINARY, csize);
    }
    cbin
}

/// The `ErlIOVec` and copy binary placed after an outputv task by
/// `erts_port_task_alloc_p2p_sig_data_extra`.
// Port of erts/emulator/beam/io.c:1413 (cleanup_scheduled_outputv) and erl_port.h
// (ErtsProc2PortSigData.u.outputv), OTP-29.1.1.
pub(crate) struct ScheduledOutputv {
    evp: Cell<Option<NonNull<ErlIOVec>>>,
    cbin: Cell<*mut ErlDrvBinary>,
}

impl ScheduledOutputv {
    fn new(evp: NonNull<ErlIOVec>, cbin: *mut ErlDrvBinary) -> Self {
        Self {
            evp: Cell::new(Some(evp)),
            cbin: Cell::new(cbin),
        }
    }

    /// Borrow the task's `ErlIOVec` mutably for `call_driver_outputv`.
    pub(crate) fn with_ev_mut<R>(&self, f: impl FnOnce(&mut ErlIOVec) -> R) -> R {
        let mut evp = self.evp.get().expect("outputv task has an ErlIOVec");
        // SAFETY: `evp` points into the extra tail of this live task; the atomic task state
        // admits a single consumer executing the signal callback.
        f(unsafe { evp.as_mut() })
    }

    /// `cleanup_scheduled_outputv(ev, cbinp)`: release every referenced binary in `binv[1..]`
    /// and the common copy binary.
    // Port of erts/emulator/beam/io.c:1413 (cleanup_scheduled_outputv), OTP-29.1.1.
    pub(crate) fn cleanup(&self) {
        if let Some(evp) = self.evp.take() {
            let cbin = self.cbin.replace(ptr::null_mut());
            // SAFETY: `evp` points into the extra tail of this live task and holds one reference
            // count on every non-null `binv[1..vsize]` plus `cbin`.
            unsafe {
                let ev = evp.as_ref();
                for i in 1..(ev.vsize as usize) {
                    binary::free_binary(*ev.binv.add(i));
                }
            }
            binary::free_binary(cbin);
        }
    }
}

impl Drop for ScheduledOutputv {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// `SysIOVec ivs[SMALL_WRITE_VEC]; ErlDrvBinary* bvs[SMALL_WRITE_VEC];` of
/// `erts_port_output`'s frame: uninitialized until `erts_ioq_iodata_to_vec` fills them.
// Port of erts/emulator/beam/io.c (erts_port_output: ivs, bvs), OTP-29.1.1.
pub(crate) struct SmallWriteVec {
    ev: MaybeUninit<ErlIOVec>,
    iov: [MaybeUninit<SysIOVec>; SMALL_WRITE_VEC],
    binv: [MaybeUninit<*mut ErlDrvBinary>; SMALL_WRITE_VEC],
    bytes: [MaybeUninit<u8>; 128],
}

impl SmallWriteVec {
    #[inline(always)]
    pub(crate) fn new() -> Self {
        Self {
            ev: MaybeUninit::uninit(),
            iov: [const { MaybeUninit::uninit() }; SMALL_WRITE_VEC],
            binv: [const { MaybeUninit::uninit() }; SMALL_WRITE_VEC],
            bytes: [const { MaybeUninit::uninit() }; 128],
        }
    }
}

/// Immediate `outputv` command buffer in the caller's [`SmallWriteVec`]
/// (`vsize < SMALL_WRITE_VEC`) or in `TMP`, promoted into an `ErtsPortTask` with extra tail if
/// the immediate call cannot run.
// Port of erts/emulator/beam/io.c:1777-1993 (erts_port_output outputv path), OTP-29.1.1.
pub(crate) struct OutputvBuf<'a> {
    evp: NonNull<ErlIOVec>,
    default: NonNull<ErlIOVec>,
    extra: Option<(Layout, usize, usize)>,
    cbin: *mut ErlDrvBinary,
    /// Bytes in `small.bytes`, which the entries without a binary name.
    stack_copy: usize,
    small: PhantomData<&'a mut SmallWriteVec>,
}

impl<'a> OutputvBuf<'a> {
    /// Scan `data` once (`erts_ioq_iodata_vec_len`), decide packing, allocate one `cbin` if
    /// needed, and fill the vector (`erts_ioq_iodata_to_vec`) into `small` or a `TMP` block.
    /// `tcp`: the driver reads the bytes that go to `cbin` before it returns, so those of a
    /// short command stay in `small`, and one pass is enough.
    pub(crate) fn build(data: Term, small: &'a mut SmallWriteVec, tcp: bool) -> Option<Self> {
        if tcp {
            let iov = small.iov.as_mut_ptr().cast::<SysIOVec>();
            let binv = small.binv.as_mut_ptr().cast::<*mut ErlDrvBinary>();
            // SAFETY: both arrays have a reserved head and SMALL_WRITE_VEC - 1 entries after it.
            let built = unsafe {
                iov.write(SysIOVec::EMPTY);
                binv.write(ptr::null_mut());
                erts_ioq_small_iodata_to_vec(
                    data,
                    iov.add(1),
                    binv.add(1).cast(),
                    SMALL_WRITE_VEC - 1,
                    small.bytes.as_mut_ptr().cast(),
                    small.bytes.len(),
                    true,
                )
            };
            if let Some(vec) = built {
                let evp = NonNull::from(small.ev.write(ErlIOVec {
                    vsize: vec.vlen as i32 + 1,
                    size: vec.total_size,
                    iov,
                    binv,
                }));
                return Some(Self {
                    evp,
                    default: evp,
                    extra: None,
                    cbin: ptr::null_mut(),
                    stack_copy: vec.copied,
                    small: PhantomData,
                });
            }
        }
        let len = erts_ioq_iodata_vec_len(data, ERL_SMALL_IO_BIN_LIMIT)?;
        let extra = (len.vsize >= SMALL_WRITE_VEC).then(|| iovec_extra_layout(len.vsize + 1));
        let default = NonNull::from(&mut small.ev).cast();
        let (evp, ivp, bvp) = if len.vsize < SMALL_WRITE_VEC {
            (
                default,
                small.iov.as_mut_ptr().cast::<SysIOVec>(),
                small.binv.as_mut_ptr().cast::<*mut ErlDrvBinary>(),
            )
        } else {
            let (layout, iov_offset, binv_offset) = extra.expect("large vector layout");
            let block = erts_alloc_fnf(ErtsAlcType::TMP, layout.size())
                .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::TMP, layout.size()));
            let base = block.as_ptr();
            (
                block.cast(),
                base.wrapping_add(iov_offset).cast(),
                base.wrapping_add(binv_offset).cast(),
            )
        };
        let (csize, blimit) = if len.vsize < SMALL_WRITE_VEC {
            (len.csize, 0)
        } else {
            (len.pcsize, ERL_SMALL_IO_BIN_LIMIT)
        };
        let cbin = alloc_cbin(csize);
        let vector = Self {
            evp,
            default,
            extra,
            cbin,
            stack_copy: 0,
            small: PhantomData,
        };
        // SAFETY: the selected storage has one reserved head, followed by at least len.vsize
        // entries in each array. The optional cbin holds csize writable bytes.
        unsafe {
            ivp.write(SysIOVec::EMPTY);
            bvp.write(ptr::null_mut());
            let vlen = erts_ioq_iodata_to_vec(
                data,
                ivp.add(1),
                bvp.add(1).cast(),
                cbin.cast(),
                blimit,
                true,
            );
            if vlen < 0 {
                return None;
            }
            evp.as_ptr().write(ErlIOVec {
                vsize: vlen + 1,
                size: len.total_size,
                iov: ivp,
                binv: bvp,
            });
        }
        Some(vector)
    }

    /// Borrow the `ErlIOVec` mutably for an immediate `call_driver_outputv`.
    #[inline(always)]
    pub(crate) fn ev_mut(&mut self) -> &mut ErlIOVec {
        // SAFETY: build initialized evp and its arrays in the borrowed stack or TMP block.
        unsafe { self.evp.as_mut() }
    }

    /// Give the bytes in `small` the driver binary erts copies them to, for port tracing and
    /// scheduled output.
    pub(crate) fn own_stack_copy(&mut self) {
        let copied = std::mem::take(&mut self.stack_copy);
        if copied == 0 {
            return;
        }
        let cbin = alloc_cbin(copied);
        let mut bytes = binary::bytes_ptr(cbin);
        let ev = self.ev_mut();
        // SAFETY: build initialized vsize entries. Those without a binary name the copied bytes,
        // one after the other and `copied` in all, and the new driver binary has room for them.
        unsafe {
            for i in 1..ev.vsize as usize {
                if (*ev.binv.add(i)).is_null() {
                    let iov = &mut *ev.iov.add(i);
                    ptr::copy_nonoverlapping(iov.iov_base.cast::<u8>(), bytes, iov.iov_len);
                    iov.iov_base = bytes.cast();
                    bytes = bytes.add(iov.iov_len);
                    ev.binv.add(i).write(cbin);
                }
            }
        }
        self.cbin = cbin;
    }

    /// Retain all binaries in `binv[1..]` and move the vector into a newly allocated
    /// `ErtsPortTask` with inline extra tail (`erts_port_task_alloc_p2p_sig_data_extra`).
    // Port of erts/emulator/beam/io.c:1928-1993, OTP-29.1.1.
    pub(super) fn into_task(
        mut self,
        make_data: impl FnOnce(usize, ScheduledOutputv) -> ProcSigData,
        callback: SigCallback,
        flags: u32,
    ) -> TaskPtr {
        self.own_stack_copy();
        // SAFETY: evp and its vsize initialized entries stay live in self until copied.
        unsafe {
            let ev = self.evp.as_ref();
            let vsize = ev.vsize as usize;
            for i in 1..vsize {
                let bin = *ev.binv.add(i);
                if !bin.is_null() {
                    binary::inc_refc(bin);
                }
            }
            let (layout, iov_offset, binv_offset) =
                self.extra.unwrap_or_else(|| iovec_extra_layout(vsize));
            let (block, extra) = port_task_alloc_p2p_sig_data_extra(layout);
            let new_evp = extra.cast::<ErlIOVec>();
            let extra = extra.as_ptr();
            let ivp = extra.add(iov_offset).cast::<SysIOVec>();
            let bvp = extra.add(binv_offset).cast::<*mut ErlDrvBinary>();
            if self.evp != self.default {
                ptr::copy_nonoverlapping(self.evp.as_ptr().cast::<u8>(), extra, layout.size());
            } else {
                ptr::copy_nonoverlapping(self.evp.as_ptr(), new_evp.as_ptr(), 1);
                ptr::copy_nonoverlapping(ev.iov, ivp, vsize);
                ptr::copy_nonoverlapping(ev.binv, bvp, vsize);
            }
            (*new_evp.as_ptr()).iov = ivp;
            (*new_evp.as_ptr()).binv = bvp;
            let cbin = std::mem::replace(&mut self.cbin, ptr::null_mut());
            let data = make_data(ev.size, ScheduledOutputv::new(new_evp, cbin));
            block.as_ptr().write(ErtsPortTask {
                state: AtomicU32::new(STATE_SCHEDULED),
                ty: ErtsPortTaskType::ProcSig,
                next: AtomicPtr::new(ptr::null_mut()),
                handle: AtomicPtr::new(ptr::null_mut()),
                flags,
                td: ErtsPortTaskTypeData::Psig { callback, data },
                release: UnsafeCell::new(MaybeUninit::uninit()),
            });
            TaskPtr(block)
        }
    }
}

impl Drop for OutputvBuf<'_> {
    fn drop(&mut self) {
        binary::free_binary(self.cbin);
        if self.evp != self.default {
            std::hint::cold_path();
            erts_free(ErtsAlcType::TMP, self.evp.cast());
        }
    }
}

/// Build a forced-scheduled `erts_port_output` vector in the task's extra tail.
// Port of erts/emulator/beam/io.c:1793-1866 (erts_port_output), OTP-29.1.1.
pub(super) fn port_task_build_outputv(
    data_term: Term,
    make_data: impl FnOnce(usize, ScheduledOutputv) -> ProcSigData,
    callback: SigCallback,
    flags: u32,
) -> Option<TaskPtr> {
    let len = erts_ioq_iodata_vec_len(data_term, ERL_SMALL_IO_BIN_LIMIT)?;
    let (layout, iov_offset, binv_offset) = iovec_extra_layout(len.vsize + 1);
    let (block, extra) = port_task_alloc_p2p_sig_data_extra(layout);
    let (csize, blimit) = if len.vsize < SMALL_WRITE_VEC {
        (len.csize, 0)
    } else {
        (len.pcsize, ERL_SMALL_IO_BIN_LIMIT)
    };
    let cbin = alloc_cbin(csize);
    // SAFETY: the tail has the computed offsets and enough entries for the packed vector.
    unsafe {
        port_task_write_outputv(
            (block, extra, iov_offset, binv_offset),
            (data_term, len.total_size),
            cbin,
            blimit,
            make_data,
            callback,
            flags,
        )
    }
}

/// Build an `erts_port_output_async` vector using the packed allocation size.
// Port of erts/emulator/beam/io.c:1593-1656 (erts_port_output_async), OTP-29.1.1.
pub(super) fn port_task_build_outputv_async(
    data_term: Term,
    make_data: impl FnOnce(usize, ScheduledOutputv) -> ProcSigData,
    callback: SigCallback,
    flags: u32,
) -> Option<TaskPtr> {
    let len = erts_ioq_iodata_vec_len(data_term, ERL_SMALL_IO_BIN_LIMIT)?;
    let (vsize, csize, blimit) = if len.vsize < SMALL_WRITE_VEC {
        (len.vsize, len.csize, 0)
    } else {
        (len.pvsize + 1, len.pcsize, ERL_SMALL_IO_BIN_LIMIT)
    };
    let cbin = alloc_cbin(csize);
    let (layout, iov_offset, binv_offset) = iovec_extra_layout(vsize + 1);
    let (block, extra) = port_task_alloc_p2p_sig_data_extra(layout);
    // SAFETY: the tail has the computed offsets and vsize + 1 entries in each array.
    unsafe {
        port_task_write_outputv(
            (block, extra, iov_offset, binv_offset),
            (data_term, len.total_size),
            cbin,
            blimit,
            make_data,
            callback,
            flags,
        )
    }
}

// Port of erts/emulator/beam/io.c:1629-1659,1834-1866 (outputv task vector emission).
unsafe fn port_task_write_outputv(
    (block, extra, iov_offset, binv_offset): (NonNull<ErtsPortTask>, NonNull<u8>, usize, usize),
    (data_term, size): (Term, usize),
    cbin: *mut ErlDrvBinary,
    blimit: usize,
    make_data: impl FnOnce(usize, ScheduledOutputv) -> ProcSigData,
    callback: SigCallback,
    flags: u32,
) -> Option<TaskPtr> {
    // SAFETY: the caller provided aligned storage for the vector and its arrays, and the
    // optional cbin has the copy area sized by erts_ioq_iodata_vec_len.
    unsafe {
        let evp = extra.cast::<ErlIOVec>();
        let ivp = extra.as_ptr().add(iov_offset).cast::<SysIOVec>();
        let bvp = extra.as_ptr().add(binv_offset).cast::<*mut ErlDrvBinary>();
        *ivp = SysIOVec::EMPTY;
        *bvp = ptr::null_mut();
        let vlen = erts_ioq_iodata_to_vec(
            data_term,
            ivp.add(1),
            bvp.add(1).cast(),
            cbin.cast(),
            blimit,
            true,
        );
        if vlen < 0 {
            erts_free(ErtsAlcType::PORT_TASK, block.cast());
            binary::free_binary(cbin);
            return None;
        }
        let vsize = vlen + 1;
        evp.as_ptr().write(ErlIOVec {
            vsize,
            size,
            iov: ivp,
            binv: bvp,
        });
        for i in 1..(vsize as usize) {
            let bin = *bvp.add(i);
            if !bin.is_null() {
                binary::inc_refc(bin);
            }
        }
        let data = make_data(size, ScheduledOutputv::new(evp, cbin));
        block.as_ptr().write(ErtsPortTask {
            state: AtomicU32::new(STATE_SCHEDULED),
            ty: ErtsPortTaskType::ProcSig,
            next: AtomicPtr::new(ptr::null_mut()),
            handle: AtomicPtr::new(ptr::null_mut()),
            flags,
            td: ErtsPortTaskTypeData::Psig { callback, data },
            release: UnsafeCell::new(MaybeUninit::uninit()),
        });
    }
    Some(TaskPtr(block))
}

/// Inline stack limit for immediate flat `output` calls (single pass, no heap allocation).
const SMALL_OUTPUT_BUF: usize = 1024;

/// Flat buffer of a scheduled `output` signal (`ERTS_ALC_T_DRV_CMD_DATA`, `size + 1` bytes).
// Port of erts/emulator/beam/io.c:1525 (cleanup_scheduled_output) and :2008, OTP-29.1.1.
pub(crate) struct ScheduledOutput {
    buf: Cell<Option<NonNull<u8>>>,
    size: usize,
}

impl ScheduledOutput {
    /// Size `data` and flatten it directly into one `ERTS_ALC_T_DRV_CMD_DATA` allocation.
    pub(crate) fn build(data: Term) -> Option<Self> {
        let size = erts_iolist_size(data)?;
        let alloc = size.checked_add(1)?;
        let ptr = erts_alloc_fnf(ErtsAlcType::DRV_CMD_DATA, alloc)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::DRV_CMD_DATA, alloc));
        // SAFETY: `ptr` has `size + 1` writable bytes.
        match unsafe { erts_iolist_to_buf_raw(data, ptr.as_ptr(), size) } {
            IolistToBuf::Ok(written) => {
                debug_assert_eq!(written, size);
                Some(Self {
                    buf: Cell::new(Some(ptr)),
                    size: written,
                })
            }
            IolistToBuf::Overflow | IolistToBuf::TypeError => {
                erts_free(ErtsAlcType::DRV_CMD_DATA, ptr);
                None
            }
        }
    }

    /// Payload byte length.
    pub(crate) fn size(&self) -> usize {
        self.size
    }

    /// Borrow the flattened bytes mutably for `call_driver_output`.
    pub(crate) fn with_slice_mut<R>(&self, f: impl FnOnce(&mut [u8]) -> R) -> R {
        let ptr = self.buf.get().expect("output task has a buffer");
        // SAFETY: `ptr` holds `size` initialized bytes (plus 1 guard byte) owned exclusively
        // by the signal callback consumer.
        let slice = unsafe { std::slice::from_raw_parts_mut(ptr.as_ptr(), self.size) };
        f(slice)
    }

    /// `cleanup_scheduled_output(bufp)`: free `ERTS_ALC_T_DRV_CMD_DATA`.
    pub(crate) fn cleanup(&self) {
        if let Some(ptr) = self.buf.take() {
            erts_free(ErtsAlcType::DRV_CMD_DATA, ptr);
        }
    }
}

impl Drop for ScheduledOutput {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// Immediate flat `output` buffer: stack-allocated up to `SMALL_OUTPUT_BUF` (one pass),
/// otherwise `ERTS_ALC_T_TMP` (`size + 1` bytes), promoted to `DRV_CMD_DATA` if scheduled.
// Port of erts/emulator/beam/io.c:2025-2091 (erts_port_output flat path), OTP-29.1.1.
#[allow(clippy::large_enum_variant)]
pub(crate) enum OutputBuf {
    Stack {
        buf: [MaybeUninit<u8>; SMALL_OUTPUT_BUF + 1],
        size: usize,
    },
    Tmp {
        ptr: NonNull<u8>,
        size: usize,
    },
}

impl OutputBuf {
    /// Flatten `data` in one pass when it fits in `SMALL_OUTPUT_BUF`, else size + `TMP` alloc.
    pub(crate) fn build_try_call(data: Term) -> Option<Self> {
        let mut buf = [MaybeUninit::<u8>::uninit(); SMALL_OUTPUT_BUF + 1];
        // SAFETY: `buf` has `SMALL_OUTPUT_BUF` writable bytes (plus 1 guard byte).
        match unsafe { erts_iolist_to_buf_raw(data, buf.as_mut_ptr().cast(), SMALL_OUTPUT_BUF) } {
            IolistToBuf::Ok(size) => Some(Self::Stack { buf, size }),
            IolistToBuf::TypeError => None,
            IolistToBuf::Overflow => {
                let size = erts_iolist_size(data)?;
                let alloc = size.checked_add(1)?;
                let ptr = erts_alloc_fnf(ErtsAlcType::TMP, alloc)
                    .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::TMP, alloc));
                // SAFETY: `ptr` has `size + 1` writable bytes.
                match unsafe { erts_iolist_to_buf_raw(data, ptr.as_ptr(), size) } {
                    IolistToBuf::Ok(written) => {
                        debug_assert_eq!(written, size);
                        Some(Self::Tmp { ptr, size: written })
                    }
                    IolistToBuf::Overflow | IolistToBuf::TypeError => {
                        erts_free(ErtsAlcType::TMP, ptr);
                        None
                    }
                }
            }
        }
    }

    /// Mutable view of the flattened bytes (`0..size`, with 1 guard byte valid after `size`).
    pub(crate) fn as_slice_mut(&mut self) -> &mut [u8] {
        match self {
            Self::Stack { buf, size } => {
                // SAFETY: `0..*size` were initialized by `erts_iolist_to_buf_raw`.
                unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr().cast(), *size) }
            }
            Self::Tmp { ptr, size } => {
                // SAFETY: `0..*size` were initialized by `erts_iolist_to_buf_raw`.
                unsafe { std::slice::from_raw_parts_mut(ptr.as_ptr(), *size) }
            }
        }
    }

    /// Promote to a `DRV_CMD_DATA` allocation when the immediate call cannot run.
    pub(crate) fn into_scheduled(mut self) -> ScheduledOutput {
        let src = self.as_slice_mut();
        let size = src.len();
        let alloc = size + 1;
        let ptr = erts_alloc_fnf(ErtsAlcType::DRV_CMD_DATA, alloc)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::DRV_CMD_DATA, alloc));
        if size > 0 {
            // SAFETY: `ptr` is freshly allocated for `size + 1` bytes and disjoint from `src`.
            unsafe { ptr::copy_nonoverlapping(src.as_ptr(), ptr.as_ptr(), size) };
        }
        ScheduledOutput {
            buf: Cell::new(Some(ptr)),
            size,
        }
    }
}

impl Drop for OutputBuf {
    fn drop(&mut self) {
        if let Self::Tmp { ptr, .. } = self {
            erts_free(ErtsAlcType::TMP, *ptr);
        }
    }
}

/// `ErtsPortTask`. `u.alive` and `u.release` are separate fields here; the release node is
/// only written once the task left every queue.
pub(super) struct ErtsPortTask {
    state: AtomicU32,
    ty: ErtsPortTaskType,
    /// `u.alive.next`: the next task in the queue this task is in, under the scheduler lock.
    next: AtomicPtr<ErtsPortTask>,
    /// `u.alive.handle`: the handle `set_handle` published, null for a temporary handle.
    handle: AtomicPtr<ErtsPortTaskHandle>,
    /// `u.alive.flags`: `ERTS_PT_FLG_*`.
    flags: u32,
    /// `u.alive.td`: metadata can be read by queue owners; only the state winner runs the
    /// callback and consumes its payload.
    td: ErtsPortTaskTypeData,
    /// `u.release`.
    release: UnsafeCell<MaybeUninit<ErtsThrPrgrLaterOp>>,
}

/// A pointer to a live `ErtsPortTask`: a task stays live while it is in a queue, and after
/// it left the queues until thread progress has run its free later op.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
pub(super) struct TaskPtr(NonNull<ErtsPortTask>);

// SAFETY: tasks move between scheduler threads in queues guarded by the port scheduler lock;
// shared fields are atomics and `td` is touched only by the thread that won the state.
unsafe impl Send for TaskPtr {}

impl std::ops::Deref for TaskPtr {
    type Target = ErtsPortTask;

    fn deref(&self) -> &ErtsPortTask {
        // SAFETY: a TaskPtr is created by port_task_alloc and used only while the task is in
        // a queue, owned by the thread that took it out, or read under a thread-progress
        // delay; it is freed only by port_task_free or the thread-progress later op.
        unsafe { self.0.as_ref() }
    }
}

impl ErtsPortTask {
    pub(super) fn ty(&self) -> ErtsPortTaskType {
        self.ty
    }

    pub(super) fn flags(&self) -> u32 {
        self.flags
    }

    pub(super) fn state(&self) -> u32 {
        self.state.load(Ordering::Acquire)
    }

    /// `erts_atomic32_cmpxchg_nob(&ptp->state, to, ERTS_PT_STATE_SCHEDULED)`.
    pub(super) fn claim(&self, to: u32) -> bool {
        self.state
            .compare_exchange(STATE_SCHEDULED, to, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub(super) fn set_state(&self, state: u32) {
        self.state.store(state, Ordering::Release);
    }

    pub(super) fn next(&self) -> Option<TaskPtr> {
        NonNull::new(self.next.load(Ordering::Relaxed)).map(TaskPtr)
    }

    pub(super) fn set_next(&self, next: Option<TaskPtr>) {
        self.next.store(
            next.map_or(ptr::null_mut(), |t| t.0.as_ptr()),
            Ordering::Relaxed,
        );
    }

    /// `task_caller`: the sender of a process to port signal.
    // Port of erts/emulator/beam/erl_port_task.c (task_caller), OTP-29.1.1.
    pub(super) fn caller(&self) -> crate::Pid {
        match &self.td {
            ErtsPortTaskTypeData::Psig { data, .. } => crate::Pid::from_data(data.caller),
            _ => unreachable!("caller of a non-process-signal port task"),
        }
    }

    /// `erts_proc2port_sig_command_data_size`.
    pub(super) fn size(&self) -> usize {
        match &self.td {
            ErtsPortTaskTypeData::Psig { data, .. } => data.command_data_size(),
            _ => 0,
        }
    }

    /// `td.io.event`.
    pub(super) fn io_fd(&self) -> i32 {
        match &self.td {
            ErtsPortTaskTypeData::Io { fd, .. } => *fd,
            _ => unreachable!("I/O data of a non-I/O port task"),
        }
    }

    /// `td.io.is_scheduler_event`.
    pub(super) fn is_scheduler_event(&self) -> bool {
        match &self.td {
            ErtsPortTaskTypeData::Io {
                is_scheduler_event, ..
            } => *is_scheduler_event,
            _ => unreachable!("I/O data of a non-I/O port task"),
        }
    }

    /// Invoke `td.psig.callback` with its inline data, owned by the task's state winner.
    pub(super) fn invoke_signal(&self, port: Option<Port>, state: u32, op: SigOp) -> i32 {
        let ErtsPortTaskTypeData::Psig { callback, data } = &self.td else {
            unreachable!("process signal callback of a non-signal port task");
        };
        callback(port, state, op, data)
    }
}

/// `sspa_data_port_task_pre__`: the thread-preferred pool of `ErtsPortTask` blocks.
// Port of erts/emulator/beam/erl_port_task.c (ERTS_THR_PREF_QUICK_ALLOC_IMPL(port_task,
// ErtsPortTask, 1000, ERTS_ALC_T_PORT_TASK)), OTP-29.1.1.
static PORT_TASK_PRE: InitOnceStatic<SspaPool> = InitOnceStatic::new();

thread_local! {
    /// `erts_tsd_get(sspa_data_port_task_pre__->tsd_key)`: this thread's 1-based pool id, 0 when
    /// the thread did not run `erts_port_task_pre_alloc_init_thread`.
    static PORT_TASK_PRE_ID: Cell<usize> = const { Cell::new(0) };
}

/// `init_port_task_alloc(nthreads)`: one pool chunk per scheduler, poll thread and the first
/// aux thread.
// Port of erts/emulator/beam/erl_port_task.c (erts_port_task_init: init_port_task_alloc) and
// erl_alloc.h (ERTS_THR_PREF_PRE_ALLOC_IMPL: init_##NAME##_alloc), OTP-29.1.1.
pub(super) fn init_port_task_alloc(nthreads: usize) {
    const _: () = assert!(align_of::<ErtsPortTask>() <= 8);
    let bytes = size_of::<ErtsPortTask>();
    let pool = SspaPool::new(bytes, 1000, nthreads)
        .unwrap_or_else(|| erts_alloc_enomem(ErtsAlcType::PRE_ALLOC_DATA, bytes * 1000));
    PORT_TASK_PRE.init(pool);
}

/// Give the calling thread its own chunk of the port task pool.
// Port of erts/emulator/beam/erl_alloc.h (ERTS_THR_PREF_PRE_ALLOC_IMPL:
// erts_##NAME##_alloc_init_thread) for port_task, OTP-29.1.1.
pub(crate) fn erts_port_task_pre_alloc_init_thread() {
    let Some(id) = PORT_TASK_PRE.get().init_thread_id() else {
        arinsal_term::erts_exit(
            arinsal_term::ExitMode::Abort,
            "erl_port_task.c:erts_port_task_pre_alloc_init_thread(): Too many threads for 'port_task_pre'\n",
        )
    };
    PORT_TASK_PRE_ID.set(id);
}

/// `port_task_alloc()` with the fields `erts_port_task_schedule` / `p2p_sig_data_init` set.
// Port of erts/emulator/beam/erl_port_task.c (port_task_alloc, erts_port_task_schedule,
// p2p_sig_data_init) and erl_alloc.h (ERTS_THR_PREF_QUICK_ALLOC_IMPL: NAME##_alloc,
// NAME##_pre_alloc), OTP-29.1.1.
pub(super) fn port_task_alloc(
    ty: ErtsPortTaskType,
    flags: u32,
    td: ErtsPortTaskTypeData,
) -> TaskPtr {
    let bytes = size_of::<ErtsPortTask>();
    let id = PORT_TASK_PRE_ID.get();
    let pre = (id != 0)
        .then(|| PORT_TASK_PRE.get().alloc(id - 1))
        .flatten();
    let block = pre
        .unwrap_or_else(|| {
            erts_alloc_fnf(ErtsAlcType::PORT_TASK, bytes)
                .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::PORT_TASK, bytes))
        })
        .cast::<ErtsPortTask>();
    // SAFETY: `block` holds an aligned, unpublished `ErtsPortTask`.
    unsafe {
        block.as_ptr().write(ErtsPortTask {
            state: AtomicU32::new(STATE_SCHEDULED),
            ty,
            next: AtomicPtr::new(ptr::null_mut()),
            handle: AtomicPtr::new(ptr::null_mut()),
            flags,
            td,
            release: UnsafeCell::new(MaybeUninit::uninit()),
        });
    }
    TaskPtr(block)
}

// Port of erts/emulator/beam/erl_port_task.c (erts_port_task_alloc_p2p_sig_data and
// p2p_sig_data_init), OTP-29.1.1.
pub(super) fn port_task_alloc_p2p_sig_data(
    data: ProcSigData,
    callback: SigCallback,
    flags: u32,
) -> TaskPtr {
    port_task_alloc(
        ErtsPortTaskType::ProcSig,
        flags,
        ErtsPortTaskTypeData::Psig { callback, data },
    )
}

/// `port_task_free(ptp)`: the task was never published or every queue and handle released it.
/// A pool block goes back to its owning thread's chunk (a remote free from another thread),
/// any other block (`erts_port_task_alloc_p2p_sig_data_extra`, pool exhausted) to `erts_free`.
// Port of erts/emulator/beam/erl_alloc.h (ERTS_THR_PREF_QUICK_ALLOC_IMPL: NAME##_free,
// NAME##_pre_free: erts_sspa_free(data, id - 1, p)), OTP-29.1.1.
pub(super) fn port_task_free(task: TaskPtr) {
    // SAFETY: the caller owns the last reference to the block allocated by port_task_alloc.
    unsafe { ptr::drop_in_place(task.0.as_ptr()) };
    let block = task.0.cast::<u8>();
    let cix = PORT_TASK_PRE_ID.get() as isize - 1;
    if !PORT_TASK_PRE.get().free(cix, block) {
        erts_free(ErtsAlcType::PORT_TASK, block);
    }
}

/// `schedule_port_task_free(ptp)`: free the task after thread progress, so handle readers that
/// delay thread progress may still read it.
pub(super) fn schedule_port_task_free(task: TaskPtr) {
    let lop = task.release.get().cast::<ErtsThrPrgrLaterOp>();
    // SAFETY: the task left every queue and its owner gave it up; `u.release` is unused until
    // now and lives in the task block until call_port_task_free.
    unsafe { lop.write(ErtsThrPrgrLaterOp::new()) };
    crate::erl_process::erts_schedule_thr_prgr_later_cleanup_op(
        call_port_task_free,
        task.0.as_ptr().cast(),
        lop,
        size_of::<ErtsPortTask>(),
    );
}

fn call_port_task_free(task: *mut ()) {
    // SAFETY: the later op owns the task scheduled for freeing by schedule_port_task_free.
    port_task_free(TaskPtr(unsafe { NonNull::new_unchecked(task.cast()) }));
}

/// `ErtsPortTaskHandle`: an atomic pointer to the scheduled task, null when none is.
#[derive(Default)]
pub struct ErtsPortTaskHandle(AtomicPtr<ErtsPortTask>);

// SAFETY: the handle is a single atomic word; the task it names is only dereferenced under the
// rules of TaskPtr.
unsafe impl Send for ErtsPortTaskHandle {}
// SAFETY: as above.
unsafe impl Sync for ErtsPortTaskHandle {}

impl ErtsPortTaskHandle {
    /// `erts_port_task_handle_init`.
    pub const fn new() -> Self {
        Self(AtomicPtr::new(ptr::null_mut()))
    }

    /// `erts_port_task_is_scheduled`.
    pub fn is_scheduled(&self) -> bool {
        !self.0.load(Ordering::Acquire).is_null()
    }

    /// `handle2task`: the caller delays thread progress while it uses the task.
    pub(super) fn handle2task(&self) -> Option<TaskPtr> {
        let task = self.0.load(Ordering::Acquire);
        if input_slot::is_in_port(task) {
            return None;
        }
        NonNull::new(task).map(TaskPtr)
    }

    /// `reset_port_task_handle`.
    pub(crate) fn reset(&self) {
        self.0.store(ptr::null_mut(), Ordering::Release);
    }

    fn publish(&self, task: TaskPtr) {
        self.0.store(task.0.as_ptr(), Ordering::Release);
    }
}

impl std::fmt::Debug for ErtsPortTaskHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ErtsPortTaskHandle")
            .field("scheduled", &self.is_scheduled())
            .finish()
    }
}

/// `set_handle(ptp, pthp)`: the holder of `pthp` keeps it in place until the task resets it
/// or the task is aborted.
pub(super) fn set_handle(task: TaskPtr, pthp: Option<&ErtsPortTaskHandle>) {
    task.handle.store(
        pthp.map_or(ptr::null_mut(), |h| ptr::from_ref(h).cast_mut()),
        Ordering::Relaxed,
    );
    if let Some(pthp) = pthp {
        pthp.publish(task);
    }
}

/// `set_tmp_handle(ptp, pthp)`: the task does not know the handle; the caller aborts the task
/// or detaches the handle before thread progress.
pub(super) fn set_tmp_handle(task: TaskPtr, pthp: Option<&ErtsPortTaskHandle>) {
    task.handle.store(ptr::null_mut(), Ordering::Relaxed);
    if let Some(pthp) = pthp {
        pthp.publish(task);
    }
}

/// `reset_executed_io_task_handle(prt, ptp)`.
// Port of erts/emulator/beam/erl_port_task.c:589 (reset_executed_io_task_handle), OTP-29.1.1.
pub(super) fn reset_executed_io_task_handle(port: Port, task: TaskPtr) {
    // erl_check_io.c erts_io_notify_port_task_executed: the handle of an I/O task is the
    // `task` field of the `ErtsIoTask` of its direction (`ErtsContainerStruct(pthp, ErtsIoTask,
    // task)`; `task` is at offset 0).
    let itp = task
        .handle
        .load(Ordering::Relaxed)
        .cast::<crate::drv::select::ErtsIoTask>();
    // SAFETY: an I/O task's handle is `iniotask.task`/`outiotask.task` of the select state
    // (`iready`/`oready`), which keeps its `ErtsIoTask` in place while the task is scheduled
    // (`check_fd_cleanup` waits for `!is_iotask_active`); only the owner of the task's state
    // resets it.
    if let Some(itp) = unsafe { itp.as_ref() } {
        debug_assert!(itp.task.handle2task() == Some(task));
        io_task_done(port, task.ty() as usize, itp, task.is_scheduler_event());
    }
}

/// The rest of `reset_executed_io_task_handle` once the `ErtsIoTask` is known.
pub(super) fn io_task_done(
    port: Port,
    dir: usize,
    itp: &crate::drv::select::ErtsIoTask,
    is_scheduler_event: bool,
) {
    if !is_scheduler_event {
        crate::drv::select::io_task_executed(dir, itp);
    } else if port.check_fd_cleanup_flag() {
        crate::drv::select::io_task_executed(dir, itp);
        port.clear_check_fd_cleanup();
    } else {
        // Scheduler pollset keeps the fd active; skip fd_mtx + check_io unless
        // driver_select deselected during the ready_input callback.
        itp.task.reset();
    }
}

/// `reset_handle(ptp)`.
pub(super) fn reset_handle(task: TaskPtr) {
    let pthp = task.handle.load(Ordering::Relaxed);
    // SAFETY: the holder of a handle given to set_handle keeps it in place while the task is
    // scheduled (erts: the handle lives in the port, the dist entry or the select state), and
    // only the owner of the task's state resets it.
    if let Some(pthp) = unsafe { pthp.as_ref() } {
        debug_assert!(pthp.handle2task() == Some(task));
        pthp.reset();
    }
}

/// `ErtsPortTaskHandleList`: the handle of one nosuspend task, linked on
/// `taskq.local.busy.nosuspend` under the scheduler lock.
pub(super) struct ErtsPortTaskHandleList {
    handle: ErtsPortTaskHandle,
    /// `u.next`.
    next: AtomicPtr<ErtsPortTaskHandleList>,
    /// `u.release`.
    release: UnsafeCell<MaybeUninit<ErtsThrPrgrLaterOp>>,
}

/// A pointer to a live `ErtsPortTaskHandleList`, owned by the nosuspend list or by the thread
/// that unlinked it until it frees it.
#[derive(Clone, Copy)]
pub(super) struct HandleListPtr(NonNull<ErtsPortTaskHandleList>);

// SAFETY: the element is reached only through the nosuspend list under the scheduler lock or
// by the single thread that unlinked it.
unsafe impl Send for HandleListPtr {}

impl std::ops::Deref for HandleListPtr {
    type Target = ErtsPortTaskHandleList;

    fn deref(&self) -> &ErtsPortTaskHandleList {
        // SAFETY: allocated by handle_list_alloc and live until handle_list_free or its later
        // op; see HandleListPtr.
        unsafe { self.0.as_ref() }
    }
}

impl ErtsPortTaskHandleList {
    pub(super) fn handle(&self) -> &ErtsPortTaskHandle {
        &self.handle
    }

    pub(super) fn next(&self) -> Option<HandleListPtr> {
        NonNull::new(self.next.load(Ordering::Relaxed)).map(HandleListPtr)
    }

    pub(super) fn set_next(&self, next: Option<HandleListPtr>) {
        self.next.store(
            next.map_or(ptr::null_mut(), |n| n.0.as_ptr()),
            Ordering::Relaxed,
        );
    }
}

/// `erts_alloc(ERTS_ALC_T_PT_HNDL_LIST, sizeof(ErtsPortTaskHandleList))`.
pub(super) fn handle_list_alloc() -> HandleListPtr {
    let bytes = size_of::<ErtsPortTaskHandleList>();
    let block = erts_alloc_fnf(ErtsAlcType::PT_HNDL_LIST, bytes)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::PT_HNDL_LIST, bytes))
        .cast::<ErtsPortTaskHandleList>();
    // SAFETY: the new block is aligned for and covers one element, and is unpublished.
    unsafe {
        block.as_ptr().write(ErtsPortTaskHandleList {
            handle: ErtsPortTaskHandle::new(),
            next: AtomicPtr::new(ptr::null_mut()),
            release: UnsafeCell::new(MaybeUninit::uninit()),
        });
    }
    HandleListPtr(block)
}

/// `erts_free(ERTS_ALC_T_PT_HNDL_LIST, pthlp)` of an element no task points to.
pub(super) fn handle_list_free(pthlp: HandleListPtr) {
    erts_free(ErtsAlcType::PT_HNDL_LIST, pthlp.0.cast());
}

/// `schedule_port_task_handle_list_free`: a task may still reset this handle until thread
/// progress.
pub(super) fn schedule_port_task_handle_list_free(pthlp: HandleListPtr) {
    let lop = pthlp.release.get().cast::<ErtsThrPrgrLaterOp>();
    // SAFETY: the element left the nosuspend list; `u.release` lives in the element block.
    unsafe { lop.write(ErtsThrPrgrLaterOp::new()) };
    crate::erl_process::erts_schedule_thr_prgr_later_cleanup_op(
        free_port_task_handle_list,
        pthlp.0.as_ptr().cast(),
        lop,
        size_of::<ErtsPortTaskHandleList>(),
    );
}

fn free_port_task_handle_list(pthlp: *mut ()) {
    // SAFETY: the later op owns the element scheduled by schedule_port_task_handle_list_free.
    handle_list_free(HandleListPtr(unsafe {
        NonNull::new_unchecked(pthlp.cast())
    }));
}

/// `ErtsPortTaskSched.mtx` with the `prt->sched` fields it guards (`taskq.in` and
/// `taskq.local.busy.nosuspend`); `prt->suspended`, a port field it also guards, is reached
/// while [`PortSchedMtx::is_locked`] ([`crate::drv::Port::locked_suspended`]).
// Port of erts/emulator/beam/erl_port_task.h (ErtsPortTaskSched: `erts_mtx_t mtx`,
// erts_port_task_sched_lock/unlock), OTP-29.1.1.
pub(crate) struct PortSchedMtx {
    mtx: ErtsMtx,
    queues: UnsafeCell<PortTaskInQueue>,
    #[cfg(debug_assertions)]
    lc: crate::erl_lock_check::ErtsLcMtx,
}

impl Default for PortSchedMtx {
    /// `erts_mtx_init(&ptsp->mtx, "port_sched_lock", ...)`, its checker ID assigned later
    /// ([`PortSchedMtx::init_instr`]).
    fn default() -> Self {
        Self {
            mtx: ErtsMtx::new(),
            queues: UnsafeCell::default(),
            #[cfg(debug_assertions)]
            lc: crate::erl_lock_check::ErtsLcMtx::port_sched(),
        }
    }
}

// SAFETY: `queues` is reached only through `PortSchedGuard`, which holds `mtx`.
unsafe impl Sync for PortSchedMtx where PortTaskInQueue: Send {}

/// An acquisition of `sched.mtx`; dropping it is `erts_port_task_sched_unlock`.
#[must_use]
pub(crate) struct PortSchedGuard<'a> {
    sched: &'a PortSchedMtx,
    _guard: EthrMutexGuard<'a>,
}

impl Drop for PortSchedGuard<'_> {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        crate::erl_lock_check::erts_lc_unlock(
            self.sched.lc.get(),
            "port sched lock released by another thread",
        );
    }
}

impl PortSchedMtx {
    /// The port id half of `erts_port_task_init_sched`: the lock checker names the mutex by
    /// the port's id.
    // Port of erts/emulator/beam/erl_port_task.h (erts_port_task_init_sched), OTP-29.1.1.
    pub(crate) fn init_instr(&self, _id: arinsal_term::Term) {
        #[cfg(debug_assertions)]
        self.lc.init_port(_id);
    }

    /// `erts_port_task_sched_lock`.
    pub(super) fn lock(&self) -> PortSchedGuard<'_> {
        // SAFETY: the mutex is a field of a `Port`, which lives in an `Arc` and is never moved
        // once shared; it is not locked before the port is shared.
        let mtx = unsafe { Pin::new_unchecked(&self.mtx) };
        let guard = mtx.lock();
        #[cfg(debug_assertions)]
        crate::erl_lock_check::erts_lc_lock(self.lc.get());
        PortSchedGuard {
            _guard: guard,
            sched: self,
        }
    }

    /// `erts_port_task_sched_lock_is_locked`: always true without the lock checker.
    // Port of erts/emulator/beam/erl_port_task.h (erts_port_task_sched_lock_is_locked),
    // OTP-29.1.1.
    pub(crate) fn is_locked(&self) -> bool {
        #[cfg(debug_assertions)]
        {
            crate::erl_lock_check::erts_lc_have_locks([self.lc.get()])[0]
        }
        #[cfg(not(debug_assertions))]
        {
            true
        }
    }
}

impl std::ops::Deref for PortSchedGuard<'_> {
    type Target = PortTaskInQueue;

    fn deref(&self) -> &PortTaskInQueue {
        // SAFETY: `_guard` holds `sched.mtx`, the only way to reach `queues`.
        unsafe { &*self.sched.queues.get() }
    }
}

impl std::ops::DerefMut for PortSchedGuard<'_> {
    fn deref_mut(&mut self) -> &mut PortTaskInQueue {
        // SAFETY: as for `deref`; `&mut self` makes this the only reference.
        unsafe { &mut *self.sched.queues.get() }
    }
}
