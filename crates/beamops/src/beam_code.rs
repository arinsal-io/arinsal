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
    /// Beyond erts (docs/runtime/maps-in-place-update.md): the module's threading-site table,
    /// or 0 when it has no site: its number of sites, then one `(return address, Y slot of the
    /// fun)` pair of words per site, sorted by return address. It lies in the module's image,
    /// as the line table does, and is reached the same way: from a return address through
    /// `find_range`.
    pub linear_sites: usize,
    /// `functions[1]`: the first entry of the function table.
    pub functions: [usize; 1],
}

impl BeamCodeHeader {
    /// The words before `functions`, in field order (every field is one word).
    pub fn head_words(&self) -> [u64; 20] {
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
            self.linear_sites as u64,
        ]
    }
}

const _: () = assert!(core::mem::offset_of!(BeamCodeHeader, functions) == 20 * 8);

/// `ERTS_COV_*`: the coverage mode of a module (`BeamCodeHeader.coverage_mode`) and of the
/// emulator (`erts_coverage_mode`).
// Port of erts/emulator/beam/global.h:1258-1262 (ERTS_COV_NONE .. ERTS_COV_LINE_COUNTERS),
// OTP-29.1.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u64)]
pub enum CoverageMode {
    /// `ERTS_COV_NONE`.
    #[default]
    None = 0,
    /// `ERTS_COV_FUNCTION`.
    Function = 1,
    /// `ERTS_COV_FUNCTION_COUNTERS`.
    FunctionCounters = 2,
    /// `ERTS_COV_LINE`.
    Line = 3,
    /// `ERTS_COV_LINE_COUNTERS`.
    LineCounters = 4,
}

impl CoverageMode {
    /// The mode of a `coverage_mode` word, `None` for any other value.
    pub fn from_word(word: u64) -> Self {
        match word {
            1 => Self::Function,
            2 => Self::FunctionCounters,
            3 => Self::Line,
            4 => Self::LineCounters,
            _ => Self::None,
        }
    }
}

/// `BeamDebugItem`: one item of the module's debug table in its image.
// Port of erts/emulator/beam/beam_code.h:156-162 (BeamDebugItem), OTP-29.1.1.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct BeamDebugItem {
    /// `location_index`: the line instruction of the item's `debug_line`, `u32::MAX` if none.
    pub location_index: u32,
    /// `frame_size`.
    pub frame_size: i16,
    /// `num_vars`.
    pub num_vars: u16,
    /// `num_calls_terms`.
    pub num_calls_terms: u32,
    /// `first`: the item's `2 * num_vars + num_calls_terms` terms.
    pub first: *const u64,
}

/// `struct BeamDebugTab_`: the debug table `BeamCodeHeader.debug` points at.
// Port of erts/emulator/beam/beam_code.h:164-167 (BeamDebugTab), OTP-29.1.1.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct BeamDebugTab {
    /// `item_count`.
    pub item_count: u32,
    /// `items`.
    pub items: *const BeamDebugItem,
}

const _: () = {
    assert!(core::mem::size_of::<BeamDebugItem>() == 24);
    assert!(core::mem::size_of::<BeamDebugTab>() == 16);
};
