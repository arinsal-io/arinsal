//! `beamfile_read`: reads a BEAM file into a [`BeamFile`], with the `parse_*_chunk` function of
//! each chunk and the byte reader (`BeamReader`) they share with the code reader.
//! Port of erts/emulator/beam/beam_file.c, OTP-29.1.1.

use crate::beam_op::{
    BeamCodeReader, BeamOpAllocator, ReadError, TAG_A, TAG_I, TAG_N, TAG_O, TAG_Q, TAG_U, TAG_X,
    TAG_Y,
};
use crate::erts_tables::{GENOP_CALL_2, GENOP_CALL_LAST_3};
use crate::loader_state::am;
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};
use arinsal_beam::erl_md5::ErtsMd5State;
use arinsal_beam::{
    BEAM_TYPE_ANY, BEAM_TYPES_VERSION, BEAMFILE_DEBUG_INFO_ENTRY_CALLS,
    BEAMFILE_DEBUG_INFO_ENTRY_FRAME_SIZE, BEAMFILE_DEBUG_INFO_ENTRY_VAR_MAPPINGS,
    BEAMFILE_FRAMESIZE_ENTRY, BEAMFILE_FRAMESIZE_NONE, BeamFile, BeamFileDebugItem,
    BeamFileExportEntry, BeamFileExportTable, BeamFileImportEntry, BeamFileLambdaEntry,
    BeamFileLineEntry, BeamFileLiteralTable, BeamFileRecord, BeamType, DataChunk,
    beamfile_add_literal, beamfile_free, beamfile_get_literal, make_iff_id,
};
use arinsal_external::external_dec_size::erts_decode_ext_size;
use arinsal_external::external_dec_term::erts_decode_ext;
use arinsal_term::{Atom, AtomEncoding, HeapFactory, Term, TermBuilder, global_atoms};
use std::sync::atomic::{AtomicBool, Ordering};

/// `MAX_ARG`.
const MAX_ARG: i32 = 255;

/// `_LOADER_TAG_SIZE` and the `_LOADER_TAG_XREG`/`_LOADER_TAG_YREG` of erl_term.h.
const LOADER_TAG_SIZE: u32 = 4;
const LOADER_X_REG: u64 = 0x3;
const LOADER_Y_REG: u64 = 0x7;

/// The `enum beamfile_read_result` failures.
// Port of erts/emulator/beam/beam_file.h:228-252 (beamfile_read_result), OTP-29.1.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BeamFileReadError {
    /// `BEAMFILE_READ_CORRUPT_FILE_HEADER`.
    CorruptFileHeader,
    /// `BEAMFILE_READ_MISSING_ATOM_TABLE`.
    MissingAtomTable,
    /// `BEAMFILE_READ_OBSOLETE_ATOM_TABLE`.
    ObsoleteAtomTable,
    /// `BEAMFILE_READ_CORRUPT_ATOM_TABLE`.
    CorruptAtomTable,
    /// `BEAMFILE_READ_MISSING_CODE_CHUNK`.
    MissingCodeChunk,
    /// `BEAMFILE_READ_CORRUPT_CODE_CHUNK`.
    CorruptCodeChunk,
    /// `BEAMFILE_READ_MISSING_EXPORT_TABLE`.
    MissingExportTable,
    /// `BEAMFILE_READ_CORRUPT_EXPORT_TABLE`.
    CorruptExportTable,
    /// `BEAMFILE_READ_MISSING_IMPORT_TABLE`.
    MissingImportTable,
    /// `BEAMFILE_READ_CORRUPT_IMPORT_TABLE`.
    CorruptImportTable,
    /// `BEAMFILE_READ_CORRUPT_LOCALS_TABLE`.
    CorruptLocalsTable,
    /// `BEAMFILE_READ_CORRUPT_LAMBDA_TABLE`.
    CorruptLambdaTable,
    /// `BEAMFILE_READ_CORRUPT_LINE_TABLE`.
    CorruptLineTable,
    /// `BEAMFILE_READ_CORRUPT_LITERAL_TABLE`.
    CorruptLiteralTable,
    /// `BEAMFILE_READ_CORRUPT_TYPE_TABLE`.
    CorruptTypeTable,
    /// `BEAMFILE_READ_CORRUPT_DEBUG_TABLE`.
    CorruptDebugTable,
    /// `BEAMFILE_READ_CORRUPT_RECORD_TABLE`.
    CorruptRecordTable,
}

/// `CHECK_ITEM_COUNT(Count, Minimum, ItemSize)`.
fn check_item_count(count: i32, minimum: i32, item_size: usize) -> bool {
    count >= minimum && (count as i64) < (1 << 30) / item_size as i64
}

/// `LoadAssert`.
fn load_assert(condition: bool) -> Result<(), ReadError> {
    if condition { Ok(()) } else { Err(ReadError) }
}

/// `TaggedNumber`: a tagged value of a compact-term stream. `big` is the payload (`ptr_value`
/// with `size`) of a value that does not fit a word.
pub(crate) struct Tagged<'a> {
    pub tag: u8,
    pub value: u64,
    pub big: Option<&'a [u8]>,
}

/// `BeamReader`.
#[derive(Clone, Copy)]
pub(crate) struct BeamReader<'a> {
    data: &'a [u8],
    head: usize,
}

