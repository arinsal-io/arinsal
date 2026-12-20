//! The parsed BEAM file of the loader: `BeamFile` and its tables, as beam_file.h lays them out,
//! and the beam_file.c functions that work on a read file (`beamfile_free`,
//! `beamfile_add_literal`, `beamfile_get_literal`, `beamfile_move_literals`).
//! Port of erts/emulator/beam/beam_file.h and beam_file.c, OTP-29.1.1.
//!
//! `beamfile_read` and the `parse_*_chunk` functions are in `arinsal_beamops` (beam_file.rs),
//! next to the code reader (`beamcodereader_next`) they share with the loader: the code reader
//! needs the generic instruction table (`gen_opc[]` of beam_opcodes.c) that `arinsal_beamops`
//! generates for the target JIT.

#![deny(unsafe_code)]

pub mod disasm;
pub mod erl_md5;
#[allow(unsafe_code)]
mod raw;

pub use disasm::{AllocKind, Allocation, BeamError, Instr, Operand};
pub use raw::Entries;

use arinsal_term::{Atom, LiteralAreaOwner, LiteralFragments, Term};

/// `alloc`, `entries`, `entries_mut`, `count` and `is_null` of a count + pointer table: the
/// count and the pointer are only set together.
macro_rules! table {
    ($table:ty, $count:ident, $entries:ident, $elem:ty, $count_ty:ty) => {
        impl $table {
            /// `entries = erts_alloc(ERTS_ALC_T_PREPARED_CODE, ...); count = n;` with every entry
            /// set to `fill`.
            pub fn alloc(&mut self, count: usize, fill: $elem) {
                self.$entries.free();
                self.$entries = Entries::alloc(count, fill);
                self.$count = count as $count_ty;
            }

            /// The entries.
            pub fn entries(&self) -> &[$elem] {
                self.$entries.get(self.$count as usize)
            }

            /// The entries, for writing.
            pub fn entries_mut(&mut self) -> &mut [$elem] {
                self.$entries.get_mut(self.$count as usize)
            }

            /// The number of entries.
            pub fn count(&self) -> usize {
                self.$count as usize
            }

            /// Whether the table was not allocated (`entries == NULL`).
            pub fn is_null(&self) -> bool {
                self.$entries.is_null()
            }

            /// `erts_free(ERTS_ALC_T_PREPARED_CODE, entries); entries = NULL;`
            pub fn free(&mut self) {
                self.$entries.free();
            }
        }
    };
}

/// `CHECKSUM_SIZE`.
pub const CHECKSUM_SIZE: usize = 16;

/// `MakeIffId(a, b, c, d)`.
pub const fn make_iff_id(id: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*id)
}

/// `IFF_File`: the form after its `FOR1` header.
// Port of erts/emulator/beam/beam_file.h:37-42 (IFF_File), OTP-29.1.1.
#[repr(C)]
pub struct IffFile {
    /// `form_id`.
    pub form_id: i32,
    /// `size`: the bytes of the form.
    pub size: i32,
    /// `data`: the first byte of the form, in the bytes given to `beamfile_read`.
    pub data: *const u8,
}

/// The `{data, size}` of a data-only chunk or of the code: a range of the bytes given to
/// `beamfile_read`, which erts does not copy. [`DataChunk::slice`] reads it from those bytes.
// Port of erts/emulator/beam/beam_file.h:222-225 (the data-only chunks), OTP-29.1.1.
#[repr(C)]
pub struct DataChunk {
    /// `data`: null for a missing chunk.
    pub data: *const u8,
    /// `size`.
    pub size: i32,
}

impl DataChunk {
    const EMPTY: Self = Self {
        data: std::ptr::null(),
        size: 0,
    };

    /// The chunk `bytes` of the input.
    pub fn new(bytes: &[u8]) -> Self {
        Self {
            data: bytes.as_ptr(),
            size: bytes.len() as i32,
        }
    }

    /// The chunk's bytes in `input`, the bytes the file was read from. Empty for a missing
    /// chunk, or when `input` is not the file's bytes.
    pub fn slice<'a>(&self, input: &'a [u8]) -> &'a [u8] {
        let start = (self.data as usize).wrapping_sub(input.as_ptr() as usize);
        input
            .get(start..start.wrapping_add(self.size as usize))
            .filter(|_| !self.data.is_null())
            .unwrap_or_default()
    }
}

