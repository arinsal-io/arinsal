//! Port of erts/emulator/beam/beam_code.h (`BeamCodeHeader`), OTP-29.1.1: the module header
//! `beam_load_prepare_emit` allocates as `stp->load_hdr` and every BeamAsm module image starts with.

/// `BeamCodeHeader` of a BeamAsm build: the module header the code begins with, followed by
/// the `functions` table (one entry per function plus the end of the last one).
// Port of erts/emulator/beam/beam_code.h:58-146 (struct beam_code_header), OTP-29.1.1.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BeamCodeHeader {
    /// `num_functions`.
    pub num_functions: u64,
    /// `attr_ptr`.
    pub attr_ptr: usize,
    /// `attr_size`.
    pub attr_size: u64,
    /// `attr_size_on_heap`.
    pub attr_size_on_heap: u64,
    /// `compile_ptr`.
    pub compile_ptr: usize,
    /// `compile_size`.
    pub compile_size: u64,
    /// `compile_size_on_heap`.
    pub compile_size_on_heap: u64,
    /// `literal_area`.
    pub literal_area: *mut arinsal_term::ErtsLiteralArea,
    /// `on_load`: the `ErtsCodeInfo` of the `-on_load` function, or 0.
    pub on_load: usize,
    /// `line_table`.
    pub line_table: usize,
    /// `coverage_mode`.
    pub coverage_mode: u64,
    /// `coverage`.
    pub coverage: usize,
    /// `line_coverage_valid`.
    pub line_coverage_valid: usize,
    /// `loc_index_to_cover_id`.
    pub loc_index_to_cover_id: usize,
    /// `line_coverage_len`.
    pub line_coverage_len: u64,
    /// `debug`.
    pub debug: usize,
    /// `debugger_flags`.
    pub debugger_flags: u64,
    /// `md5_ptr`.
    pub md5_ptr: usize,
    /// `are_nifs`.
    pub are_nifs: usize,
    /// `functions[1]`: the first entry of the function table.
    pub functions: [usize; 1],
}

impl BeamCodeHeader {
    /// The words before `functions`, in field order (every field is one word).
    pub fn head_words(&self) -> [u64; 19] {
        [
            self.num_functions,
            self.attr_ptr as u64,
            self.attr_size,
            self.attr_size_on_heap,
            self.compile_ptr as u64,
            self.compile_size,
            self.compile_size_on_heap,
            self.literal_area as u64,
            self.on_load as u64,
            self.line_table as u64,
            self.coverage_mode,
            self.coverage as u64,
            self.line_coverage_valid as u64,
            self.loc_index_to_cover_id as u64,
            self.line_coverage_len,
            self.debug as u64,
            self.debugger_flags,
            self.md5_ptr as u64,
            self.are_nifs as u64,
        ]
    }
}

const _: () = assert!(core::mem::offset_of!(BeamCodeHeader, functions) == 19 * 8);