impl<'a> BeamReader<'a> {
    /// `beamreader_init`.
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, head: 0 }
    }

    /// `beamreader_test`.
    fn test(&self, size: usize) -> bool {
        size <= self.data.len() - self.head
    }

    /// `beamreader_eof`.
    fn eof(&self) -> bool {
        self.head >= self.data.len()
    }

    /// The bytes not read yet (`reader.head` to `reader.end`).
    pub(crate) fn rest(&self) -> &'a [u8] {
        &self.data[self.head..]
    }

    /// `beamreader_read_u8`.
    #[inline(always)]
    pub(crate) fn read_u8(&mut self) -> Result<u8, ReadError> {
        let byte = *self.data.get(self.head).ok_or(ReadError)?;
        self.head += 1;
        Ok(byte)
    }

    /// `beamreader_read_bytes`.
    #[inline(always)]
    pub(crate) fn read_bytes(&mut self, count: usize) -> Result<&'a [u8], ReadError> {
        if !self.test(count) {
            return Err(ReadError);
        }
        let bytes = &self.data[self.head..self.head + count];
        self.head += count;
        Ok(bytes)
    }

    /// `beamreader_read_i16`.
    fn read_i16(&mut self) -> Result<i16, ReadError> {
        Ok(i16::from_be_bytes(
            self.read_bytes(2)?.try_into().expect("two bytes"),
        ))
    }

    /// `beamreader_read_i32`.
    fn read_i32(&mut self) -> Result<i32, ReadError> {
        Ok(i32::from_be_bytes(
            self.read_bytes(4)?.try_into().expect("four bytes"),
        ))
    }

    /// `beamreader_read_tagged`: the one- and two-byte forms inline, the sized form cold.
    // Port of erts/emulator/beam/beam_file.c:167-240 (beamreader_read_tagged), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn read_tagged(&mut self) -> Result<Tagged<'a>, ReadError> {
        let len_code = self.read_u8()?;
        let tag = len_code & 0x07;
        if len_code & 0x08 == 0 {
            return Ok(Tagged {
                tag,
                value: u64::from(len_code >> 4),
                big: None,
            });
        }
        if len_code & 0x10 == 0 {
            let extra = self.read_u8()?;
            return Ok(Tagged {
                tag,
                value: (u64::from(len_code >> 5) << 8) | u64::from(extra),
                big: None,
            });
        }
        self.read_tagged_long(len_code, tag)
    }

    #[cold]
    #[inline(never)]
    fn read_tagged_long(&mut self, len_code: u8, mut tag: u8) -> Result<Tagged<'a>, ReadError> {
        let len_code = len_code >> 5;
        let count = if len_code < 7 {
            usize::from(len_code) + 2
        } else {
            let prefix = self.read_tagged()?;
            if prefix.tag != TAG_U || prefix.big.is_some() {
                return Err(ReadError);
            }
            // LoadAssert(unpacked_size < (ERTS_SINT32_MAX - size_base))
            if prefix.value >= (i32::MAX as u64) - 9 {
                return Err(ReadError);
            }
            prefix.value as usize + 9
        };
        let data = self.read_bytes(count)?;
        // Try to unpack the value into a word if possible.
        if count <= 8 {
            let word = data
                .iter()
                .fold(0u64, |word, byte| (word << 8) | u64::from(*byte));
            if tag == TAG_I {
                let shift = 8 * (8 - count as u32);
                let extended = ((word << shift) as i64) >> shift;
                if (arinsal_term::MIN_SMALL..=arinsal_term::MAX_SMALL).contains(&extended) {
                    return Ok(Tagged {
                        tag,
                        value: extended as u64,
                        big: None,
                    });
                }
            } else if (word as i64) >= 0 {
                return Ok(Tagged {
                    tag,
                    value: word,
                    big: None,
                });
            }
        }
        // Integers (TAG_i) are the only values allowed to be negative or larger than a word.
        // Indicate overflow by changing the tag to TAG_o.
        if tag != TAG_I {
            tag = TAG_O;
        }
        Ok(Tagged {
            tag,
            value: 0,
            big: Some(data),
        })
    }
}

/// `erts_jit_asm_dump`: `+JDdump`, the assembler listing of every loaded module. Set once by
/// `erl_init` and by `erts_debug:set_internal_state(jit_asm_dump, Bool)`; `beamfile_read`
/// reads the locals for the listing only while it is set. erts defines it in erl_init.c; it
/// lives here, in the lowest crate that reads it.
// Port of erts/emulator/beam/erl_init.c:150 (erts_jit_asm_dump), OTP-29.1.1.
pub static ERTS_JIT_ASM_DUMP: AtomicBool = AtomicBool::new(false);

/// `erts_no_line_info`: `-L`, load no line information. Set once by `erl_start` before any
/// module loads; `parse_line_chunk` reads it. erts defines it in erl_init.c; it lives here, in
/// the crate that reads it.
// Port of erts/emulator/beam/erl_init.c:146 (erts_no_line_info), OTP-29.1.1.
pub static ERTS_NO_LINE_INFO: AtomicBool = AtomicBool::new(false);

/// An `IFF_Chunk`: the chunk's bytes, empty for a missing chunk (`size == 0`).
type IffChunk<'a> = &'a [u8];

// Port of erts/emulator/beam/beam_file.c:242-300 (parse_atom_chunk), OTP-29.1.1.
fn parse_atom_chunk(beam: &mut BeamFile, chunk: IffChunk<'_>) -> Result<(), ReadError> {
    debug_assert!(beam.atoms.is_null());
    let mut reader = BeamReader::new(chunk);
    let mut count = reader.read_i32()?;
    let long_counts = count < 0;
    if long_counts {
        count = count.wrapping_neg();
    }
    load_assert(check_item_count(count, 1, size_of::<Term>()))?;
    // Reserve a slot for the empty list, which is encoded as atom 0. It is always converted to
    // TAG_n on loading, so its slot is THE_NON_VALUE to catch tag errors.
    let count = count + 1;
    let mut names = Vec::with_capacity(count as usize - 1);
    for _ in 1..count {
        let length = if long_counts {
            let len = reader.read_tagged()?;
            load_assert(len.big.is_none())?;
            len.value as usize
        } else {
            usize::from(reader.read_u8()?)
        };
        let string = reader.read_bytes(length)?;
        names.push(std::str::from_utf8(string).map_err(|_| ReadError)?);
    }
    // erts_atom_put(string, length, ERTS_ATOM_ENC_UTF8, 1) of each name, under one lock.
    let atoms = match global_atoms().intern_all(names.iter().copied()) {
        Ok(atoms) => atoms,
        Err(_) => {
            let mut atoms = Vec::with_capacity(names.len());
            for name in &names {
                atoms.push(
                    global_atoms()
                        .put(name.as_bytes(), AtomEncoding::Utf8, true)
                        .map_err(|_| ReadError)?,
                );
            }
            atoms
        }
    };
    beam.atoms.alloc(count as usize, Term::NON_VALUE);
    for (slot, atom) in beam.atoms.entries_mut()[1..].iter_mut().zip(atoms) {
        *slot = Term::atom(atom);
    }
    beam.module = beam.atoms.entries()[1];
    Ok(())
}

// Port of erts/emulator/beam/beam_file.c:302-343 (parse_import_chunk), OTP-29.1.1.
fn parse_import_chunk(beam: &mut BeamFile, chunk: IffChunk<'_>) -> Result<(), ReadError> {
    debug_assert!(beam.imports.is_null());
    let mut reader = BeamReader::new(chunk);
    let count = reader.read_i32()?;
    load_assert(check_item_count(count, 0, size_of::<BeamFileImportEntry>()))?;
    let empty = BeamFileImportEntry {
        module: Term::NON_VALUE,
        function: Term::NON_VALUE,
        arity: 0,
    };
    beam.imports.alloc(count as usize, empty);
    let atoms = beam.atoms.entries();
    for entry in beam.imports.entries_mut() {
        let module_atom_index = reader.read_i32()?;
        let function_atom_index = reader.read_i32()?;
        let arity = reader.read_i32()?;
        load_assert(module_atom_index >= 0 && function_atom_index >= 0)?;
        load_assert((module_atom_index as usize) < atoms.len())?;
        load_assert((function_atom_index as usize) < atoms.len())?;
        load_assert((0..=MAX_ARG).contains(&arity))?;
        *entry = BeamFileImportEntry {
            module: atoms[module_atom_index as usize],
            function: atoms[function_atom_index as usize],
            arity,
        };
    }
    Ok(())
}

// Port of erts/emulator/beam/beam_file.c:345-382 (parse_export_table), OTP-29.1.1.
fn parse_export_table(
    atoms: &[Term],
    dest: &mut BeamFileExportTable,
    chunk: IffChunk<'_>,
) -> Result<(), ReadError> {
    debug_assert!(dest.is_null());
    let mut reader = BeamReader::new(chunk);
    let count = reader.read_i32()?;
    load_assert(check_item_count(count, 0, size_of::<BeamFileExportEntry>()))?;
    let empty = BeamFileExportEntry {
        function: Term::NON_VALUE,
        arity: 0,
        label: 0,
    };
    dest.alloc(count as usize, empty);
    for entry in dest.entries_mut() {
        let atom_index = reader.read_i32()?;
        let arity = reader.read_i32()?;
        let label = reader.read_i32()?;
        load_assert(atom_index >= 0 && (atom_index as usize) < atoms.len())?;
        load_assert((0..=MAX_ARG).contains(&arity))?;
        load_assert(label >= 0)?;
        *entry = BeamFileExportEntry {
            function: atoms[atom_index as usize],
            arity,
            label,
        };
    }
    Ok(())
}

