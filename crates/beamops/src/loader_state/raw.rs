//! `LoaderState` of erts/emulator/beam/jit/load.h with the tables `beam_load_prepare_emit`
//! allocates in `ERTS_ALC_T_PREPARED_CODE` and `beam_load_prepared_dtor` frees. All `unsafe`
//! of the loader state is here.
// Port of erts/emulator/beam/jit/load.h:29-108 (Label, LineInstr, struct LoaderState_) and
// jit/asm_load.c:47-195, 221-316 (beam_load_prepare_emit, beam_load_prepared_dtor), OTP-29.1.1.

use super::BifImport;
use crate::beam_code::BeamCodeHeader;
use crate::beam_op::{BeamOpAllocator, OpId};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_beam::BeamFile;
use arinsal_term::Term;
use std::ffi::c_void;
use std::ptr::{self, NonNull};

/// `INVALID_LAMBDA_INDEX`.
pub(crate) const INVALID_LAMBDA_INDEX: i32 = -1;

/// `Label`: what the loader remembers per label.
// Port of erts/emulator/beam/jit/load.h:29-35 (Label), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct Label {
    /// `value`: non-zero once an emitted `label` instruction defined the label.
    pub value: u64,
    pub looprec_targeted: i32,
    /// `lambda_index`, [`INVALID_LAMBDA_INDEX`] when no lambda starts here.
    pub lambda_index: i32,
}

/// `LineInstr`: a code offset and the source location there.
// Port of erts/emulator/beam/jit/load.h:41-44 (LineInstr), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineInstr {
    /// `pos`.
    pub pos: i32,
    /// `loc`.
    pub loc: i32,
}

/// `ERTS_SWORD_MAX`: a lambda whose literal fun has not been made.
pub(crate) const NO_LAMBDA_LITERAL: i64 = i64::MAX;

/// `struct LoaderState_` of the BeamAsm loader: the module file `beamfile_read` read (`beam`),
/// the generic instruction chain and its allocator, and the tables the emit fills. erts keeps
/// it in a magic binary (`erts_alloc_loader_state`); a node wraps it in its magic payload.
// Port of erts/emulator/beam/jit/load.h:47-108 (struct LoaderState_), OTP-29.1.1.
#[repr(C)]
pub struct LoaderState {
    /// `group_leader`.
    pub group_leader: u64,
    /// `module`: the module atom the caller expects.
    pub module: u64,
    /// `function`.
    pub function: u64,
    /// `arity`.
    pub arity: u32,
    /// `specific_op`.
    pub specific_op: i32,
    /// `code_hdr`: the `BeamCodeHeader` of the executable region, set by `beam_load_finish_emit`.
    pub code_hdr: *const u8,
    /// `load_hdr`: the code header the loader builds, in `ERTS_ALC_T_PREPARED_CODE`.
    load_hdr: *mut BeamCodeHeader,
    /// `codev_size`.
    pub codev_size: i32,
    /// `ci`.
    pub ci: i32,
    /// `labels`, `beam.code.label_count` entries.
    labels: *mut Label,
    /// `loaded_size`.
    pub loaded_size: u32,
    /// `may_load_nif`.
    pub(crate) may_load_nif: i32,
    /// `on_load`: the `on_load` entry point, if any.
    pub on_load: *const u8,
    /// `max_opcode`.
    pub max_opcode: u32,
    /// `genop`: the head of the generic instruction chain.
    pub(crate) genop: Option<OpId>,
    /// `bif_imports`, `beam.imports.count` entries.
    bif_imports: *mut Option<BifImport>,
    /// `line_instr`.
    line_instr: *mut LineInstr,
    /// `current_li`.
    pub current_li: u32,
    /// `func_line`.
    func_line: *mut u32,
    /// `coverage`.
    coverage: *mut u8,
    /// `line_coverage_valid`.
    line_coverage_valid: *mut u8,
    /// `current_index`.
    pub current_index: u32,
    /// `loc_index_to_cover_id`.
    loc_index_to_cover_id: *mut u32,
    /// `lambda_literals`, `beam.lambdas.count` entries.
    lambda_literals: *mut i64,
    /// `ba`: the module assembler.
    pub ba: *mut c_void,
    /// `executable_region`: the emitted code until `beam_load_finalize_code` takes it.
    pub executable_region: *const c_void,
    /// `writable_region`.
    pub writable_region: *mut u8,
    /// `function_number`.
    pub(crate) function_number: i32,
    /// `last_label`.
    pub last_label: i32,
    /// `op_allocator`.
    pub(crate) ops: BeamOpAllocator,
    /// `beam`: the file `beamfile_read` read, freed by `beam_load_prepared_dtor`.
    pub beam: BeamFile,
}