/// `BeamFile_Code`.
// Port of erts/emulator/beam/beam_file.h:64-71 (BeamFile_Code), OTP-29.1.1.
#[repr(C)]
pub struct BeamFileCode {
    /// `function_count`.
    pub function_count: i32,
    /// `label_count`.
    pub label_count: i32,
    /// `max_opcode`.
    pub max_opcode: i32,
    /// `data`: the instructions, after the code header.
    pub data: *const u8,
    /// `size`.
    pub size: i32,
}

impl BeamFileCode {
    /// The instructions in `input`, the bytes the file was read from.
    pub fn slice<'a>(&self, input: &'a [u8]) -> &'a [u8] {
        DataChunk {
            data: self.data,
            size: self.size,
        }
        .slice(input)
    }
}

/// `BeamFile_AtomTable`: entry 0 is `THE_NON_VALUE`, the slot of the empty list.
// Port of erts/emulator/beam/beam_file.h:59-62 (BeamFile_AtomTable), OTP-29.1.1.
#[repr(C)]
pub struct BeamFileAtomTable {
    /// `count`, including entry 0.
    count: i32,
    /// `entries`.
    entries: Entries<Term>,
}

table!(BeamFileAtomTable, count, entries, Term, i32);

impl BeamFileAtomTable {
    /// The atom of entry `index` (one-based in the file); `None` for 0 or out of range.
    pub fn atom(&self, index: usize) -> Option<Atom> {
        self.entries().get(index)?.as_atom()
    }
}

/// `BeamFile_ImportEntry`.
// Port of erts/emulator/beam/beam_file.h:86-90 (BeamFile_ImportEntry), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BeamFileImportEntry {
    /// `module`.
    pub module: Term,
    /// `function`.
    pub function: Term,
    /// `arity`.
    pub arity: i32,
}

/// `BeamFile_ImportTable`.
// Port of erts/emulator/beam/beam_file.h:92-95 (BeamFile_ImportTable), OTP-29.1.1.
#[repr(C)]
pub struct BeamFileImportTable {
    /// `count`.
    count: i32,
    /// `entries`.
    entries: Entries<BeamFileImportEntry>,
}

table!(
    BeamFileImportTable,
    count,
    entries,
    BeamFileImportEntry,
    i32
);

/// `BeamFile_ExportEntry`.
// Port of erts/emulator/beam/beam_file.h:73-79 (BeamFile_ExportEntry), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BeamFileExportEntry {
    /// `function`.
    pub function: Term,
    /// `arity`.
    pub arity: i32,
    /// `label`: the entry point.
    pub label: i32,
}

/// `BeamFile_ExportTable`, for the exports and the locals.
// Port of erts/emulator/beam/beam_file.h:81-84 (BeamFile_ExportTable), OTP-29.1.1.
#[repr(C)]
pub struct BeamFileExportTable {
    /// `count`.
    count: i32,
    /// `entries`.
    entries: Entries<BeamFileExportEntry>,
}

table!(
    BeamFileExportTable,
    count,
    entries,
    BeamFileExportEntry,
    i32
);

/// `BeamFile_LambdaEntry`.
// Port of erts/emulator/beam/beam_file.h:97-105 (BeamFile_LambdaEntry), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BeamFileLambdaEntry {
    /// `index`.
    pub index: i32,
    /// `old_uniq`.
    pub old_uniq: i32,
    /// `function`.
    pub function: Term,
    /// `num_free`.
    pub num_free: i32,
    /// `arity`.
    pub arity: i32,
    /// `label`.
    pub label: i32,
}

/// `BeamFile_LambdaTable`.
// Port of erts/emulator/beam/beam_file.h:107-110 (BeamFile_LambdaTable), OTP-29.1.1.
#[repr(C)]
pub struct BeamFileLambdaTable {
    /// `count`.
    count: i64,
    /// `entries`.
    entries: Entries<BeamFileLambdaEntry>,
}

table!(
    BeamFileLambdaTable,
    count,
    entries,
    BeamFileLambdaEntry,
    i64
);

/// `BeamFile_LineEntry`.
// Port of erts/emulator/beam/beam_file.h:112-115 (BeamFile_LineEntry), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct BeamFileLineEntry {
    /// `location`: the line.
    pub location: i32,
    /// `name_index`: index in `names`, 0 for the module's own file.
    pub name_index: i32,
}

/// `BEAMFILE_EXECUTABLE_LINE`: the `executable_line` instruction is used.
pub const BEAMFILE_EXECUTABLE_LINE: i32 = 1;
/// `BEAMFILE_FORCE_LINE_COUNTERS`: force emission of line counters.
pub const BEAMFILE_FORCE_LINE_COUNTERS: i32 = 2;

