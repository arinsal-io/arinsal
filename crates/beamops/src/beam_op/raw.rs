//! `BeamOpBlock` and `BeamOpAllocator` of erts/emulator/beam/beam_file.h: the operations live in
//! blocks of 32 allocated in `ERTS_ALC_T_LOADER_TMP`, and a `BeamOp *` ([`OpId`]) points into
//! them. All `unsafe` of the crate is here.
// Port of erts/emulator/beam/beam_file.h:276-284, 360-385 and beam_file.c:2079-2111
// (beamopallocator_init, beamopallocator_expand__, beamopallocator_dtor), OTP-29.1.1.

use super::{BeamOp, BeamOpArg, ERTS_BEAM_MAX_OPARGS};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use std::ptr::{self, NonNull};

/// The number of operations in a `BeamOpBlock` (`sizeof(block->ops) / sizeof(block->ops[0])`).
const BLOCK_OPS: usize = 32;

/// `BeamOpBlock`.
// Port of erts/emulator/beam/beam_file.h:276-279 (BeamOpBlock), OTP-29.1.1.
#[repr(C)]
struct BeamOpBlock {
    next: *mut BeamOpBlock,
    ops: [BeamOp; BLOCK_OPS],
}

/// `BeamOp *`: an operation in a block of the [`BeamOpAllocator`] that made it. Only the
/// allocator makes one, and its blocks stay until `beamopallocator_dtor`, which ends the load
/// that uses the operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OpId(NonNull<BeamOp>);

/// `BeamOpAllocator`: the blocks and the free list threaded through `BeamOp.next`.
// Port of erts/emulator/beam/beam_file.h:281-284 (BeamOpAllocator), OTP-29.1.1.
#[repr(C)]
pub(crate) struct BeamOpAllocator {
    beamop_blocks: *mut BeamOpBlock,
    free: Option<OpId>,
}

const _: () = assert!(std::mem::size_of::<BeamOpAllocator>() == 16);

impl Default for BeamOpAllocator {
    /// `beamopallocator_init`.
    // Port of erts/emulator/beam/beam_file.c:2079-2081 (beamopallocator_init), OTP-29.1.1.
    fn default() -> Self {
        Self {
            beamop_blocks: ptr::null_mut(),
            free: None,
        }
    }
}

impl BeamOpAllocator {
    /// `beamopallocator_expand__`.
    // Port of erts/emulator/beam/beam_file.c:2083-2099 (beamopallocator_expand__), OTP-29.1.1.
    #[cold]
    #[inline(never)]
    fn expand(&mut self) {
        let size = std::mem::size_of::<BeamOpBlock>();
        let Ok(raw) = erts_alloc_fnf(ErtsAlcType::LOADER_TMP, size) else {
            erts_alloc_enomem(ErtsAlcType::LOADER_TMP, size)
        };
        let block = raw.as_ptr().cast::<BeamOpBlock>();
        debug_assert!(block.is_aligned());
        // SAFETY: `block` is a fresh `LOADER_TMP` block of `size_of::<BeamOpBlock>()` bytes,
        // aligned for it (erts_alloc returns 8-byte aligned memory, the alignment of
        // `BeamOpBlock`). Every field is written before the block is reachable.
        unsafe {
            (&raw mut (*block).next).write(self.beamop_blocks);
            let ops = (&raw mut (*block).ops).cast::<BeamOp>();
            for i in 0..BLOCK_OPS {
                let next =
                    (i < BLOCK_OPS - 1).then(|| OpId(NonNull::new_unchecked(ops.add(i + 1))));
                ops.add(i).write(BeamOp {
                    op: 0,
                    next,
                    arity: 0,
                    a: ptr::null_mut(),
                    def_args: [BeamOpArg::new(0, 0); ERTS_BEAM_MAX_OPARGS],
                    inplace: false,
                });
            }
            self.free = Some(OpId(NonNull::new_unchecked(ops)));
        }
        self.beamop_blocks = block;
    }