// Port of erts/emulator/beam/beam_file.c:384-387 (parse_export_chunk), OTP-29.1.1.
fn parse_export_chunk(beam: &mut BeamFile, chunk: IffChunk<'_>) -> Result<(), ReadError> {
    let BeamFile { atoms, exports, .. } = beam;
    parse_export_table(atoms.entries(), exports, chunk)
}

// Port of erts/emulator/beam/beam_file.c:389-392 (parse_locals_chunk), OTP-29.1.1.
fn parse_locals_chunk(beam: &mut BeamFile, chunk: IffChunk<'_>) -> Result<(), ReadError> {
    let BeamFile { atoms, locals, .. } = beam;
    parse_export_table(atoms.entries(), locals, chunk)
}

// Port of erts/emulator/beam/beam_file.c:394-441 (parse_lambda_chunk), OTP-29.1.1.
fn parse_lambda_chunk(beam: &mut BeamFile, chunk: IffChunk<'_>) -> Result<(), ReadError> {
    let label_count = beam.code.label_count;
    debug_assert!(beam.lambdas.is_null());
    let mut reader = BeamReader::new(chunk);
    let count = reader.read_i32()?;
    load_assert(check_item_count(count, 0, size_of::<BeamFileLambdaEntry>()))?;
    let empty = BeamFileLambdaEntry {
        index: 0,
        old_uniq: 0,
        function: Term::NON_VALUE,
        num_free: 0,
        arity: 0,
        label: 0,
    };
    beam.lambdas.alloc(count as usize, empty);
    let atoms = beam.atoms.entries();
    for entry in beam.lambdas.entries_mut() {
        let atom_index = reader.read_i32()?;
        let arity = reader.read_i32()?;
        let label = reader.read_i32()?;
        let fun_index = reader.read_i32()?;
        let num_free = reader.read_i32()?;
        let old_uniq = reader.read_i32()?;
        load_assert(atom_index >= 0 && (atom_index as usize) < atoms.len())?;
        load_assert(label > 0 && label < label_count)?;
        *entry = BeamFileLambdaEntry {
            index: fun_index,
            old_uniq,
            function: atoms[atom_index as usize],
            num_free,
            arity,
            label,
        };
    }
    Ok(())
}

/// `MAX_ATOM_CHARACTERS`.
const MAX_ATOM_CHARACTERS: usize = 255;

// Port of erts/emulator/beam/beam_file.c:443-605 (parse_line_chunk), OTP-29.1.1.
fn parse_line_chunk(beam: &mut BeamFile, chunk: IffChunk<'_>) -> Result<(), ReadError> {
    debug_assert!(!beam.lines.is_present());
    if ERTS_NO_LINE_INFO.load(Ordering::Relaxed) {
        return Ok(());
    }
    let mut reader = BeamReader::new(chunk);
    let version = reader.read_i32()?;
    if version != 0 {
        return Ok(());
    }
    let flags = reader.read_i32()?;
    let instr_count = reader.read_i32()?;
    let item_count = reader.read_i32()?;
    let name_count = reader.read_i32()?;
    load_assert(check_item_count(
        item_count,
        0,
        size_of::<BeamFileLineEntry>(),
    ))?;
    load_assert(check_item_count(name_count, 0, size_of::<i64>()))?;
    // Include the implicit "module name with .erl suffix" entry.
    let name_count = name_count + 1;
    let lines = &mut beam.lines;
    lines.flags = flags;
    // Reserve space for the "undefined location" entry.
    let item_count = item_count + 1;
    lines.instruction_count = instr_count;
    // The zeroth entry is always present and holds the "undefined location".
    lines.alloc(item_count as usize, name_count as usize);
    // The 32-bit representation is needed when there are names other than the implicit
    // "module_name.erl", as LOC_FILE does not fit in 16 bits.
    lines.location_size = if name_count > 1 { 4 } else { 2 };
    let mut name_index = 0;
    let mut i = 1;
    while i < item_count {
        let val = reader.read_tagged()?;
        match val.tag {
            TAG_A => {
                name_index = val.value as i64;
                // The name table is off by one as 0 refers to the module.
                load_assert(name_index <= i64::from(name_count))?;
            }
            TAG_I => {
                // Line numbers must fit into a positive word.
                load_assert(val.big.is_none() && (val.value as i64) >= 0)?;
                if val.value > 0xFFFF {
                    lines.location_size = 4;
                }
                lines.items_mut()[i as usize] = BeamFileLineEntry {
                    location: val.value as i32,
                    name_index: name_index as i32,
                };
                i += 1;
            }
            _ => return Err(ReadError),
        }
    }
    // The implicit "module_name.erl" entry, followed by the rest of the name table.
    let module = beam.module_atom();
    let mut default_name_buf = [std::mem::MaybeUninit::<u64>::uninit(); MAX_ATOM_CHARACTERS * 2];
    let mut name_heap = HeapFactory::tmp_init(
        default_name_buf.as_mut_ptr().cast(),
        default_name_buf.len(),
        ErtsAlcType::LOADER_TMP,
    );
    let name = TermBuilder::new(&mut name_heap).string_to_list_with_tail(
        global_atoms().text(module),
        arinsal_term::global_erl_file_suffix(),
    );
    let default = beamfile_add_literal(beam, name, true);
    drop(name_heap);
    beam.lines.names_mut()[0] = default;
    for i in 1..name_count as usize {
        let name_length = reader.read_i16()?;
        load_assert(name_length >= 0)?;
        let name_data = reader.read_bytes(name_length as usize)?;
        let index = if name_length > 0 {
            let text = std::str::from_utf8(name_data).map_err(|_| ReadError)?;
            let num_chars = text.chars().count();
            // `erts_alloc(ERTS_ALC_T_LOADER_TMP, num_chars * 2)` when the name does not fit
            // `default_name_buf`; freed as `name_buf` drops, after the factory.
            let mut name_buf = None;
            let (hp, size) = if num_chars < MAX_ATOM_CHARACTERS {
                (default_name_buf.as_mut_ptr().cast(), default_name_buf.len())
            } else {
                let block = name_buf
                    .insert(AllocBlock::new(ErtsAlcType::LOADER_TMP, num_chars * 2))
                    .as_mut_ptr();
                (block, num_chars * 2)
            };
            let mut name_heap = HeapFactory::tmp_init(hp, size, ErtsAlcType::LOADER_TMP);
            let name = TermBuilder::new(&mut name_heap).string_to_list(text);
            beamfile_add_literal(beam, name, true)
        } else {
            // Empty file names are faked with the module's own name, as NIL is not a valid
            // literal.
            default
        };
        beam.lines.names_mut()[i] = index;
    }
    Ok(())
}