/// `BeamFile_LineTable`. Empty (`items == NULL`) when the module has no line chunk.
// Port of erts/emulator/beam/beam_file.h:117-127 (BeamFile_LineTable), OTP-29.1.1.
#[repr(C)]
pub struct BeamFileLineTable {
    /// `instruction_count`.
    pub instruction_count: i32,
    /// `flags`: `BEAMFILE_EXECUTABLE_LINE`, `BEAMFILE_FORCE_LINE_COUNTERS`.
    pub flags: i32,
    /// `name_count`, including the implicit `"<module>.erl"`.
    name_count: i32,
    /// `names`: the literal index of each file name.
    names: Entries<i64>,
    /// `location_size`: 2 or 4 bytes per location in the code header's line table.
    pub location_size: i32,
    /// `item_count`, including the "undefined location" entry 0.
    item_count: i32,
    /// `items`.
    items: Entries<BeamFileLineEntry>,
}

impl BeamFileLineTable {
    /// Allocates `item_count` zeroed items and `name_count` names.
    pub fn alloc(&mut self, item_count: usize, name_count: usize) {
        self.items.free();
        self.names.free();
        self.items = Entries::alloc(item_count, BeamFileLineEntry::default());
        self.item_count = item_count as i32;
        self.names = Entries::alloc(name_count, 0);
        self.name_count = name_count as i32;
    }

    /// `items[0..item_count]`; empty without a line chunk.
    pub fn items(&self) -> &[BeamFileLineEntry] {
        self.items.get(self.item_count as usize)
    }

    /// The items, for writing.
    pub fn items_mut(&mut self) -> &mut [BeamFileLineEntry] {
        self.items.get_mut(self.item_count as usize)
    }

    /// `names[0..name_count]`.
    pub fn names(&self) -> &[i64] {
        self.names.get(self.name_count as usize)
    }

    /// The names, for writing.
    pub fn names_mut(&mut self) -> &mut [i64] {
        self.names.get_mut(self.name_count as usize)
    }

    /// Whether the module has a line table (`lines.items != NULL`).
    pub fn is_present(&self) -> bool {
        !self.items.is_null()
    }
}

/// `BEAM_TYPES_VERSION`.
pub const BEAM_TYPES_VERSION: i32 = 4;
/// `BEAM_TYPE_ATOM`.
pub const BEAM_TYPE_ATOM: i32 = 1 << 0;
/// `BEAM_TYPE_BITSTRING`.
pub const BEAM_TYPE_BITSTRING: i32 = 1 << 1;
/// `BEAM_TYPE_FLOAT`.
pub const BEAM_TYPE_FLOAT: i32 = 1 << 3;
/// `BEAM_TYPE_INTEGER`.
pub const BEAM_TYPE_INTEGER: i32 = 1 << 5;
/// `BEAM_TYPE_ANY`.
pub const BEAM_TYPE_ANY: i32 = (1 << 13) - 1;
/// `BEAM_TYPE_HAS_LOWER_BOUND`.
pub const BEAM_TYPE_HAS_LOWER_BOUND: i32 = 1 << 13;
/// `BEAM_TYPE_HAS_UPPER_BOUND`.
pub const BEAM_TYPE_HAS_UPPER_BOUND: i32 = 1 << 14;
/// `BEAM_TYPE_HAS_UNIT`.
pub const BEAM_TYPE_HAS_UNIT: i32 = 1 << 15;
/// `BEAM_TYPE_METADATA_MASK`.
pub const BEAM_TYPE_METADATA_MASK: i32 =
    BEAM_TYPE_HAS_LOWER_BOUND | BEAM_TYPE_HAS_UPPER_BOUND | BEAM_TYPE_HAS_UNIT;

/// `BeamType`.
// Port of erts/emulator/beam/beam_types.h:72-91 (BeamType), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BeamType {
    /// `type_union`: the possible types, `BEAM_TYPE_*`.
    pub type_union: i32,
    /// `metadata_flags`: `BEAM_TYPE_HAS_*`.
    pub metadata_flags: i32,
    /// `min`, valid with `BEAM_TYPE_HAS_LOWER_BOUND`.
    pub min: i64,
    /// `max`, valid with `BEAM_TYPE_HAS_UPPER_BOUND`.
    pub max: i64,
    /// `size_unit`, valid with `BEAM_TYPE_HAS_UNIT`.
    pub size_unit: u8,
}

impl BeamType {
    /// A zeroed entry, before `beam_types_decode_type` fills it.
    pub const ZERO: Self = Self {
        type_union: 0,
        metadata_flags: 0,
        min: 0,
        max: 0,
        size_unit: 0,
    };