const _: () = {
    assert!(std::mem::size_of::<LoaderState>() == 568);
    assert!(std::mem::align_of::<LoaderState>() == 8);
};

impl Default for LoaderState {
    fn default() -> Self {
        Self::new()
    }
}

impl LoaderState {
    /// The zeroed state of `erts_alloc_loader_state`.
    // Port of erts/emulator/beam/beam_load.c:77-96 (erts_alloc_loader_state), OTP-29.1.1.
    pub fn new() -> Self {
        Self {
            group_leader: 0,
            module: 0,
            function: Term::NON_VALUE.word(),
            arity: 0,
            specific_op: -1,
            code_hdr: ptr::null(),
            load_hdr: ptr::null_mut(),
            codev_size: 0,
            ci: 0,
            labels: ptr::null_mut(),
            loaded_size: 0,
            may_load_nif: 0,
            on_load: ptr::null(),
            max_opcode: 0,
            genop: None,
            bif_imports: ptr::null_mut(),
            line_instr: ptr::null_mut(),
            current_li: 0,
            func_line: ptr::null_mut(),
            coverage: ptr::null_mut(),
            line_coverage_valid: ptr::null_mut(),
            current_index: 0,
            loc_index_to_cover_id: ptr::null_mut(),
            lambda_literals: ptr::null_mut(),
            ba: ptr::null_mut(),
            executable_region: ptr::null(),
            writable_region: ptr::null_mut(),
            function_number: 0,
            last_label: 0,
            // `beamopallocator_init(&stp->op_allocator)`.
            ops: BeamOpAllocator::default(),
            beam: BeamFile::default(),
        }
    }

    /// The code header, the labels, the lambda literals and the BIF imports of
    /// `beam_load_prepare_emit`. `false` when a lambda label is defined twice or is not a label
    /// of the module; what was allocated is freed by [`Self::beam_load_prepared_dtor`].
    // Port of erts/emulator/beam/jit/asm_load.c:47-195 (beam_load_prepare_emit), OTP-29.1.1.
    pub(crate) fn prepare_tables(
        &mut self,
        bif_imports: &[Option<BifImport>],
        debugger_flags: u64,
    ) -> bool {
        debug_assert!(self.load_hdr.is_null() && self.labels.is_null());
        let num_functions = self.beam.code.function_count as usize;
        self.codev_size = num_functions as i32 + 1;
        self.load_hdr = prepared_new(1, |_| BeamCodeHeader {
            num_functions: num_functions as u64,
            debugger_flags,
            ..BeamCodeHeader::default()
        });
        self.ci = num_functions as i32 + 1;
        // `init_label`.
        self.labels = prepared_new(self.beam.code.label_count as usize, |_| Label {
            value: 0,
            looprec_targeted: 0,
            lambda_index: INVALID_LAMBDA_INDEX,
        });
        self.lambda_literals = prepared_new(self.beam.lambdas.count(), |_| NO_LAMBDA_LITERAL);
        debug_assert_eq!(bif_imports.len(), self.beam.imports.count());
        self.bif_imports = prepared_new(self.beam.imports.count(), |i| {
            bif_imports.get(i).copied().flatten()
        });
        self.current_li = 0;
        if !self.beam.lines.items().is_empty() {
            self.line_instr = prepared_new(self.beam.lines.instruction_count as usize, |_| {
                LineInstr { pos: 0, loc: 0 }
            });
            self.func_line = prepared_new(num_functions, |_| 0_u32);
        }
        self.may_load_nif = i32::from(
            self.bif_imports()
                .iter()
                .flatten()
                .any(|bif| bif.number == super::bif_id("load_nif_2")),
        );
        for i in 0..self.beam.lambdas.count() {
            let label = self.beam.lambdas.entries()[i].label as usize;
            let Some(label) = self.labels_mut().get_mut(label) else {
                return false;
            };
            if label.lambda_index != INVALID_LAMBDA_INDEX {
                return false;
            }
            label.lambda_index = i as i32;
        }
        true
    }

    /// `stp->labels`.
    pub(crate) fn labels(&self) -> &[Label] {
        tables(self).labels
    }

    /// `stp->labels`, to update.
    pub(crate) fn labels_mut(&mut self) -> &mut [Label] {
        tables_mut(self).labels
    }

    /// `stp->lambda_literals`.
    pub(crate) fn lambda_literal_slots(&self) -> &[i64] {
        tables(self).lambda_literals
    }

    /// `stp->lambda_literals`, to update.
    pub(crate) fn lambda_literal_slots_mut(&mut self) -> &mut [i64] {
        tables_mut(self).lambda_literals
    }