/// The "any type" entry of a type table.
const ANY_TYPE: BeamType = BeamType {
    type_union: BEAM_TYPE_ANY,
    metadata_flags: 0,
    min: arinsal_term::MAX_SMALL + 1,
    max: arinsal_term::MIN_SMALL - 1,
    size_unit: 1,
};

/// A dummy table with a single "any type" entry, for a module without a usable type chunk.
// Port of erts/emulator/beam/beam_file.c:607-623 (init_fallback_type_table), OTP-29.1.1.
fn init_fallback_type_table(beam: &mut BeamFile) {
    debug_assert!(beam.types.is_null());
    beam.types.alloc(1, ANY_TYPE);
    beam.types.fallback = 1;
}

// Port of erts/emulator/beam/beam_file.c:625-694 (parse_type_chunk_data), OTP-29.1.1.
fn parse_type_chunk_data(
    beam: &mut BeamFile,
    reader: &mut BeamReader<'_>,
    version: i32,
) -> Result<(), ReadError> {
    debug_assert!(beam.types.is_null());
    let count = reader.read_i32()?;
    load_assert(check_item_count(count, 0, size_of::<BeamType>()))?;
    load_assert(count >= 1)?;
    let types = &mut beam.types;
    types.alloc(count as usize, BeamType::ZERO);
    types.fallback = 0;
    for entry in types.entries_mut() {
        let type_data = reader.read_bytes(2)?;
        let type_bits = if version == BEAM_TYPES_VERSION {
            [type_data[0], type_data[1]]
        } else {
            // OTP 27 and 28: the meta bits have been shifted up one position to fit the
            // native record type (0mmmtttt_tttttttt -> mmm0tttt_tttttttt).
            let extra_bits = (type_data[0] << 1) & 0xE0;
            let mut upper_type_bits = type_data[0] & 0x0F;
            if upper_type_bits == 0x0F {
                // Force to ANY.
                upper_type_bits = 0x1F;
            }
            [upper_type_bits | extra_bits, type_data[1]]
        };
        let extra = BeamType::decode_type(type_bits, entry).ok_or(ReadError)?;
        let extra_data = reader.read_bytes(extra)?;
        BeamType::decode_extra(extra_data, entry);
    }
    // The first entry MUST be the "any type".
    let first = types.entries()[0];
    load_assert(first.type_union == BEAM_TYPE_ANY)?;
    load_assert(first.min > first.max)?;
    Ok(())
}

// Port of erts/emulator/beam/beam_file.c:696-711 (parse_type_chunk), OTP-29.1.1.
fn parse_type_chunk(beam: &mut BeamFile, chunk: IffChunk<'_>) -> Result<(), ReadError> {
    let mut reader = BeamReader::new(chunk);
    let version = reader.read_i32()?;
    if version == BEAM_TYPES_VERSION || version == 3 {
        parse_type_chunk_data(beam, &mut reader, version)
    } else {
        // Incompatible type format.
        init_fallback_type_table(beam);
        Ok(())
    }
}

/// Whether the static literal `index` is a binary (a bitstring without tail bits).
fn is_binary_literal(literals: &BeamFileLiteralTable, index: u64) -> bool {
    literals
        .entries()
        .get(index as usize)
        .and_then(|entry| arinsal_term::erl_bits::bitstring_bit_len(entry.value))
        .is_some_and(|bits| bits % 8 == 0)
}

// Port of erts/emulator/beam/beam_file.c:721-747 (parse_debug_chunk_frame_size), OTP-29.1.1.
fn parse_debug_chunk_frame_size(
    arg: crate::BeamOpArg,
    item: &mut BeamFileDebugItem,
) -> Result<(), ReadError> {
    item.frame_size = match arg.ty {
        TAG_N => BEAMFILE_FRAMESIZE_NONE,
        TAG_A if arg.val == am("entry") => BEAMFILE_FRAMESIZE_ENTRY,
        TAG_U if arg.val <= i32::MAX as u64 => arg.val as i32,
        _ => return Err(ReadError),
    };
    Ok(())
}

/// `make_small(val)`.
fn small(val: u64) -> Result<u64, ReadError> {
    Term::small(val as i64).map(Term::word).ok_or(ReadError)
}

/// The term of an atom operand (`TAG_a`, whose value is a global atom index here).
fn atom_term(val: u64) -> Term {
    Term::atom(Atom(val as u32))
}

// Port of erts/emulator/beam/beam_file.c:749-816 (parse_debug_chunk_var_mappings), OTP-29.1.1.
fn parse_debug_chunk_var_mappings(
    args: &[crate::BeamOpArg],
    terms: &mut [u64],
    is_literal: &mut [u8],
    literals: &BeamFileLiteralTable,
) -> Result<i32, ReadError> {
    load_assert(args.len().is_multiple_of(2))?;
    for ((pair, tp), lp) in args
        .as_chunks::<2>()
        .0
        .iter()
        .zip(terms.as_chunks_mut::<2>().0)
        .zip(is_literal.as_chunks_mut::<2>().0)
    {
        match pair[0].ty {
            TAG_I => {
                tp[0] = small(pair[0].val)?;
                lp[0] = 0;
            }
            TAG_Q => {
                load_assert(is_binary_literal(literals, pair[0].val))?;
                tp[0] = pair[0].val;
                lp[0] = 1;
            }
            _ => return Err(ReadError),
        }
        lp[1] = 0;
        tp[1] = match pair[1].ty {
            TAG_I => small(pair[1].val)?,
            TAG_A => atom_term(pair[1].val).word(),
            TAG_N => Term::NIL.word(),
            TAG_X => (pair[1].val << LOADER_TAG_SIZE) | LOADER_X_REG,
            TAG_Y => (pair[1].val << LOADER_TAG_SIZE) | LOADER_Y_REG,
            TAG_Q => {
                lp[1] = 1;
                pair[1].val
            }
            _ => return Err(ReadError),
        };
    }
    Ok((args.len() / 2) as i32)
}

// Port of erts/emulator/beam/beam_file.c:818-885 (parse_debug_chunk_calls), OTP-29.1.1.
fn parse_debug_chunk_calls(
    args: &[crate::BeamOpArg],
    terms: &mut [u64],
    is_literal: &mut [u8],
    literals: &BeamFileLiteralTable,
) -> Result<(), ReadError> {
    let mut expected = 0u32;
    for ((arg, tp), lp) in args.iter().zip(terms.iter_mut()).zip(is_literal.iter_mut()) {
        match arg.ty {
            TAG_U => {
                load_assert(expected == 0)?;
                let mut arity = arg.val as i64;
                if arity > i64::from(MAX_ARG) {
                    arity -= i64::from(MAX_ARG) + 1;
                    expected = 1;
                } else {
                    expected = 2;
                }
                load_assert((0..=i64::from(MAX_ARG)).contains(&arity))?;
                *tp = small(arg.val)?;
                *lp = 0;
            }
            TAG_A => {
                load_assert(expected != 0)?;
                *tp = atom_term(arg.val).word();
                *lp = 0;
                expected -= 1;
            }
            TAG_Q => {
                load_assert(is_binary_literal(literals, arg.val))?;
                *tp = arg.val;
                *lp = 1;
                // With nothing expected, this is a call to a variable.
                expected = expected.saturating_sub(1);
            }
            _ => return Err(ReadError),
        }
    }
    load_assert(expected == 0)
}