    /// `beam_types_decode_type`: the union and metadata flags of the two type bytes, and how
    /// many extra bytes follow; `None` (`-1`) for an empty union or metadata on a wrong type.
    // Port of erts/emulator/beam/beam_types.c:44-82 (beam_types_decode_type), OTP-29.1.1.
    pub fn decode_type(data: [u8; 2], out: &mut BeamType) -> Option<usize> {
        let flags = i32::from(u16::from_be_bytes(data));
        if flags == 0 {
            return None;
        }
        let mut extra = 0;
        out.type_union = flags & BEAM_TYPE_ANY;
        out.metadata_flags = flags & BEAM_TYPE_METADATA_MASK;
        if out.metadata_flags & BEAM_TYPE_HAS_LOWER_BOUND != 0 {
            if out.type_union & (BEAM_TYPE_FLOAT | BEAM_TYPE_INTEGER) == 0 {
                return None;
            }
            extra += 8;
        }
        if out.metadata_flags & BEAM_TYPE_HAS_UPPER_BOUND != 0 {
            if out.type_union & (BEAM_TYPE_FLOAT | BEAM_TYPE_INTEGER) == 0 {
                return None;
            }
            extra += 8;
        }
        if out.metadata_flags & BEAM_TYPE_HAS_UNIT != 0 {
            if out.type_union & BEAM_TYPE_BITSTRING == 0 {
                return None;
            }
            extra += 1;
        }
        Some(extra)
    }

    /// `beam_types_decode_extra`: the bounds and unit in the extra bytes.
    // Port of erts/emulator/beam/beam_types.c:84-105 (beam_types_decode_extra), OTP-29.1.1.
    pub fn decode_extra(mut data: &[u8], out: &mut BeamType) {
        out.min = arinsal_term::MAX_SMALL + 1;
        out.max = arinsal_term::MIN_SMALL - 1;
        out.size_unit = 1;
        if out.metadata_flags & BEAM_TYPE_HAS_LOWER_BOUND != 0 {
            out.min = i64::from_be_bytes(data[..8].try_into().expect("eight bytes"));
            data = &data[8..];
        }
        if out.metadata_flags & BEAM_TYPE_HAS_UPPER_BOUND != 0 {
            out.max = i64::from_be_bytes(data[..8].try_into().expect("eight bytes"));
            data = &data[8..];
        }
        if out.metadata_flags & BEAM_TYPE_HAS_UNIT != 0 {
            out.size_unit = data[0].wrapping_add(1);
        }
    }
}

/// `BeamFile_TypeTable`: entry 0 is always the "any type".
// Port of erts/emulator/beam/beam_file.h:147-153 (BeamFile_TypeTable), OTP-29.1.1.
#[repr(C)]
pub struct BeamFileTypeTable {
    /// `count`.
    count: i32,
    /// `fallback`: the table of `init_fallback_type_table`.
    pub fallback: i8,
    /// `entries`.
    entries: Entries<BeamType>,
}

table!(BeamFileTypeTable, count, entries, BeamType, i32);

/// `BEAMFILE_DEBUG_INFO_ENTRY_FRAME_SIZE`.
pub const BEAMFILE_DEBUG_INFO_ENTRY_FRAME_SIZE: u64 = 0;
/// `BEAMFILE_DEBUG_INFO_ENTRY_VAR_MAPPINGS`.
pub const BEAMFILE_DEBUG_INFO_ENTRY_VAR_MAPPINGS: u64 = 1;
/// `BEAMFILE_DEBUG_INFO_ENTRY_CALLS`.
pub const BEAMFILE_DEBUG_INFO_ENTRY_CALLS: u64 = 2;
/// `BEAMFILE_FRAMESIZE_ENTRY`.
pub const BEAMFILE_FRAMESIZE_ENTRY: i32 = -2;
/// `BEAMFILE_FRAMESIZE_NONE`.
pub const BEAMFILE_FRAMESIZE_NONE: i32 = -1;

/// `BeamFile_DebugItem`.
// Port of erts/emulator/beam/beam_file.h:163-169 (BeamFile_DebugItem), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BeamFileDebugItem {
    /// `location_index`, set by the emitter of `debug_line`.
    pub location_index: u32,
    /// `frame_size`: words, `BEAMFILE_FRAMESIZE_ENTRY` or `BEAMFILE_FRAMESIZE_NONE`.
    pub frame_size: i32,
    /// `num_vars`: name/value pairs from `first`.
    pub num_vars: i32,
    /// `num_calls_terms`: call terms after the variables.
    pub num_calls_terms: i32,
    /// `first`: the item's first term in `terms`.
    pub first: *const u64,
}