    /// `stp->bif_imports`.
    pub(crate) fn bif_imports(&self) -> &[Option<BifImport>] {
        tables(self).bif_imports
    }

    /// `stp->line_instr[0..current_li]`: the line instructions recorded so far, empty for a
    /// module without line items.
    pub fn line_instr(&self) -> &[LineInstr] {
        &tables(self).line_instr[..self.current_li as usize]
    }

    /// `stp->line_instr`, every slot.
    pub(crate) fn line_instr_slots_mut(&mut self) -> &mut [LineInstr] {
        tables_mut(self).line_instr
    }

    /// `stp->func_line`: the first line instruction of each function, empty for a module
    /// without line items.
    pub fn func_line(&self) -> &[u32] {
        tables(self).func_line
    }

    /// `stp->func_line`, to update.
    pub(crate) fn func_line_mut(&mut self) -> &mut [u32] {
        tables_mut(self).func_line
    }

    /// `stp->load_hdr`, `None` before `beam_load_prepare_emit`.
    pub fn load_hdr(&self) -> Option<&BeamCodeHeader> {
        tables(self).load_hdr
    }

    /// `stp->load_hdr`, to update.
    pub fn load_hdr_mut(&mut self) -> Option<&mut BeamCodeHeader> {
        tables_mut(self).load_hdr
    }

    /// `stp->load_hdr->are_nifs`, `None` while no function started with `nif_start`.
    pub(crate) fn are_nifs(&self) -> Option<&[u8]> {
        tables(self).are_nifs
    }

    /// `stp->load_hdr->are_nifs[index] = 1`, allocating the zeroed table on first use.
    // Port of erts/emulator/beam/jit/asm_load.c:651-661 (beam_load_emit_op, op_nif_start),
    // OTP-29.1.1.
    pub(crate) fn set_are_nif(&mut self, index: usize) {
        let hdr = self
            .load_hdr_mut()
            .expect("load_hdr of beam_load_prepare_emit");
        if hdr.are_nifs == 0 {
            hdr.are_nifs = prepared_new(hdr.num_functions as usize, |_| 0_u8) as usize;
        }
        tables_mut(self).are_nifs.expect("are_nifs")[index] = 1;
    }

    /// What the loader still owns: the file, the operation blocks, the code header and the
    /// tables. Safe to call more than once. `ba` and `executable_region` belong to the
    /// assembler of the node, which frees them first.
    // Port of erts/emulator/beam/jit/asm_load.c:221-305 (beam_load_prepared_dtor), OTP-29.1.1.
    pub fn beam_load_prepared_dtor(&mut self) {
        debug_assert!(self.ba.is_null() && self.executable_region.is_null());
        arinsal_beam::beamfile_free(&mut self.beam);
        self.ops.dtor();
        if let Some(hdr) = self.load_hdr_mut() {
            prepared_free(std::mem::take(&mut hdr.are_nifs) as *mut u8);
        }
        prepared_free(std::mem::replace(&mut self.load_hdr, ptr::null_mut()));
        prepared_free(std::mem::replace(&mut self.labels, ptr::null_mut()));
        prepared_free(std::mem::replace(
            &mut self.lambda_literals,
            ptr::null_mut(),
        ));
        prepared_free(std::mem::replace(&mut self.bif_imports, ptr::null_mut()));
        prepared_free(std::mem::replace(&mut self.line_instr, ptr::null_mut()));
        prepared_free(std::mem::replace(&mut self.func_line, ptr::null_mut()));
        debug_assert!(
            self.coverage.is_null()
                && self.line_coverage_valid.is_null()
                && self.loc_index_to_cover_id.is_null()
        );
    }
}

impl Drop for LoaderState {
    fn drop(&mut self) {
        self.beam_load_prepared_dtor();
    }
}

/// `erts_alloc(ERTS_ALC_T_PREPARED_CODE, count * sizeof(T))` with entry `i` set to `init(i)`;
/// null for no entries.
fn prepared_new<T>(count: usize, mut init: impl FnMut(usize) -> T) -> *mut T {
    debug_assert!(std::mem::align_of::<T>() <= 8);
    let size = count * std::mem::size_of::<T>();
    if size == 0 {
        return ptr::null_mut();
    }
    let Ok(block) = erts_alloc_fnf(ErtsAlcType::PREPARED_CODE, size) else {
        erts_alloc_enomem(ErtsAlcType::PREPARED_CODE, size)
    };
    let table = block.as_ptr().cast::<T>();
    for i in 0..count {
        // SAFETY: the fresh block holds `count` entries of `T`, 8-byte aligned (>= the
        // alignment of `T`); each is written once before the table is reachable.
        unsafe { table.add(i).write(init(i)) };
    }
    table
}

