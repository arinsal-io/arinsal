//! Port of erts/emulator/beam/beam_code.h (`BeamCodeHeader`, `BeamCodeLineTab`), OTP-29.1.1:
//! the layout every BeamAsm module image starts with, shared by the x86 and arm loaders.

/// `BeamCodeHeader` of a BeamAsm build: the module header the code begins with, followed by
/// the `functions` table (one entry per function plus the end of the last one). Pointers are
/// carried as addresses.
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
    pub literal_area: usize,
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

/// Words of `struct BeamCodeLineTab_` before the flexible `func_tab[]`.
/// `fname_ptr` (8), `loc_size` (4), pad (4), `loc_tab` (8).
// Port of erts/emulator/beam/beam_code.h:143-151 (struct BeamCodeLineTab_), OTP-29.1.1.
pub const BEAM_CODE_LINE_TAB_HEADER_BYTES: usize = 24;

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

/// Byte offsets of the module image head the arm loader emits in front of the code: the
/// `BeamCodeHeader` and its `functions[]`, then the `BeamCodeLineTab` with its `func_tab[]`,
/// the location items, the filename terms and `loc_tab`.
// Port of erts/emulator/beam/jit/asm_load.c:795-889 (finish_line_table) and
// jit/beam_jit_common.cpp (BeamModuleAssembler::codegen: header and `functions`), OTP-29.1.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodeHeaderLayout {
    /// Number of functions.
    pub num_functions: usize,
    /// Number of location items (`num_instrs`).
    pub num_lines: usize,
    /// Number of filename terms.
    pub num_names: usize,
}

impl CodeHeaderLayout {
    /// `sizeof(BeamCodeHeader) + 8 * num_functions`: the header, `functions[0..=n]`.
    pub const fn line_tab(&self) -> usize {
        core::mem::size_of::<BeamCodeHeader>() + 8 * self.num_functions
    }

    /// `lt->func_tab[0]`.
    pub const fn func_tab(&self) -> usize {
        self.line_tab() + BEAM_CODE_LINE_TAB_HEADER_BYTES
    }

    /// The location items (`num_instrs + 1`, the last is the end of the module code).
    pub const fn items(&self) -> usize {
        self.func_tab() + (self.num_functions + 1) * 8
    }

    /// `lt->fname_ptr`.
    pub const fn fnames(&self) -> usize {
        self.items() + (self.num_lines + 1) * 8
    }

    /// `lt->loc_tab`: 4-byte locations, `num_instrs + 1` entries.
    pub const fn locs(&self) -> usize {
        self.fnames() + self.num_names * 8
    }

    /// Size of the whole head, rounded to 64 bytes so the code behind it keeps its alignment.
    pub const fn total(&self) -> usize {
        (self.locs() + (self.num_lines + 1) * 4).next_multiple_of(64)
    }
}