impl BeamFileDebugItem {
    /// The item `init_debug_item` makes.
    pub fn new(first: *const u64) -> Self {
        Self {
            location_index: u32::MAX,
            frame_size: -1,
            num_vars: 0,
            num_calls_terms: 0,
            first,
        }
    }
}

/// `BeamFile_DebugTable`. A variable name or call term with `is_literal` set holds a literal
/// index; a variable value is a small, an atom, `[]`, a literal index or a loader register
/// (`make_loader_x_reg`/`make_loader_y_reg`).
// Port of erts/emulator/beam/beam_file.h:171-177 (BeamFile_DebugTable), OTP-29.1.1.
#[repr(C)]
pub struct BeamFileDebugTable {
    /// `item_count`.
    item_count: i32,
    /// `term_count`.
    term_count: i32,
    /// `items`.
    items: Entries<BeamFileDebugItem>,
    /// `terms`: words that are terms, literal indexes or loader registers.
    terms: Entries<u64>,
    /// `is_literal`.
    is_literal: Entries<u8>,
}

impl BeamFileDebugTable {
    /// Allocates `item_count` items and `term_count` terms.
    pub fn alloc(&mut self, item_count: usize, term_count: usize) {
        self.free();
        self.item_count = item_count as i32;
        self.term_count = term_count as i32;
        self.items = Entries::alloc(item_count, BeamFileDebugItem::new(std::ptr::null()));
        self.terms = Entries::alloc(term_count, 0);
        self.is_literal = Entries::alloc(term_count, 0);
    }

    /// Frees the three arrays (`items == NULL` after).
    pub fn free(&mut self) {
        self.items.free();
        self.terms.free();
        self.is_literal.free();
    }

    /// `item_count`.
    pub fn item_count(&self) -> usize {
        self.item_count as usize
    }

    /// `term_count`.
    pub fn term_count(&self) -> usize {
        self.term_count as usize
    }

    /// `term_count -= count`: the terms of an ignored entry.
    pub fn forget_terms(&mut self, count: usize) {
        self.term_count -= (count as i32).min(self.term_count);
    }

    /// The items, for writing.
    pub fn items_mut(&mut self) -> &mut [BeamFileDebugItem] {
        self.items.get_mut(self.item_count as usize)
    }

    /// The terms `start..start + len` and their `is_literal` flags, for writing.
    pub fn terms_mut(&mut self, start: usize, len: usize) -> (&mut [u64], &mut [u8]) {
        let total = self.term_count as usize;
        (
            &mut self.terms.get_mut(total)[start..start + len],
            &mut self.is_literal.get_mut(total)[start..start + len],
        )
    }

    /// `items[0..item_count]`; empty without a debug chunk.
    pub fn items(&self) -> &[BeamFileDebugItem] {
        self.items.get(self.item_count as usize)
    }

    /// The terms of `item` and their `is_literal` flags: `2 * num_vars + num_calls_terms` of
    /// them from `item.first`.
    pub fn item_terms(&self, item: &BeamFileDebugItem) -> (&[u64], &[u8]) {
        let start = self.terms.index_of(item.first);
        let len = 2 * item.num_vars as usize + item.num_calls_terms as usize;
        let total = self.term_count as usize;
        (
            &self.terms.get(total)[start..start + len],
            &self.is_literal.get(total)[start..start + len],
        )
    }

    /// `terms[0..term_count]` and `is_literal[0..term_count]`.
    pub fn terms(&self) -> (&[u64], &[u8]) {
        let total = self.term_count as usize;
        (self.terms.get(total), self.is_literal.get(total))
    }

    /// `item->first - terms`: the index of the item's first term.
    pub fn first_index(&self, item: &BeamFileDebugItem) -> usize {
        self.terms.index_of(item.first)
    }

    /// The `first` pointer of the term at `index` (`tp`).
    pub fn term_ptr(&self, index: usize) -> *const u64 {
        self.terms.at(index)
    }
}

/// `BeamFile_Record`.
// Port of erts/emulator/beam/beam_file.h:179-183 (BeamFile_Record), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BeamFileRecord {
    /// `name`.
    pub name: Term,
    /// `def_literal`: the dynamic literal `[Definition | DefaultValues]`.
    pub def_literal: i64,
    /// `num_fields`.
    pub num_fields: i32,
}