/// `erts_free(ERTS_ALC_T_PREPARED_CODE, p)` of a non-null `p`, a block of [`prepared_new`]
/// that its owner gives up.
fn prepared_free<T>(p: *mut T) {
    if let Some(block) = NonNull::new(p.cast::<u8>()) {
        erts_free(ErtsAlcType::PREPARED_CODE, block);
    }
}

/// The `PREPARED_CODE` tables of a loader state, with their lengths from `beam`.
struct Tables<'a> {
    load_hdr: Option<&'a BeamCodeHeader>,
    labels: &'a [Label],
    lambda_literals: &'a [i64],
    bif_imports: &'a [Option<BifImport>],
    are_nifs: Option<&'a [u8]>,
    line_instr: &'a [LineInstr],
    func_line: &'a [u32],
}

/// The tables of a loader state that the emit updates.
struct TablesMut<'a> {
    load_hdr: Option<&'a mut BeamCodeHeader>,
    labels: &'a mut [Label],
    lambda_literals: &'a mut [i64],
    are_nifs: Option<&'a mut [u8]>,
    line_instr: &'a mut [LineInstr],
    func_line: &'a mut [u32],
}

/// The tables of `stp`; an unallocated table is empty.
fn tables(stp: &LoaderState) -> Tables<'_> {
    let counts = (
        stp.beam.code.label_count as usize,
        stp.beam.lambdas.count(),
        stp.beam.imports.count(),
        stp.beam.lines.instruction_count as usize,
        stp.beam.code.function_count as usize,
    );
    // SAFETY: each table pointer is null or the `prepared_new` block of `prepare_tables` with
    // one initialized entry per label, lambda, import, line instruction and function of `beam`, which does not change
    // until the dtor frees the tables; `are_nifs` is null or the `num_functions` bytes of
    // `set_are_nif`. The borrow of `stp` covers the views.
    unsafe {
        let load_hdr = stp.load_hdr.as_ref();
        let are_nifs = load_hdr
            .map(|hdr| (hdr.are_nifs as *const u8, hdr.num_functions as usize))
            .filter(|(are_nifs, _)| !are_nifs.is_null())
            .map(|(are_nifs, len)| std::slice::from_raw_parts(are_nifs, len));
        Tables {
            load_hdr,
            labels: if stp.labels.is_null() {
                &[]
            } else {
                std::slice::from_raw_parts(stp.labels, counts.0)
            },
            lambda_literals: if stp.lambda_literals.is_null() {
                &[]
            } else {
                std::slice::from_raw_parts(stp.lambda_literals, counts.1)
            },
            bif_imports: if stp.bif_imports.is_null() {
                &[]
            } else {
                std::slice::from_raw_parts(stp.bif_imports, counts.2)
            },
            line_instr: if stp.line_instr.is_null() {
                &[]
            } else {
                std::slice::from_raw_parts(stp.line_instr, counts.3)
            },
            func_line: if stp.func_line.is_null() {
                &[]
            } else {
                std::slice::from_raw_parts(stp.func_line, counts.4)
            },
            are_nifs,
        }
    }
}

/// [`tables`], to update.
fn tables_mut(stp: &mut LoaderState) -> TablesMut<'_> {
    let counts = (
        stp.beam.code.label_count as usize,
        stp.beam.lambdas.count(),
        stp.beam.lines.instruction_count as usize,
        stp.beam.code.function_count as usize,
    );
    // SAFETY: as in `tables`; the tables are distinct blocks and `&mut stp` makes the views
    // exclusive.
    unsafe {
        let load_hdr = stp.load_hdr.as_mut();
        let are_nifs = load_hdr
            .as_ref()
            .map(|hdr| (hdr.are_nifs as *mut u8, hdr.num_functions as usize))
            .filter(|(are_nifs, _)| !are_nifs.is_null())
            .map(|(are_nifs, len)| std::slice::from_raw_parts_mut(are_nifs, len));
        TablesMut {
            load_hdr,
            labels: if stp.labels.is_null() {
                &mut []
            } else {
                std::slice::from_raw_parts_mut(stp.labels, counts.0)
            },
            lambda_literals: if stp.lambda_literals.is_null() {
                &mut []
            } else {
                std::slice::from_raw_parts_mut(stp.lambda_literals, counts.1)
            },
            line_instr: if stp.line_instr.is_null() {
                &mut []
            } else {
                std::slice::from_raw_parts_mut(stp.line_instr, counts.2)
            },
            func_line: if stp.func_line.is_null() {
                &mut []
            } else {
                std::slice::from_raw_parts_mut(stp.func_line, counts.3)
            },
            are_nifs,
        }
    }
}
