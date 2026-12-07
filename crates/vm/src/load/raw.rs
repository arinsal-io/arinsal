//! Port of erts/emulator/beam/jit/load.h (LoaderState) and the magic binary that carries it
//! (beam_load.c erts_alloc_loader_state, jit/asm_load.c beam_load_prepared_dtor), OTP-29.1.1.

use super::LoadHdr;
use crate::beamasm_integration::CompiledVersion;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_term::{Atom, Term};
use std::cell::UnsafeCell;
use std::ptr::{self, NonNull};
use std::sync::Arc;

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
    /// The `BeamCodeHeader` in the executable region, set by `beam_load_finish_emit`.
    code_hdr: *const u8,
    /// `ERTS_ALC_T_PREPARED_CODE` block: the code header the loader builds.
    load_hdr: *mut LoadHdr,
    codev_size: i32,
    ci: i32,
    labels: *mut Label,
    loaded_size: u32,
    may_load_nif: i32,
    /// The `on_load` entry point if any; kept by `beam_load_finalize_code`.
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
    /// The emitted module (`Arc::into_raw`), owned until `beam_load_finalize_code` takes it;
    /// the dtor purges uncommitted code (`beamasm_purge_module`).
    executable_region: *const CompiledVersion,
    writable_region: *mut u8,
    function_number: i32,
    last_label: i32,
    op_allocator: BeamOpAllocator,
    beam: BeamFileRaw,
}

// Port of erts/emulator/beam/jit/asm_load.c:215-316 (beam_load_prepared_dtor), OTP-29.1.1.
arinsal_term::magic_payload!(LoaderState => beam_load_prepared_dtor);
/// Magic binary payload of `erts_alloc_loader_state` (`LoaderState` of `beam/jit/load.h`).
#[repr(transparent)]
pub(crate) struct LoaderState(UnsafeCell<LoaderStateRaw>);

const _: () = {
    assert!(std::mem::size_of::<LoaderState>() == 568);
    assert!(std::mem::align_of::<LoaderState>() == 8);
    assert!(std::mem::align_of::<LoadHdr>() <= 8);
};