/// `BeamFile_RecordTable`.
// Port of erts/emulator/beam/beam_file.h:185-189 (BeamFile_RecordTable), OTP-29.1.1.
#[repr(C)]
pub struct BeamFileRecordTable {
    /// `record_count`.
    record_count: i32,
    /// `total_field_count`.
    pub total_field_count: i32,
    /// `records`.
    records: Entries<BeamFileRecord>,
}

table!(
    BeamFileRecordTable,
    record_count,
    records,
    BeamFileRecord,
    i32
);

/// `BeamFile_LiteralEntry`.
// Port of erts/emulator/beam/beam_file.h:129-132 (BeamFile_LiteralEntry), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BeamFileLiteralEntry {
    /// `heap_fragments`: the fragments `value` is built on, null when it needs none.
    pub heap_fragments: LiteralFragments,
    /// `value`.
    pub value: Term,
}

impl BeamFileLiteralEntry {
    const EMPTY: Self = Self {
        heap_fragments: LiteralFragments::NULL,
        value: Term::NON_VALUE,
    };
}

/// `BeamFile_LiteralTable`.
// Port of erts/emulator/beam/beam_file.h:134-145 (BeamFile_LiteralTable), OTP-29.1.1.
#[repr(C)]
pub struct BeamFileLiteralTable {
    /// `heap_size`: the words of every entry's heap.
    pub heap_size: i64,
    /// `allocated`.
    allocated: i32,
    /// `count`.
    count: i32,
    /// `entries`.
    entries: Entries<BeamFileLiteralEntry>,
}

impl BeamFileLiteralTable {
    /// The number of literals.
    pub fn count(&self) -> usize {
        self.count as usize
    }

    /// Whether the table was not allocated (`entries == NULL`).
    pub fn is_null(&self) -> bool {
        self.entries.is_null()
    }

    /// `entries[0..count]`.
    pub fn entries(&self) -> &[BeamFileLiteralEntry] {
        self.entries.get(self.count as usize)
    }

    /// `beamfile_literal_dtor`.
    // Port of erts/emulator/beam/beam_file.c:1840-1849 (beamfile_literal_dtor), OTP-29.1.1.
    fn dtor(&mut self) {
        for entry in self.entries.get_mut(self.count as usize) {
            entry.heap_fragments.free();
        }
        self.entries.free();
    }
}

/// `BeamFile`: the tables `beamfile_read` builds from a BEAM file. The tables are
/// `ERTS_ALC_T_PREPARED_CODE` blocks freed by [`beamfile_free`]; the code and data-only chunks
/// point into the bytes that were read.
// Port of erts/emulator/beam/beam_file.h:191-226 (BeamFile, with BEAMASM), OTP-29.1.1.
#[repr(C)]
pub struct BeamFile {
    /// `iff`.
    pub iff: IffFile,
    /// `module`.
    pub module: Term,
    /// `checksum`.
    pub checksum: [u8; CHECKSUM_SIZE],
    /// `atoms`.
    pub atoms: BeamFileAtomTable,
    /// `imports`.
    pub imports: BeamFileImportTable,
    /// `exports`.
    pub exports: BeamFileExportTable,
    /// `locals`.
    pub locals: BeamFileExportTable,
    /// `lambdas`.
    pub lambdas: BeamFileLambdaTable,
    /// `lines`.
    pub lines: BeamFileLineTable,
    /// `types`.
    pub types: BeamFileTypeTable,
    /// `debug`.
    pub debug: BeamFileDebugTable,
    /// `record`.
    pub record: BeamFileRecordTable,
    /// `static_literals`: the literal chunk, indexed from 0.
    pub static_literals: BeamFileLiteralTable,
    /// `dynamic_literals`: literals made while loading, indexed from -1 down.
    pub dynamic_literals: BeamFileLiteralTable,
    /// `code`.
    pub code: BeamFileCode,
    /// `attributes`.
    pub attributes: DataChunk,
    /// `compile_info`.
    pub compile_info: DataChunk,
    /// `strings`.
    pub strings: DataChunk,
}