// Port of erts/emulator/beam/beam_file.c:887-1041 (parse_debug_chunk_data), OTP-29.1.1.
fn parse_debug_chunk_data(
    beam: &mut BeamFile,
    reader: &mut BeamReader<'_>,
) -> Result<(), ReadError> {
    let count = reader.read_i32()?;
    let total_num_terms = reader.read_i32()?;
    let mut op_allocator = BeamOpAllocator::default();
    let mut op_reader = BeamCodeReader::new(reader.rest(), beam);
    load_assert(count >= 0 && total_num_terms >= 0)?;
    beam.debug.alloc(count as usize, total_num_terms as usize);
    let result = parse_debug_items(beam, &mut op_reader, &mut op_allocator);
    if result.is_err() {
        beam.debug.free();
    }
    result
}

/// The loop of `parse_debug_chunk_data` over the `call` operations of the chunk.
fn parse_debug_items(
    beam: &mut BeamFile,
    op_reader: &mut BeamCodeReader<'_>,
    op_allocator: &mut BeamOpAllocator,
) -> Result<(), ReadError> {
    let mut count = beam.debug.item_count() as i32;
    let mut total_num_terms = beam.debug.term_count() as i32;
    let mut tp = 0usize;
    let mut i: Option<usize> = None;
    let mut last_entry = u64::MAX;
    while count > 0 || total_num_terms > 0 {
        let op = op_reader.next(beam, op_allocator)?;
        let operation = op_allocator.op(op);
        let is_call = operation.op == GENOP_CALL_2;
        let args = operation.args().to_vec();
        op_allocator.free_op(op);
        load_assert(is_call)?;
        let arg = args[0];
        load_assert(arg.ty == TAG_U && arg.val <= i32::MAX as u64)?;
        let entry_type = arg.val;
        let BeamFile {
            debug,
            static_literals,
            ..
        } = beam;
        if entry_type == BEAMFILE_DEBUG_INFO_ENTRY_FRAME_SIZE {
            // The frame-size entry is mandatory and delimits items.
            load_assert(count != 0)?;
            let index = i.map_or(0, |i| i + 1);
            i = Some(index);
            count -= 1;
            last_entry = entry_type;
            let first = debug.term_ptr(tp);
            let item = &mut debug.items_mut()[index];
            *item = BeamFileDebugItem::new(first);
            parse_debug_chunk_frame_size(args[1], item)?;
        } else {
            load_assert(last_entry == u64::MAX || entry_type >= last_entry)?;
            let index = i.ok_or(ReadError)?;
            last_entry = entry_type;
            // Get and check the number of extra arguments.
            load_assert(args[1].ty == TAG_U)?;
            let extra_args = args[1].val as usize;
            load_assert(extra_args as i64 <= i64::from(total_num_terms))?;
            total_num_terms -= extra_args as i32;
            let extra = &args[2..2 + extra_args];
            let (terms, literal) = debug.terms_mut(tp, extra_args);
            match entry_type {
                BEAMFILE_DEBUG_INFO_ENTRY_VAR_MAPPINGS => {
                    let num_vars =
                        parse_debug_chunk_var_mappings(extra, terms, literal, static_literals)?;
                    debug.items_mut()[index].num_vars = num_vars;
                    tp += extra_args;
                }
                BEAMFILE_DEBUG_INFO_ENTRY_CALLS => {
                    parse_debug_chunk_calls(extra, terms, literal, static_literals)?;
                    debug.items_mut()[index].num_calls_terms = extra_args as i32;
                    tp += extra_args;
                }
                // Unknown entry type, ignore.
                _ => debug.forget_terms(extra_args),
            }
        }
    }
    Ok(())
}

// Port of erts/emulator/beam/beam_file.c:1043-1057 (parse_debug_chunk), OTP-29.1.1.
fn parse_debug_chunk(beam: &mut BeamFile, chunk: IffChunk<'_>) -> Result<(), ReadError> {
    let mut reader = BeamReader::new(chunk);
    let version = reader.read_i32()?;
    if version == 1 {
        parse_debug_chunk_data(beam, &mut reader)
    } else {
        // Silently ignore a chunk of the wrong version.
        Ok(())
    }
}

// Port of erts/emulator/beam/beam_file.c:1077-1333 (parse_record_chunk_data), OTP-29.1.1.
fn parse_record_chunk_data(
    beam: &mut BeamFile,
    reader: &mut BeamReader<'_>,
) -> Result<(), ReadError> {
    let record_count = reader.read_i32()?;
    let total_field_count = reader.read_i32()?;
    let mut op_allocator = BeamOpAllocator::default();
    let mut op_reader = BeamCodeReader::new(reader.rest(), beam);
    load_assert(record_count >= 0)?;
    let empty = BeamFileRecord {
        name: Term::NON_VALUE,
        def_literal: 0,
        num_fields: 0,
    };
    beam.record.alloc(record_count as usize, empty);
    beam.record.total_field_count = total_field_count.wrapping_mul(2);
    let module = beam.module_atom();
    let result = (|| {
        for i in 0..record_count as usize {
            let op = op_reader.next(beam, &mut op_allocator)?;
            let operation = op_allocator.op(op);
            load_assert(operation.op == GENOP_CALL_LAST_3)?;
            let args = operation.args().to_vec();
            op_allocator.free_op(op);
            // Process name.
            load_assert(args[0].ty == TAG_A)?;
            let name = Atom(args[0].val as u32);
            // Process exported flag.
            load_assert(args[1].ty == TAG_A)?;
            let is_exported = match args[1].val {
                val if val == am("true") => true,
                val if val == am("false") => false,
                _ => return Err(ReadError),
            };
            // Get and check the number of extra arguments.
            load_assert(args[2].ty == TAG_U)?;
            let extra_args = args[2].val as usize;
            load_assert(extra_args.is_multiple_of(2))?;
            let num_fields = extra_args / 2;
            // Collect the field names and default values.
            let mut fields = Vec::with_capacity(num_fields);
            for pair in args[3..3 + extra_args].as_chunks::<2>().0 {
                load_assert(pair[0].ty == TAG_A)?;
                let key = Atom(pair[0].val as u32);
                let value = match pair[1].ty {
                    TAG_U => None,
                    TAG_A => Some(atom_term(pair[1].val)),
                    TAG_N => Some(Term::NIL),
                    TAG_I => Some(Term::small(pair[1].val as i64).ok_or(ReadError)?),
                    TAG_Q => Some(beamfile_get_literal(beam, pair[1].val as i64)),
                    _ => return Err(ReadError),
                };
                fields.push((key, value));
            }
            // The definition with its hash, the sorted fields and the field order, saved as
            // the literal [Definition | Values], built in one `erts_alloc(TMP)` block of
            // `tmp_size`.
            let tmp_size = arinsal_term::native_record_literal_words(num_fields);
            let mut tmp_buf = AllocBlock::new(ErtsAlcType::TMP, tmp_size);
            let mut temporary =
                HeapFactory::tmp_init(tmp_buf.as_mut_ptr(), tmp_size, ErtsAlcType::TMP);
            let def = TermBuilder::new(&mut temporary)
                .native_record_literal(module, name, is_exported, &fields)
                .map_err(|_| ReadError)?;
            let def_literal = beamfile_add_literal(beam, def, false);
            beam.record.entries_mut()[i] = BeamFileRecord {
                name: Term::atom(name),
                def_literal,
                num_fields: num_fields as i32,
            };
        }
        Ok(())
    })();
    if result.is_err() {
        beam.record.free();
    }
    result
}

