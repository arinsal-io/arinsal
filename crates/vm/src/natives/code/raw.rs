//! Port of erts/emulator/beam/beam_load.c (prepared magic binary), OTP-29.1.1.

use crate::load::PreparedLoading;
use arinsal_alloc::ethread::{ErtsMtx, EthrMutexGuard};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_term::{Atom, Term};
use std::cell::UnsafeCell;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::ptr::{self, NonNull};
use std::sync::atomic::Ordering;

/// `ErtsPurgeState` of beam_bif_load.c: `mtx` and the purge fields it protects.
// Port of erts/emulator/beam/beam_bif_load.c:50-66 (purge_state), OTP-29.1.1.
pub(crate) struct PurgeState {
    mtx: ErtsMtx,
    inner: UnsafeCell<super::PurgeInner>,
}

// SAFETY: every access to the purge fields holds `mtx`.
unsafe impl Sync for PurgeState {}

/// The purge fields under `purge_state.mtx`.
pub(super) struct PurgeLocked {
    _held: EthrMutexGuard<'static>,
    inner: *mut super::PurgeInner,
}

impl PurgeState {
    // Port of erts/emulator/beam/beam_bif_load.c (erts_beam_bif_load_init: erts_mtx_init of
    // purge_state.mtx), OTP-29.1.1.
    pub(super) const fn new(inner: super::PurgeInner) -> Self {
        Self {
            mtx: ErtsMtx::new(),
            inner: UnsafeCell::new(inner),
        }
    }

    /// `erts_mtx_lock(&purge_state.mtx)`.
    pub(super) fn lock(&'static self) -> PurgeLocked {
        PurgeLocked {
            _held: Pin::static_ref(&self.mtx).lock(),
            inner: self.inner.get(),
        }
    }
}

impl Deref for PurgeLocked {
    type Target = super::PurgeInner;

    fn deref(&self) -> &super::PurgeInner {
        // SAFETY: `_held` excludes every other access to the purge fields.
        unsafe { &*self.inner }
    }
}

impl DerefMut for PurgeLocked {
    fn deref_mut(&mut self) -> &mut super::PurgeInner {
        // SAFETY: `_held` and the exclusive guard borrow make this the only reference.
        unsafe { &mut *self.inner }
    }
}

impl super::CommitterState {
    // Port of erts/emulator/beam/beam_bif_load.c (staging_epilogue), OTP-29.1.1.
    pub(super) fn save_stager(&self, stager: crate::ProcRef) {
        debug_assert!(self.stager.load(Ordering::Relaxed).is_null());
        self.stager.store(stager.into_raw(), Ordering::Relaxed);
    }

    // Port of erts/emulator/beam/beam_bif_load.c (commit_code_ix), OTP-29.1.1.
    pub(super) fn take_stager(&self) -> crate::ProcRef {
        let stager = self.stager.swap(std::ptr::null_mut(), Ordering::Relaxed);
        // SAFETY: save_stager retained this Process and only the publication callback takes it.
        unsafe { crate::ProcRef::from_raw(stager) }
    }
}

// Port of erts/emulator/beam/jit/load.h:29-35 (Label), OTP-29.1.1.
#[repr(C)]
struct Label {
    value: u64,
    looprec_targeted: i32,
    lambda_index: i32,
}

// Port of erts/emulator/beam/jit/load.h:41-44 (LineInstr), OTP-29.1.1.
#[repr(C)]
struct LineInstr {
    pos: i32,
    loc: i32,
}

// Port of erts/emulator/beam/beam_file.h:281-284 (BeamOpAllocator), OTP-29.1.1.
#[repr(C)]
struct BeamOpAllocator {
    beamop_blocks: *mut u8,
    free: *mut u8,
}

// Port of erts/emulator/beam/beam_file.h:37-42 (IFF_File), OTP-29.1.1.
#[repr(C)]
struct IffFile {
    form_id: i32,
    size: i32,
    data: *const u8,
}

// Port of erts/emulator/beam/beam_file.h:59-62 (BeamFile_AtomTable), OTP-29.1.1.
#[repr(C)]
struct BeamFileAtomTable {
    count: i32,
    entries: *mut u64,
}