impl Default for BeamFile {
    /// `sys_memset(beam, 0, sizeof(*beam))`.
    fn default() -> Self {
        Self {
            iff: IffFile {
                form_id: 0,
                size: 0,
                data: std::ptr::null(),
            },
            module: Term::NON_VALUE,
            checksum: [0; CHECKSUM_SIZE],
            atoms: BeamFileAtomTable {
                count: 0,
                entries: Entries::NULL,
            },
            imports: BeamFileImportTable {
                count: 0,
                entries: Entries::NULL,
            },
            exports: BeamFileExportTable {
                count: 0,
                entries: Entries::NULL,
            },
            locals: BeamFileExportTable {
                count: 0,
                entries: Entries::NULL,
            },
            lambdas: BeamFileLambdaTable {
                count: 0,
                entries: Entries::NULL,
            },
            lines: BeamFileLineTable {
                instruction_count: 0,
                flags: 0,
                name_count: 0,
                names: Entries::NULL,
                location_size: 0,
                item_count: 0,
                items: Entries::NULL,
            },
            types: BeamFileTypeTable {
                count: 0,
                fallback: 0,
                entries: Entries::NULL,
            },
            debug: BeamFileDebugTable {
                item_count: 0,
                term_count: 0,
                items: Entries::NULL,
                terms: Entries::NULL,
                is_literal: Entries::NULL,
            },
            record: BeamFileRecordTable {
                record_count: 0,
                total_field_count: 0,
                records: Entries::NULL,
            },
            static_literals: BeamFileLiteralTable {
                heap_size: 0,
                allocated: 0,
                count: 0,
                entries: Entries::NULL,
            },
            dynamic_literals: BeamFileLiteralTable {
                heap_size: 0,
                allocated: 0,
                count: 0,
                entries: Entries::NULL,
            },
            code: BeamFileCode {
                function_count: 0,
                label_count: 0,
                max_opcode: 0,
                data: std::ptr::null(),
                size: 0,
            },
            attributes: DataChunk::EMPTY,
            compile_info: DataChunk::EMPTY,
            strings: DataChunk::EMPTY,
        }
    }
}

impl Drop for BeamFile {
    fn drop(&mut self) {
        beamfile_free(self);
    }
}

impl BeamFile {
    /// The module atom (`beam->module`).
    pub fn module_atom(&self) -> Atom {
        self.module.as_atom().expect("read module atom")
    }

    /// The atom of atom table entry `index`.
    pub fn atom(&self, index: usize) -> Option<Atom> {
        self.atoms.atom(index)
    }

    /// The type table, `init_fallback_type_table`'s single "any" entry when the module has no
    /// usable type chunk.
    pub fn types(&self) -> &[BeamType] {
        self.types.entries()
    }

    /// Reads a file's static literal into its table: the fragments it was decoded on, with
    /// `heap_size` counting their used words (`erts_used_frag_sz`).
    // Port of erts/emulator/beam/beam_file.c:1443-1452 (parse_decompressed_literals),
    // OTP-29.1.1.
    pub fn set_static_literal(&mut self, index: usize, fragments: LiteralFragments, value: Term) {
        let literals = &mut self.static_literals;
        literals.heap_size += fragments.used_frag_sz() as i64;
        literals.entries.get_mut(literals.count as usize)[index] = BeamFileLiteralEntry {
            heap_fragments: fragments,
            value,
        };
    }

    /// Allocates the static literal table of `count` entries, all empty.
    pub fn alloc_static_literals(&mut self, count: usize) {
        let literals = &mut self.static_literals;
        literals.entries = Entries::alloc(count, BeamFileLiteralEntry::EMPTY);
        literals.allocated = count as i32;
        literals.count = count as i32;
    }

    /// Points the tier-2 assembler's literal tables into the installed module's literal area.
    /// The caller keeps that area alive for the lifetime of the assembler.
    pub fn borrow_literals(&mut self, statics: &[Term], dynamics: &[Term]) {
        for (table, values) in [
            (&mut self.static_literals, statics),
            (&mut self.dynamic_literals, dynamics),
        ] {
            if !table.entries.is_null() {
                table.dtor();
            }
            table.heap_size = 0;
            table.count = values.len() as i32;
            table.allocated = table.count;
            if values.is_empty() {
                continue;
            }
            table.entries = Entries::alloc(values.len(), BeamFileLiteralEntry::EMPTY);
            for (entry, &value) in table.entries.get_mut(values.len()).iter_mut().zip(values) {
                entry.value = value;
            }
        }
    }
}

/// Build `ERTS_GLOBAL_LIT_ERL_FILE_SUFFIX`, the list `".erl"`.
// Port of erts/emulator/beam/beam_file.c (beamfile_init), OTP-29.1.1. Called once, from
// erl_init.
pub fn beamfile_init() {
    let mut build = arinsal_term::global_literal_allocate(8);
    let suffix = arinsal_term::TermBuilder::new(&mut build).string_to_list(".erl");
    arinsal_term::set_global_erl_file_suffix(build.register(suffix));
}