// Port of erts/emulator/beam/beam_file.c:1335-1348 (parse_record_chunk), OTP-29.1.1.
fn parse_record_chunk(beam: &mut BeamFile, chunk: IffChunk<'_>) -> Result<(), ReadError> {
    let mut reader = BeamReader::new(chunk);
    let version = reader.read_i32()?;
    load_assert(version == 0)?;
    parse_record_chunk_data(beam, &mut reader)
}

// Port of erts/emulator/beam/beam_file.c:1373-1469 (parse_decompressed_literals), OTP-29.1.1.
fn parse_decompressed_literals(beam: &mut BeamFile, data: &[u8]) -> Result<(), ReadError> {
    debug_assert!(beam.static_literals.is_null());
    let mut reader = BeamReader::new(data);
    let count = reader.read_i32()?;
    load_assert(check_item_count(count, 0, 16))?;
    if count == 0 {
        // Empty chunk; nothing to do.
        return Ok(());
    }
    // The entries are cleared so the destructor does not crash on an error below.
    beam.alloc_static_literals(count as usize);
    for i in 0..count as usize {
        let ext_size = reader.read_i32()?;
        load_assert(ext_size >= 0)?;
        let ext_data = reader.read_bytes(ext_size as usize)?;
        let (term_size, body) = erts_decode_ext_size(ext_data).ok_or(ReadError)?;
        if term_size > 0 {
            let mut factory = arinsal_term::HeapFactory::literal_fragment_init(term_size);
            let decoded = erts_decode_ext(&mut factory, body, 0);
            let mut fragments = factory.close_literal_fragments();
            let Some((value, _)) = decoded else {
                fragments.free();
                return Err(ReadError);
            };
            beam.set_static_literal(i, fragments, value);
        } else {
            // erts_decode_ext may return global literals (export funs, the empty tuple), which
            // belong to everyone and are not copied into a fragment.
            let mut factory = arinsal_term::HeapFactory::dummy_init();
            let (value, _) = erts_decode_ext(&mut factory, body, 0).ok_or(ReadError)?;
            beam.set_static_literal(i, arinsal_term::LiteralFragments::NULL, value);
        }
    }
    Ok(())
}

// Port of erts/emulator/beam/beam_file.c:1471-1509 (parse_literal_chunk), OTP-29.1.1.
fn parse_literal_chunk(beam: &mut BeamFile, chunk: IffChunk<'_>) -> Result<(), ReadError> {
    let mut reader = BeamReader::new(chunk);
    let uncompressed_size = reader.read_i32()?;
    if uncompressed_size == 0 {
        // Erlang/OTP 28 and later: the literal table is not compressed.
        parse_decompressed_literals(beam, reader.rest())
    } else {
        load_assert(uncompressed_size > 0)?;
        let mut uncompressed = Vec::with_capacity(uncompressed_size as usize);
        let mut inflate = flate2::Decompress::new(true);
        match inflate.decompress_vec(
            reader.rest(),
            &mut uncompressed,
            flate2::FlushDecompress::Finish,
        ) {
            Ok(flate2::Status::StreamEnd) => parse_decompressed_literals(beam, &uncompressed),
            _ => Err(ReadError),
        }
    }
}

// Port of erts/emulator/beam/beam_file.c:1511-1534 (parse_code_chunk), OTP-29.1.1.
fn parse_code_chunk(beam: &mut BeamFile, chunk: IffChunk<'_>) -> Result<(), ReadError> {
    let mut reader = BeamReader::new(chunk);
    let head_size = reader.read_i32()?;
    load_assert(head_size >= 0 && reader.test(head_size as usize))?;
    // Everything after the code header is code.
    let header = reader.rest();
    let code = &header[head_size as usize..];
    beam.code.data = code.as_ptr();
    beam.code.size = code.len() as i32;
    let mut reader = BeamReader::new(&header[..head_size as usize]);
    let version = reader.read_i32()?;
    load_assert(version as u32 == arinsal_spec::BEAM_FORMAT_NUMBER)?;
    beam.code.max_opcode = reader.read_i32()?;
    beam.code.label_count = reader.read_i32()?;
    beam.code.function_count = reader.read_i32()?;
    Ok(())
}

/// The chunks of `beamfile_read`'s `chunk_iffs`, in that order.
const CHUNK_IFFS: [&[u8; 4]; 16] = [
    b"AtU8", b"Code", b"StrT", b"ImpT", b"ExpT", b"FunT", b"LitT", b"Attr", b"CInf", b"Line",
    b"LocT", b"Atom", b"Type", b"Meta", b"DbgB", b"Recs",
];
/// `chunk_iffs` as IFF ids.
const CHUNK_IDS: [u32; CHUNK_IFFS.len()] = {
    let mut ids = [0; CHUNK_IFFS.len()];
    let mut i = 0;
    while i < ids.len() {
        ids[i] = make_iff_id(CHUNK_IFFS[i]);
        i += 1;
    }
    ids
};
const UTF8_ATOM_CHUNK: usize = 0;
const CODE_CHUNK: usize = 1;
const STR_CHUNK: usize = 2;
const IMP_CHUNK: usize = 3;
const EXP_CHUNK: usize = 4;
const LAMBDA_CHUNK: usize = 5;
const LITERAL_CHUNK: usize = 6;
const ATTR_CHUNK: usize = 7;
const COMPILE_CHUNK: usize = 8;
const LINE_CHUNK: usize = 9;
const LOC_CHUNK: usize = 10;
const OBSOLETE_ATOM_CHUNK: usize = 11;
const TYPE_CHUNK: usize = 12;
const META_CHUNK: usize = 13;
const DEBUG_CHUNK: usize = 14;
const RECORD_CHUNK: usize = 15;

/// `read_beam_chunks(file, count, ids, chunks)`: `chunks[i]` is the chunk `ids[i]` of the form
/// `file`, empty when it is missing.
// Port of erts/emulator/beam/beam_file.c:1536-1585 (read_beam_chunks), OTP-29.1.1.
fn read_beam_chunks<'a>(
    file: &IffFile<'a>,
    ids: &[u32],
    chunks: &mut [IffChunk<'a>],
) -> Result<(), ReadError> {
    chunks.fill(&[]);
    let mut reader = BeamReader::new(file.data);
    let beam_id = reader.read_i32()?;
    if beam_id as u32 != make_iff_id(b"BEAM") {
        return Err(ReadError);
    }
    while !reader.eof() {
        let chunk_id = reader.read_i32()? as u32;
        let chunk_size = reader.read_i32()?;
        load_assert(chunk_size >= 0)?;
        // Chunk storage is aligned to the next 32-bit boundary, so a few extra bytes are
        // skipped (but not read) when the chunk comes up short.
        let storage_size = (chunk_size as usize + 3) & !3;
        load_assert(reader.test(storage_size))?;
        let chunk_data = reader.read_bytes(chunk_size as usize)?;
        reader.head += storage_size - chunk_size as usize;
        if let Some(i) = ids.iter().position(|&id| id == chunk_id) {
            chunks[i] = chunk_data;
        }
    }
    Ok(())
}