// SAFETY: the preparer writes the fields before the magic reference is reachable;
// `erts_finish_loading` holds the node's code-load permission for every later write
// (`finalize_code`, `beam_load_prepared_dtor`); other users only read `on_load`, `module` and
// `code_hdr`, which are not written after preparation until the code-load permission holder
// finishes the load. Dropping the last magic reference excludes all accesses.
unsafe impl Sync for LoaderState {}
// SAFETY: `LoadHdr` and `CompiledVersion` are `Send`; the other pointer fields are null or
// non-owning pointers into the executable region.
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

    /// `stp->module = *modp; stp->group_leader = group_leader;`
    // Port of erts/emulator/beam/beam_load.c:132-134 (erts_prepare_loading), OTP-29.1.1.
    pub(super) fn set_module(&self, module: Atom, group_leader: Term) {
        // SAFETY: only the preparer writes here, before the magic reference is reachable.
        let stp = unsafe { &mut *self.0.get() };
        stp.module = Term::atom(module).word();
        stp.group_leader = group_leader.word();
    }

    /// The header fields `beamfile_read` fills in `stp->beam`.
    // Port of erts/emulator/beam/beam_file.c (beamfile_read), OTP-29.1.1.
    pub(super) fn set_beam_header(&self, module: Atom, beam: &arinsal_beam::BeamFile) {
        // SAFETY: only the preparer writes here, before the magic reference is reachable.
        let stp = unsafe { &mut *self.0.get() };
        let file = &mut stp.beam;
        file.module = Term::atom(module).word();
        file.checksum = beam.checksum;
        file.atoms.count = beam.atoms.len() as i32;
        file.imports.count = beam.imports.len() as i32;
        file.exports.count = beam.exports.len() as i32;
        file.locals.count = beam.locals.len() as i32;
        file.lambdas.count = beam.lambdas.len() as i64;
        file.static_literals.count = beam.literals.len() as i32;
        file.record.record_count = beam.records.len() as i32;
        file.code.function_count = beam.code.function_count as i32;
        file.code.label_count = beam.code.label_count as i32;
        file.code.max_opcode = beam.code.max_opcode as i32;
    }

    /// `stp->module`.
    pub(super) fn module(&self) -> Atom {
        // SAFETY: written by the preparer before the magic reference is reachable.
        let word = unsafe { (*self.0.get()).module };
        Term::from_immed_word(word)
            .and_then(Term::as_atom)
            .expect("prepared module atom")
    }

    /// `stp->beam.module`.
    pub(super) fn beam_module(&self) -> u64 {
        // SAFETY: written by the preparer before the magic reference is reachable.
        unsafe { (*self.0.get()).beam.module }
    }

    /// What `beam_load_finish_emit` leaves in the loader state: the code header it built
    /// (`load_hdr`), the executable region, its code header and `on_load` entry.
    // Port of erts/emulator/beam/jit/asm_load.c:972-1132 (beam_load_finish_emit), OTP-29.1.1.
    pub(super) fn finish_emit(&self, load_hdr: LoadHdr, native: Arc<CompiledVersion>) {
        let size = std::mem::size_of::<LoadHdr>();
        let Ok(block) = erts_alloc_fnf(ErtsAlcType::PREPARED_CODE, size) else {
            erts_alloc_enomem(ErtsAlcType::PREPARED_CODE, size)
        };
        let on_load = native
            .on_load_address()
            .map_or(ptr::null(), |addr| addr as *const u8);
        let (start, end) = native.code_range();
        let code_hdr = native.code_header() as *const u8;
        let hdr = block.as_ptr().cast::<LoadHdr>();
        // SAFETY: `block` is a fresh `ERTS_ALC_T_PREPARED_CODE` block of `size_of::<LoadHdr>()`
        // bytes, 8-byte aligned (>= `align_of::<LoadHdr>()`). Only the preparer writes `self`
        // here, before the magic reference is reachable.
        unsafe {
            hdr.write(load_hdr);
            let stp = &mut *self.0.get();
            debug_assert!(stp.load_hdr.is_null() && stp.executable_region.is_null());
            stp.load_hdr = hdr;
            stp.code_hdr = code_hdr;
            stp.on_load = on_load;
            stp.loaded_size = (end - start) as u32;
            stp.max_opcode = stp.beam.code.max_opcode as u32;
            stp.executable_region = Arc::into_raw(native);
        }
    }

    // Port of erts/emulator/beam/beam_load.c:338-349 (erts_has_code_on_load), OTP-29.1.1.
    pub(crate) fn has_on_load(&self) -> bool {
        // SAFETY: the preparer set `on_load` before the magic reference is reachable, and
        // `beam_load_finalize_code` keeps it.
        unsafe { !(*self.0.get()).on_load.is_null() }
    }

    // Port of erts/emulator/beam/beam_load.c:355-370 (erts_module_for_prepared_code), OTP-29.1.1.
    pub(crate) fn module_for_prepared_code(&self) -> Option<Atom> {
        // SAFETY: the caller of `finish_stage` holds the load permission across validation.
        let stp = unsafe { &*self.0.get() };
        if !stp.code_hdr.is_null() {
            Term::from_immed_word(stp.module)?.as_atom()
        } else {
            None
        }
    }

    /// The transfer of `beam_load_finalize_code`: the code header the loader built moves to
    /// the module instance, and the executable region is no longer the loader's.
    // Port of erts/emulator/beam/jit/asm_load.c:1135-1275 (beam_load_finalize_code), OTP-29.1.1.
    pub(super) fn finalize_code(&self) -> (LoadHdr, Arc<CompiledVersion>) {
        // SAFETY: only the load-permission holder transfers ownership, following validation.
        let stp = unsafe { &mut *self.0.get() };
        let hdr = stp.load_hdr;
        let region = stp.executable_region;
        assert!(!hdr.is_null() && !region.is_null(), "validated code header");
        stp.load_hdr = ptr::null_mut();
        stp.code_hdr = ptr::null();
        stp.executable_region = ptr::null();
        stp.writable_region = ptr::null_mut();
        // SAFETY: `hdr` holds the `LoadHdr` written by `finish_emit` in a `PREPARED_CODE`
        // block; it is moved out once and the block freed. `region` came from `Arc::into_raw`
        // in `finish_emit` and is taken back once.
        unsafe {
            let load_hdr = hdr.read();
            erts_free(
                ErtsAlcType::PREPARED_CODE,
                NonNull::new_unchecked(hdr.cast::<u8>()),
            );
            (load_hdr, Arc::from_raw(region))
        }
    }

    /// Frees what the loader still owns; safe to call more than once.
    // Port of erts/emulator/beam/jit/asm_load.c:221-316 (beam_load_prepared_dtor), OTP-29.1.1.
    pub(super) fn beam_load_prepared_dtor(&self) {
        // SAFETY: called by the code-load permission holder in `erts_finish_loading`, or by
        // the magic binary's destructor when no reference remains.
        let stp = unsafe { &mut *self.0.get() };
        let hdr = std::mem::replace(&mut stp.load_hdr, ptr::null_mut());
        if !hdr.is_null() {
            // SAFETY: `hdr` holds an initialized `LoadHdr` in a `PREPARED_CODE` block that
            // `finalize_code` did not take.
            unsafe {
                ptr::drop_in_place(hdr);
                erts_free(
                    ErtsAlcType::PREPARED_CODE,
                    NonNull::new_unchecked(hdr.cast::<u8>()),
                );
            }
        }
        let region = std::mem::replace(&mut stp.executable_region, ptr::null());
        stp.code_hdr = ptr::null();
        stp.writable_region = ptr::null_mut();
        if !region.is_null() {
            // SAFETY: `region` came from `Arc::into_raw` in `finish_emit` and was not taken;
            // dropping the uncommitted version purges its code (`beamasm_purge_module`).
            drop(unsafe { Arc::from_raw(region) });
        }
    }
}

impl Drop for LoaderState {
    fn drop(&mut self) {
        self.beam_load_prepared_dtor();
    }
}