/// `beamfile_free`: frees every table; the file can be freed again.
// Port of erts/emulator/beam/beam_file.c:1851-1914 (beamfile_free), OTP-29.1.1.
pub fn beamfile_free(beam: &mut BeamFile) {
    beam.atoms.entries.free();
    beam.imports.entries.free();
    beam.exports.entries.free();
    beam.locals.entries.free();
    beam.lambdas.entries.free();
    if !beam.lines.items.is_null() {
        beam.lines.items.free();
        beam.lines.names.free();
    }
    beam.types.entries.free();
    if !beam.debug.items.is_null() {
        beam.debug.items.free();
        beam.debug.terms.free();
        beam.debug.is_literal.free();
    }
    beam.record.records.free();
    if !beam.static_literals.entries.is_null() {
        beam.static_literals.dtor();
    }
    if !beam.dynamic_literals.entries.is_null() {
        beam.dynamic_literals.dtor();
    }
}

/// `beamfile_add_literal`: copies `term` to a heap of its own in the dynamic literal table and
/// returns its index (`~i`). With `deduplicate`, an equal dynamic literal is reused.
// Port of erts/emulator/beam/beam_file.c:1916-1975 (beamfile_add_literal), OTP-29.1.1.
pub fn beamfile_add_literal(beam: &mut BeamFile, term: Term, deduplicate: bool) -> i64 {
    let literals = &mut beam.dynamic_literals;
    if !literals.entries.is_null() {
        if deduplicate
            && let Some(i) = literals
                .entries()
                .iter()
                .rposition(|entry| arinsal_term::exact_eq(term, entry.value))
        {
            return !(i as i64);
        }
        if literals.count == literals.allocated {
            let old = literals.allocated as usize;
            literals.allocated *= 2;
            literals.entries.realloc(
                old,
                literals.allocated as usize,
                BeamFileLiteralEntry::EMPTY,
            );
        }
    } else {
        literals.allocated = 32;
        literals.entries = Entries::alloc(32, BeamFileLiteralEntry::EMPTY);
    }
    let term_size = arinsal_term::size_object(term);
    literals.heap_size += term_size as i64;
    // `new_literal_fragment(term_size)` and `copy_struct(term, term_size, &hp, &frag->off_heap)`.
    let mut fragment = arinsal_term::HeapFactory::literal_fragment_init(term_size);
    let value = arinsal_term::copy_struct(term, &mut fragment, term_size);
    let i = literals.count as usize;
    literals.count += 1;
    literals.entries.get_mut(i + 1)[i] = BeamFileLiteralEntry {
        heap_fragments: fragment.close_literal_fragments(),
        value,
    };
    !(i as i64)
}

/// `beamfile_get_literal`: static indexes are positive, dynamic ones `~i`.
// Port of erts/emulator/beam/beam_file.c:1977-1999 (beamfile_get_literal), OTP-29.1.1.
pub fn beamfile_get_literal(beam: &BeamFile, index: i64) -> Term {
    let (literals, index) = if index >= 0 {
        (&beam.static_literals, index as usize)
    } else {
        (&beam.dynamic_literals, (!index) as usize)
    };
    match literals.entries().get(index) {
        Some(entry) => entry.value,
        // Static indexes are checked when operations are read and dynamic ones are ours.
        None => panic!("illegal literal index"),
    }
}

/// `beamfile_move_literals`: moves the heap of every static and dynamic literal into one
/// literal area and frees the heaps.
// Port of erts/emulator/beam/beam_file.c:2001-2038 (move_literal_entries,
// beamfile_move_literals), OTP-29.1.1.
pub fn beamfile_move_literals(beam: &mut BeamFile) -> LiteralAreaOwner {
    let (statics, dynamics) = (&mut beam.static_literals, &mut beam.dynamic_literals);
    let (static_count, dynamic_count) = (statics.count as usize, dynamics.count as usize);
    let entries = statics
        .entries
        .get_mut(static_count)
        .iter_mut()
        .chain(dynamics.entries.get_mut(dynamic_count).iter_mut());
    let mut moved: Vec<(LiteralFragments, &mut Term)> = entries
        .filter(|entry| !entry.heap_fragments.is_null())
        .map(|entry| (entry.heap_fragments, &mut entry.value))
        .collect();
    let area = arinsal_term::move_literal_entries(&mut moved);
    drop(moved);
    for entry in statics
        .entries
        .get_mut(static_count)
        .iter_mut()
        .chain(dynamics.entries.get_mut(dynamic_count).iter_mut())
    {
        entry.heap_fragments.free();
    }
    area
}