    /// `beamopallocator_new_op`: pops from the free list without re-zeroing `def_args`, with
    /// `a = def_args`.
    // Port of erts/emulator/beam/beam_file.h:360-375 (beamopallocator_new_op), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn new_op(&mut self) -> OpId {
        if self.free.is_none() {
            self.expand();
        }
        let id = self.free.expect("expand fills the free list");
        let op = self.op_mut(id);
        let next = op.next;
        // `a` is the operation's own `def_args`, which stays put with the block.
        op.a = (&raw mut op.def_args).cast();
        op.inplace = false;
        self.free = next;
        id
    }

    /// `beamopallocator_free_op`: releases separately allocated arguments and pushes the
    /// operation onto the free list.
    // Port of erts/emulator/beam/beam_file.h:377-385 (beamopallocator_free_op), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn free_op(&mut self, id: OpId) {
        let free = self.free;
        let op = self.op_mut(id);
        op.free_args();
        op.next = free;
        self.free = Some(id);
    }

    /// `op->op` alone, read without a reference to the operation: `beam_load_report_error`
    /// names the generic instruction while `beam_load_emit_op` holds its operands.
    #[inline(always)]
    pub(crate) fn opcode(&self, id: OpId) -> i32 {
        // SAFETY: `id` was made by this allocator, whose blocks stay until `dtor`; the field is
        // read through the raw pointer, so no reference overlaps a live view of the operands.
        unsafe { std::ptr::addr_of!((*id.0.as_ptr()).op).read() }
    }

    /// `*op`.
    #[inline(always)]
    pub(crate) fn op(&self, id: OpId) -> &BeamOp {
        // SAFETY: `id` was made by this allocator (`OpId` is only made here), whose blocks stay
        // until `dtor`; the shared borrow of the allocator excludes writes through it.
        unsafe { id.0.as_ref() }
    }

    /// `*op`, for writing.
    #[inline(always)]
    pub(crate) fn op_mut(&mut self, id: OpId) -> &mut BeamOp {
        // SAFETY: as in `op`; the exclusive borrow of the allocator excludes every other
        // reference into its blocks.
        unsafe { &mut *id.0.as_ptr() }
    }

    /// `beamopallocator_dtor`: frees the blocks. The operations still in use (a load that
    /// failed) free their separately allocated arguments with them.
    // Port of erts/emulator/beam/beam_file.c:2101-2111 (beamopallocator_dtor), OTP-29.1.1.
    pub(crate) fn dtor(&mut self) {
        let mut block = self.beamop_blocks;
        while !block.is_null() {
            // SAFETY: `block` is a block `expand` allocated and initialized; no `OpId` into it
            // is used after the dtor (the load that made them is over).
            let next = unsafe {
                for op in &mut (*block).ops {
                    op.free_args();
                }
                (*block).next
            };
            if let Some(raw) = NonNull::new(block.cast::<u8>()) {
                erts_free(ErtsAlcType::LOADER_TMP, raw);
            }
            block = next;
        }
        self.beamop_blocks = ptr::null_mut();
        self.free = None;
    }

    /// The number of blocks, for the tests.
    #[cfg(test)]
    pub(crate) fn block_count(&self) -> usize {
        let mut count = 0;
        let mut block = self.beamop_blocks;
        while !block.is_null() {
            count += 1;
            // SAFETY: as in `dtor`.
            block = unsafe { (*block).next };
        }
        count
    }
}

impl Drop for BeamOpAllocator {
    fn drop(&mut self) {
        self.dtor();
    }
}

impl BeamOp {
    /// `op->a == op->def_args`.
    #[inline(always)]
    pub(crate) fn uses_def_args(&self) -> bool {
        ptr::eq(self.a, (&raw const self.def_args).cast())
    }

    /// `op->arity = arity`, kept within the arguments `a` points at: `def_args` holds
    /// `ERTS_BEAM_MAX_OPARGS`, a block `spill` allocated holds the arity it was made for.
    #[inline(always)]
    pub(crate) fn set_arity(&mut self, arity: usize) {
        assert!(
            arity <= self.arity || (self.uses_def_args() && arity <= ERTS_BEAM_MAX_OPARGS),
            "operation arity beyond its argument array"
        );
        self.arity = arity;
    }