// Port of erts/emulator/beam/beam_file.h:92-95 (BeamFile_ImportTable), OTP-29.1.1.
#[repr(C)]
struct BeamFileImportTable {
    count: i32,
    entries: *mut u8,
}

// Port of erts/emulator/beam/beam_file.h:81-84 (BeamFile_ExportTable), OTP-29.1.1.
#[repr(C)]
struct BeamFileExportTable {
    count: i32,
    entries: *mut u8,
}

// Port of erts/emulator/beam/beam_file.h:107-110 (BeamFile_LambdaTable), OTP-29.1.1.
#[repr(C)]
struct BeamFileLambdaTable {
    count: i64,
    entries: *mut u8,
}

// Port of erts/emulator/beam/beam_file.h:117-127 (BeamFile_LineTable), OTP-29.1.1.
#[repr(C)]
struct BeamFileLineTable {
    instruction_count: i32,
    flags: i32,
    name_count: i32,
    names: *mut i64,
    location_size: i32,
    item_count: i32,
    items: *mut u8,
}

// Port of erts/emulator/beam/beam_file.h:147-153 (BeamFile_TypeTable), OTP-29.1.1.
#[repr(C)]
struct BeamFileTypeTable {
    count: i32,
    fallback: i8,
    entries: *mut u8,
}

// Port of erts/emulator/beam/beam_file.h:171-177 (BeamFile_DebugTable), OTP-29.1.1.
#[repr(C)]
struct BeamFileDebugTable {
    item_count: i32,
    term_count: i32,
    items: *mut u8,
    terms: *mut u64,
    is_literal: *mut u8,
}

// Port of erts/emulator/beam/beam_file.h:185-189 (BeamFile_RecordTable), OTP-29.1.1.
#[repr(C)]
struct BeamFileRecordTable {
    record_count: i32,
    total_field_count: i32,
    records: *mut u8,
}

// Port of erts/emulator/beam/beam_file.h:139-145 (BeamFile_LiteralTable), OTP-29.1.1.
#[repr(C)]
struct BeamFileLiteralTable {
    heap_size: i64,
    allocated: i32,
    count: i32,
    entries: *mut u8,
}

// Port of erts/emulator/beam/beam_file.h:64-71 (BeamFile_Code), OTP-29.1.1.
#[repr(C)]
struct BeamFileCode {
    function_count: i32,
    label_count: i32,
    max_opcode: i32,
    data: *const u8,
    size: i32,
}

// Port of erts/emulator/beam/beam_file.h:222-225 (BeamFile data-only chunks), OTP-29.1.1.
#[repr(C)]
struct BeamFileDataChunk {
    data: *const u8,
    size: i32,
}

// Port of erts/emulator/beam/beam_file.h:191-226 (BeamFile with BEAMASM), OTP-29.1.1.
#[repr(C)]
struct BeamFileRaw {
    iff: IffFile,
    module: u64,
    checksum: [u8; 16],
    atoms: BeamFileAtomTable,
    imports: BeamFileImportTable,
    exports: BeamFileExportTable,
    locals: BeamFileExportTable,
    lambdas: BeamFileLambdaTable,
    lines: BeamFileLineTable,
    types: BeamFileTypeTable,
    debug: BeamFileDebugTable,
    record: BeamFileRecordTable,
    static_literals: BeamFileLiteralTable,
    dynamic_literals: BeamFileLiteralTable,
    code: BeamFileCode,
    attributes: BeamFileDataChunk,
    compile_info: BeamFileDataChunk,
    strings: BeamFileDataChunk,
}