/// `IFF_File`: the form of an IFF file.
// Port of erts/emulator/beam/beam_file.h (IFF_File), OTP-29.1.1.
#[derive(Clone, Copy, Debug)]
pub struct IffFile<'a> {
    /// `form_id`.
    pub form_id: i32,
    /// `data` and `size`: the form's bytes.
    pub data: &'a [u8],
}

/// `iff_init(data, size, &iff)`: the form of the IFF file `data`, `None` (0) when `data` is
/// not one.
// Port of erts/emulator/beam/beam_file.c:2040-2058 (iff_init), OTP-29.1.1.
pub fn iff_init(data: &[u8]) -> Option<IffFile<'_>> {
    let mut reader = BeamReader::new(data);
    let form_id = reader.read_i32().ok()?;
    (form_id as u32 == make_iff_id(b"FOR1")).then_some(())?;
    let form_size = reader.read_i32().ok()?;
    (form_size >= 0).then_some(())?;
    let real_data = reader.read_bytes(form_size as usize).ok()?;
    Some(IffFile {
        form_id,
        data: real_data,
    })
}

/// `iff_read_chunk(&iff, id, &chunk)`: the chunk `id` of `iff`, empty when it is missing;
/// `None` (0) when the form is not a BEAM file.
// Port of erts/emulator/beam/beam_file.c:2060-2063 (iff_read_chunk), OTP-29.1.1.
pub fn iff_read_chunk<'a>(iff: &IffFile<'a>, id: u32) -> Option<&'a [u8]> {
    let mut chunk = [&[][..]];
    read_beam_chunks(iff, &[id], &mut chunk).ok()?;
    Some(chunk[0])
}

/// `beamfile_read`: reads the BEAM file `data` into `beam`. The code and the data-only chunks
/// stay in `data` ([`DataChunk::slice`] reads them from it). On failure `beam` is freed.
// Port of erts/emulator/beam/beam_file.c:1587-1838 (beamfile_read), OTP-29.1.1.
pub fn beamfile_read<'a>(
    data: &'a [u8],
    beam: &mut BeamFile,
) -> Result<BeamFileChunks<'a>, BeamFileReadError> {
    let result = beamfile_read_chunks(data, beam);
    if result.is_err() {
        beamfile_free(beam);
    }
    result
}

/// The chunk table gathered by `beamfile_read`; source capture reuses the same file views.
pub struct BeamFileChunks<'a>([IffChunk<'a>; CHUNK_IDS.len()]);

fn beamfile_read_chunks<'a>(
    data: &'a [u8],
    beam: &mut BeamFile,
) -> Result<BeamFileChunks<'a>, BeamFileReadError> {
    use BeamFileReadError as E;
    beamfile_free(beam);
    *beam = BeamFile::default();
    let iff = iff_init(data).ok_or(E::CorruptFileHeader)?;
    beam.iff.form_id = iff.form_id;
    beam.iff.data = iff.data.as_ptr();
    beam.iff.size = iff.data.len() as i32;
    let mut chunks = [&[][..]; CHUNK_IFFS.len()];
    read_beam_chunks(&iff, &CHUNK_IDS, &mut chunks).map_err(|_| E::CorruptFileHeader)?;
    if chunks[CODE_CHUNK].is_empty() {
        return Err(E::MissingCodeChunk);
    }
    parse_code_chunk(beam, chunks[CODE_CHUNK]).map_err(|_| E::CorruptCodeChunk)?;
    if chunks[UTF8_ATOM_CHUNK].is_empty() {
        return Err(if chunks[OBSOLETE_ATOM_CHUNK].is_empty() {
            E::MissingAtomTable
        } else {
            E::ObsoleteAtomTable
        });
    }
    parse_atom_chunk(beam, chunks[UTF8_ATOM_CHUNK]).map_err(|_| E::CorruptAtomTable)?;
    parse_chunks(beam, &chunks)?;
    // The module checksum; all parsing is above this section.
    let mut md5 = ErtsMd5State::new();
    for chunk in [UTF8_ATOM_CHUNK, CODE_CHUNK, STR_CHUNK, IMP_CHUNK, EXP_CHUNK] {
        md5.update(chunks[chunk]);
    }
    let lambdas = chunks[LAMBDA_CHUNK];
    if !lambdas.is_empty() {
        // `OldUniq` is left out: it comes from a broken, endian-dependent hash function.
        let mut left = lambdas;
        if left.len() >= 4 {
            md5.update(&left[..4]);
            left = &left[4..];
            while left.len() >= 24 {
                // Include Function Arity Index NumFree; OldUniq as zero.
                md5.update(&left[..20]);
                md5.update(&[0; 4]);
                left = &left[24..];
            }
        }
        if !left.is_empty() {
            return Err(E::CorruptLambdaTable);
        }
    }
    for chunk in [LITERAL_CHUNK, META_CHUNK, RECORD_CHUNK, DEBUG_CHUNK] {
        if !chunks[chunk].is_empty() {
            md5.update(chunks[chunk]);
        }
    }
    beam.checksum = md5.finish();
    Ok(BeamFileChunks(chunks))
}