    /// `a[0..arity]`.
    #[inline(always)]
    pub(crate) fn args(&self) -> &[BeamOpArg] {
        // SAFETY: `a` is `def_args` (set by `new_op`) or the block of `arity` initialized
        // arguments `spill` allocated, owned by this operation until `free_args`; `set_arity`
        // and `spill`, the only writers of `arity`, keep `arity` within it. `&self` covers
        // the view.
        unsafe { std::slice::from_raw_parts(self.a, self.arity) }
    }

    /// `a[0..arity]`, to rewrite in place, as `beam_load_emit_op` massages `tmp_op->a`.
    #[inline(always)]
    pub(crate) fn args_arity_mut(&mut self) -> &mut [BeamOpArg] {
        let arity = self.arity;
        &mut self.args_mut()[..arity]
    }

    /// The arguments `a` points at, to update: all of `def_args` (the generators write
    /// operands before they set the arity), else the `arity` of the block `spill` allocated.
    #[inline(always)]
    fn args_mut(&mut self) -> &mut [BeamOpArg] {
        let len = if self.uses_def_args() {
            ERTS_BEAM_MAX_OPARGS
        } else {
            self.arity
        };
        // SAFETY: as in `args`, with `def_args` whole; `&mut self` makes the view exclusive.
        unsafe { std::slice::from_raw_parts_mut(self.a, len) }
    }

    /// `a[index]`.
    #[inline(always)]
    pub(crate) fn a(&self, index: usize) -> BeamOpArg {
        self.args()[index]
    }

    /// `a[index] = value`.
    #[inline(always)]
    pub(crate) fn set_a(&mut self, index: usize, value: BeamOpArg) {
        self.args_mut()[index] = value;
    }

    /// `op->a = erts_alloc(ERTS_ALC_T_LOADER_TMP, arity * sizeof(op->a[0]))` keeping the
    /// first `keep` arguments of `def_args` (`sys_memcpy`), as `beamcodereader_read_next` and
    /// the generators of the transform engine give an operation room for `arity` arguments.
    // Port of erts/emulator/beam/beam_file.c:2356-2362 (beamcodereader_read_next) and
    // utils/beam_makeops:3025 (the generator's `instr->a`), OTP-29.1.1.
    #[cold]
    #[inline(never)]
    pub(crate) fn spill(&mut self, arity: usize, keep: usize) {
        assert!(self.uses_def_args() && keep <= ERTS_BEAM_MAX_OPARGS && keep <= arity);
        let def_args: [BeamOpArg; ERTS_BEAM_MAX_OPARGS] =
            self.args_mut().try_into().expect("def_args");
        let a = crate::loader_state::alloc_new(ErtsAlcType::LOADER_TMP, arity, |i| {
            if i < keep {
                def_args[i]
            } else {
                BeamOpArg::default()
            }
        });
        self.a = a;
        self.arity = arity;
    }

    /// Beyond erts (docs/runtime/maps-in-place-update.md): puts `front` before the arguments,
    /// as the loader's linearity analysis gives an update its frame and lambda. The arguments
    /// move to a `LOADER_TMP` block when they no longer fit `def_args`.
    pub(crate) fn prepend(&mut self, front: &[BeamOpArg]) {
        let (k, arity) = (front.len(), self.arity);
        if self.uses_def_args() && arity + k <= ERTS_BEAM_MAX_OPARGS {
            self.args_mut().copy_within(0..arity, k);
            self.args_mut()[..k].copy_from_slice(front);
            self.arity = arity + k;
            return;
        }
        let old = self.args();
        let a = crate::loader_state::alloc_new(ErtsAlcType::LOADER_TMP, arity + k, |i| {
            if i < k { front[i] } else { old[i - k] }
        });
        self.free_args();
        self.a = a;
        self.arity = arity + k;
    }

    /// `if (op->a != op->def_args) erts_free(ERTS_ALC_T_LOADER_TMP, op->a)`.
    // Port of erts/emulator/beam/beam_file.h:377-385 (beamopallocator_free_op), OTP-29.1.1.
    #[inline(always)]
    fn free_args(&mut self) {
        if let Some(a) = NonNull::new(self.a)
            && !self.uses_def_args()
        {
            erts_free(ErtsAlcType::LOADER_TMP, a.cast());
        }
        self.a = ptr::null_mut();
        self.arity = 0;
    }
}