// Port of erts/emulator/beam/jit/load.h:47-108 (struct LoaderState_), OTP-29.1.1.
#[repr(C)]
struct LoaderStateRaw {
    group_leader: u64,
    module: u64,
    function: u64,
    arity: u32,
    specific_op: i32,
    /// Non-null while prepared code is owned by this loader state; cleared on transfer.
    code_hdr: *const PreparedLoading,
    /// `ERTS_ALC_T_PREPARED_CODE` block holding the prepared code header and tables.
    load_hdr: *mut PreparedLoading,
    codev_size: i32,
    ci: i32,
    labels: *mut Label,
    loaded_size: u32,
    may_load_nif: i32,
    /// Pointer to the `on_load` entry point if any; retained across `finish_loading`.
    on_load: *const u8,
    max_opcode: u32,
    genop: *mut u8,
    bif_imports: *mut *mut u8,
    line_instr: *mut LineInstr,
    current_li: u32,
    func_line: *mut u32,
    coverage: *mut u8,
    line_coverage_valid: *mut u8,
    current_index: u32,
    loc_index_to_cover_id: *mut u32,
    lambda_literals: *mut i64,
    ba: *mut u8,
    executable_region: *const u8,
    writable_region: *mut u8,
    function_number: i32,
    last_label: i32,
    op_allocator: BeamOpAllocator,
    beam: BeamFileRaw,
}

// Port of erts/emulator/beam/jit/asm_load.c:215-316 (beam_load_prepared_dtor), OTP-29.1.1.
arinsal_term::magic_payload!(LoaderState => beam_load_prepared_dtor);
/// Magic binary payload for `code:prepare_loading/2` (`LoaderState` of `beam/jit/load.h`).
#[repr(transparent)]
pub(super) struct LoaderState(UnsafeCell<LoaderStateRaw>);

const _: () = {
    assert!(std::mem::size_of::<LoaderState>() == 568);
    assert!(std::mem::align_of::<LoaderState>() == 8);
    assert!(std::mem::align_of::<PreparedLoading>() <= 8);
};

// SAFETY: `finish_loading` holds the node's code-load permission for every access to `load_hdr`
// and `code_hdr`. The preparer initializes the fields before making the magic reference
// reachable. Other users can only read the immutable `on_load` pointer. Dropping the last
// magic-binary reference excludes all accesses. The scheduler-less unit-test caller owns its
// references.
unsafe impl Sync for LoaderState {}
// SAFETY: `PreparedLoading` is `Send`, and the remaining pointer fields are either null or
// non-owning pointers into the `PreparedLoading` block.
unsafe impl Send for LoaderState {}

impl LoaderState {
    // Port of erts/emulator/beam/beam_load.c:77-96 (erts_alloc_loader_state), OTP-29.1.1.
    pub(super) fn new() -> Self {
        // SAFETY: `LoaderStateRaw` is a C struct of integers, byte arrays, and raw pointers;
        // an all-zero representation is valid (`sys_memset(stp, 0, sizeof(*stp))`).
        let mut raw: LoaderStateRaw = unsafe { std::mem::zeroed() };
        raw.function = Term::NON_VALUE.word();
        raw.specific_op = -1;
        Self(UnsafeCell::new(raw))
    }

    // Port of erts/emulator/beam/beam_load.c:125-239 (erts_prepare_loading), OTP-29.1.1.
    pub(super) fn prepare(&self, group_leader: Term, code: PreparedLoading) {
        let size = std::mem::size_of::<PreparedLoading>();
        let Ok(raw) = erts_alloc_fnf(ErtsAlcType::PREPARED_CODE, size) else {
            erts_alloc_enomem(ErtsAlcType::PREPARED_CODE, size)
        };
        let module_word = Term::atom(code.module.name_atom).word();
        let on_load = code
            .meta
            .beamasm
            .as_ref()
            .and_then(|native| native.on_load_address())
            .map_or(ptr::null(), |addr| addr as *const u8);
        let (executable_region, loaded_size) = code
            .meta
            .beamasm
            .as_ref()
            .map(|native| {
                let (start, end) = native.code_range();
                (start as *const u8, (end.saturating_sub(start)) as u32)
            })
            .unwrap_or((ptr::null(), 0));
        let max_opcode = code.meta.beam.code.max_opcode;
        let checksum = code.meta.beam.checksum;
        let atom_count = code.meta.beam.atoms.len() as i32;
        let import_count = code.meta.beam.imports.len() as i32;
        let export_count = code.meta.beam.exports.len() as i32;
        let local_count = code.meta.beam.locals.len() as i32;
        let lambda_count = code.meta.beam.lambdas.len() as i64;
        let literal_count = code.meta.beam.literals.len() as i32;
        let record_count = code.meta.beam.records.len() as i32;
        let function_count = code.meta.beam.code.function_count as i32;
        let label_count = code.meta.beam.code.label_count as i32;

        let hdr = raw.as_ptr().cast::<PreparedLoading>();
        // SAFETY: `raw` is a fresh `ERTS_ALC_T_PREPARED_CODE` block of `size_of::<PreparedLoading>()`
        // bytes with 8-byte alignment (>= `align_of::<PreparedLoading>()`). Only `prepare_loading`
        // writes `self` here, before making the magic reference visible to any other caller.
        unsafe {
            hdr.write(code);
            let stp = &mut *self.0.get();
            stp.group_leader = group_leader.word();
            stp.module = module_word;
            stp.code_hdr = hdr;
            stp.load_hdr = hdr;
            stp.loaded_size = loaded_size;
            stp.on_load = on_load;
            stp.max_opcode = max_opcode;
            stp.executable_region = executable_region;
            stp.beam.module = module_word;
            stp.beam.checksum = checksum;
            stp.beam.atoms.count = atom_count;
            stp.beam.imports.count = import_count;
            stp.beam.exports.count = export_count;
            stp.beam.locals.count = local_count;
            stp.beam.lambdas.count = lambda_count;
            stp.beam.static_literals.count = literal_count;
            stp.beam.record.record_count = record_count;
            stp.beam.code.function_count = function_count;
            stp.beam.code.label_count = label_count;
            stp.beam.code.max_opcode = max_opcode as i32;
        }
    }