fn parse_chunks(
    beam: &mut BeamFile,
    chunks: &[IffChunk<'_>; CHUNK_IFFS.len()],
) -> Result<(), BeamFileReadError> {
    use BeamFileReadError as E;
    if chunks[IMP_CHUNK].is_empty() {
        return Err(E::MissingImportTable);
    }
    parse_import_chunk(beam, chunks[IMP_CHUNK]).map_err(|_| E::CorruptImportTable)?;
    if chunks[EXP_CHUNK].is_empty() {
        return Err(E::MissingExportTable);
    }
    parse_export_chunk(beam, chunks[EXP_CHUNK]).map_err(|_| E::CorruptExportTable)?;
    if ERTS_JIT_ASM_DUMP.load(Ordering::Relaxed) && !chunks[LOC_CHUNK].is_empty() {
        parse_locals_chunk(beam, chunks[LOC_CHUNK]).map_err(|_| E::CorruptLocalsTable)?;
    }
    if !chunks[LAMBDA_CHUNK].is_empty() {
        parse_lambda_chunk(beam, chunks[LAMBDA_CHUNK]).map_err(|_| E::CorruptLambdaTable)?;
    }
    if !chunks[LITERAL_CHUNK].is_empty() {
        parse_literal_chunk(beam, chunks[LITERAL_CHUNK]).map_err(|_| E::CorruptLiteralTable)?;
    }
    if !chunks[LINE_CHUNK].is_empty() {
        parse_line_chunk(beam, chunks[LINE_CHUNK]).map_err(|_| E::CorruptLineTable)?;
    }
    if !chunks[TYPE_CHUNK].is_empty() {
        parse_type_chunk(beam, chunks[TYPE_CHUNK]).map_err(|_| E::CorruptTypeTable)?;
    } else {
        init_fallback_type_table(beam);
    }
    if !chunks[DEBUG_CHUNK].is_empty() {
        parse_debug_chunk(beam, chunks[DEBUG_CHUNK]).map_err(|_| E::CorruptDebugTable)?;
    }
    if !chunks[RECORD_CHUNK].is_empty() {
        parse_record_chunk(beam, chunks[RECORD_CHUNK]).map_err(|_| E::CorruptRecordTable)?;
    }
    beam.strings = DataChunk::new(chunks[STR_CHUNK]);
    beam.attributes = DataChunk::new(chunks[ATTR_CHUNK]);
    beam.compile_info = DataChunk::new(chunks[COMPILE_CHUNK]);
    Ok(())
}

/// The chunks `beamfile_read` decodes for the loader's front half, except the atom table (its
/// atoms are kept resolved) and the literal chunk (the installed area supplies its values).
/// `Line` and `Recs` stay although the replay emits no line or
/// record code: their decoders add the dynamic literals (file names, record definitions)
/// whose indices the code's literal operands follow.
const REPLAY_CHUNKS: [usize; 9] = [
    CODE_CHUNK,
    STR_CHUNK,
    IMP_CHUNK,
    EXP_CHUNK,
    LAMBDA_CHUNK,
    LINE_CHUNK,
    TYPE_CHUNK,
    DEBUG_CHUNK,
    RECORD_CHUNK,
];

/// Loader input saved for an optimizing-tier replay.
pub struct BeamReplaySource {
    /// The chunks concatenated in replay order, as one zstd frame ([`Self::chunks`]).
    pub packed_chunks: Box<[u8]>,
    /// End offset of each of the retained chunks.
    pub chunk_ends: [u32; REPLAY_CHUNKS.len()],
    /// Global atom indices in file order.
    pub atoms: Box<[u32]>,
    /// Installed terms in static, then dynamic, literal order.
    pub literals: Box<[Term]>,
    /// Number of static literals.
    pub static_literals: u32,
    /// Start and end of the literal area containing those terms.
    pub literal_area: (usize, usize),
}

impl BeamReplaySource {
    /// Bytes in the source's backing allocations.
    pub fn retained_bytes(&self) -> usize {
        self.packed_chunks.len()
            + std::mem::size_of_val(&*self.atoms)
            + std::mem::size_of_val(&*self.literals)
    }

    /// The chunks concatenated in replay order.
    pub fn chunks(&self) -> Vec<u8> {
        let size = *self.chunk_ends.last().expect("replay chunks") as usize;
        let mut chunks = Vec::with_capacity(size);
        zstd_safe::decompress(&mut chunks, &self.packed_chunks).expect("a frame the load packed");
        assert_eq!(chunks.len(), size);
        chunks
    }
}

/// The zstd level that packs [`BeamReplaySource::packed_chunks`]: about 0.6 of the size. Higher
/// levels gain 3 % for several times the time, which every module load pays.
const REPLAY_ZSTD_LEVEL: i32 = 1;

/// A literal's placement after `beamfile_move_literals` has laid out the module's literal area
/// in index order.
// Port of erts/emulator/beam/beam_file.c (beamfile_move_literals), OTP-29.1.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModuleLiteral {
    /// An immediate or a shared literal outside the module's area.
    Fixed(u64),
    /// Byte offset from the area's start, including the term's tag.
    Area(usize),
}

impl ModuleLiteral {
    /// The term in the area's copy at `area_start`.
    pub fn term(self, area_start: usize) -> u64 {
        match self {
            Self::Fixed(word) => word,
            Self::Area(offset) => (area_start + offset) as u64,
        }
    }
}

/// Keeps the loader's inputs for the optimizing tier's replay: a packed copy of the chunks it reads,
/// the global index of each file atom and the installed literal words. Runs after
/// `beam_load_finish_emit` has moved the literals into the module's literal area.
pub fn capture_tier2_source(
    beam: &BeamFile,
    chunks: &BeamFileChunks<'_>,
    literal_area: (usize, usize),
) -> BeamReplaySource {
    let chunks = &chunks.0;
    let mut chunk_ends = [0; REPLAY_CHUNKS.len()];
    let mut size = 0;
    for (end, index) in chunk_ends.iter_mut().zip(REPLAY_CHUNKS) {
        size += chunks[index].len();
        *end = size as u32;
    }
    let mut bytes = Vec::with_capacity(size);
    for index in REPLAY_CHUNKS {
        bytes.extend_from_slice(chunks[index]);
    }
    let mut packed_chunks = Vec::with_capacity(zstd_safe::compress_bound(size));
    zstd_safe::compress(&mut packed_chunks, &bytes, REPLAY_ZSTD_LEVEL)
        .expect("compress_bound holds any frame");
    let atoms = beam.atoms.entries()[1..]
        .iter()
        .map(|term| term.as_atom().expect("file atom").0)
        .collect();
    let statics = beam.static_literals.entries();
    let dynamics = beam.dynamic_literals.entries();
    let literals = statics
        .iter()
        .chain(dynamics)
        .map(|entry| entry.value)
        .collect();
    BeamReplaySource {
        packed_chunks: packed_chunks.into_boxed_slice(),
        chunk_ends,
        atoms,
        literals,
        static_literals: statics.len() as u32,
        literal_area,
    }
}

/// `beamfile_read` of a retained source: the same chunk decoders over `replay_chunks`, the
/// source's unpacked [`BeamReplaySource::chunks`], with the file atoms resolved as the load
/// resolved them. Returns the installed place of every static and dynamic literal. The caller
/// pins the installed literal area during replay.
pub fn beamfile_read_tier2(
    beam: &mut BeamFile,
    source: &BeamReplaySource,
    replay_chunks: &[u8],
) -> Result<Vec<(i64, ModuleLiteral)>, BeamFileReadError> {
    let mut chunks = [&[][..]; CHUNK_IFFS.len()];
    let mut start = 0;
    for (&end, index) in source.chunk_ends.iter().zip(REPLAY_CHUNKS) {
        chunks[index] = &replay_chunks[start..end as usize];
        start = end as usize;
    }
    parse_code_chunk(beam, chunks[CODE_CHUNK]).map_err(|_| BeamFileReadError::CorruptCodeChunk)?;
    beam.atoms.alloc(source.atoms.len() + 1, Term::NON_VALUE);
    for (slot, &atom) in beam.atoms.entries_mut()[1..].iter_mut().zip(&source.atoms) {
        *slot = Term::atom(Atom(atom));
    }
    beam.module = beam.atoms.entries()[1];
    let (statics, dynamics) = source.literals.split_at(source.static_literals as usize);
    beam.borrow_literals(statics, &[]);
    parse_chunks(beam, &chunks)?;

    let (area_start, area_end) = source.literal_area;
    let place = |&term: &Term| {
        let word = term.word();
        if !term.is_immed() && (area_start..area_end).contains(&(word as usize & !7)) {
            ModuleLiteral::Area(word as usize - area_start)
        } else {
            ModuleLiteral::Fixed(word)
        }
    };
    let statics = statics
        .iter()
        .enumerate()
        .map(|(i, w)| (i as i64, place(w)));
    let dynamics = dynamics
        .iter()
        .enumerate()
        .map(|(i, w)| (!(i as i64), place(w)));
    Ok(statics.chain(dynamics).collect())
}
