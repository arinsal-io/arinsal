//! Port of erts/emulator/beam/beam_code.h (`BeamCodeHeader`, `BeamCodeLineTab`), OTP-29.1.1:
//! the layout every BeamAsm module image starts with, shared by the x86 and arm loaders.

pub use arinsal_beamops::BeamCodeHeader;

/// Words of `struct BeamCodeLineTab_` before the flexible `func_tab[]`.
/// `fname_ptr` (8), `loc_size` (4), pad (4), `loc_tab` (8).
// Port of erts/emulator/beam/beam_code.h:143-151 (struct BeamCodeLineTab_), OTP-29.1.1.
pub const BEAM_CODE_LINE_TAB_HEADER_BYTES: usize = 24;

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