    // Port of erts/emulator/beam/beam_load.c:338-349 (erts_has_code_on_load), OTP-29.1.1.
    pub(super) fn has_on_load(&self) -> bool {
        // SAFETY: the preparer set `on_load` before making the magic reference reachable,
        // and `on_load` is never mutated afterward.
        unsafe { !(*self.0.get()).on_load.is_null() }
    }

    // Port of erts/emulator/beam/beam_load.c:355-370 (erts_module_for_prepared_code), OTP-29.1.1.
    pub(super) fn module_for_prepared_code(&self) -> Option<Atom> {
        // SAFETY: the caller of `finish_stage` holds the load permission across validation.
        let stp = unsafe { &*self.0.get() };
        if !stp.code_hdr.is_null() {
            Term::from_immed_word(stp.module)?.as_atom()
        } else {
            None
        }
    }

    // Port of erts/emulator/beam/jit/asm_load.c:1268-1275 (release the transferred code),
    // OTP-29.1.1.
    pub(super) fn take_code(&self) -> PreparedLoading {
        // SAFETY: only the load-permission holder transfers ownership, following validation.
        let stp = unsafe { &mut *self.0.get() };
        let hdr = stp.load_hdr;
        assert!(!hdr.is_null(), "validated code header");
        stp.load_hdr = ptr::null_mut();
        stp.code_hdr = ptr::null();
        stp.executable_region = ptr::null();
        stp.writable_region = ptr::null_mut();
        // SAFETY: `hdr` points to an initialized `PreparedLoading` allocated with
        // `ErtsAlcType::PREPARED_CODE`; we move it out and free the backing block.
        unsafe {
            let code = hdr.read();
            erts_free(
                ErtsAlcType::PREPARED_CODE,
                NonNull::new_unchecked(hdr.cast::<u8>()),
            );
            code
        }
    }
}

// Port of erts/emulator/beam/jit/asm_load.c:221-316 (beam_load_prepared_dtor), OTP-29.1.1.
impl Drop for LoaderState {
    fn drop(&mut self) {
        let stp = self.0.get_mut();
        if !stp.load_hdr.is_null() {
            let hdr = stp.load_hdr;
            stp.load_hdr = ptr::null_mut();
            stp.code_hdr = ptr::null();
            stp.executable_region = ptr::null();
            stp.writable_region = ptr::null_mut();
            // SAFETY: `hdr` was allocated with `ErtsAlcType::PREPARED_CODE` and initialized in
            // `prepare`, and `take_code` was never called. Dropping the magic binary excludes
            // all other accesses.
            unsafe {
                ptr::drop_in_place(hdr);
                erts_free(
                    ErtsAlcType::PREPARED_CODE,
                    NonNull::new_unchecked(hdr.cast::<u8>()),
                );
            }
        }
    }
}
