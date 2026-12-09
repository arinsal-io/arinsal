//! Module-local BeamAsm code generation for calls, frames, and register moves.
//! Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp, OTP-29.1.1.

use super::beam_asm::{
    NUM_REGISTER_BACKED_XREGS, NUM_REGISTER_BACKED_XREGS_U64, SUPER_TMP, TMP1, is_register_backed,
};
use crate::beam_asm_global::GlobalLabels;
use crate::common::args::Type;
pub use crate::common::beam_code::BeamCodeHeader;
use crate::common::types::{ArgType, BeamModuleAssemblerCommon};
use crate::common::{args::REG_MASK, process};
use arinsal_a64::buf::IdMap;
use std::path::Path;

pub use crate::common::args::ArgVal;
use arinsal_a64::{
    buf::{BufferError, CodeBuffer, Label},
    enc::{Cond, Emitter, Gpr, Shift, VecReg},
    exec::{CodeMemory, ExecError},
};

const E: Gpr = Gpr::x(20);
const FCALLS: Gpr = Gpr::w(22);
const C_P: Gpr = Gpr::x(21);
const SCHEDULER_REGS: Gpr = Gpr::x(19);
const XREGS: [Gpr; 6] = [
    Gpr::x(25),
    Gpr::x(26),
    Gpr::x(27),
    Gpr::x(28),
    Gpr::x(15),
    Gpr::x(16),
];
const TMP: Gpr = Gpr::x(9);

/// A destination of a paired load or store: a register-backed X register, or a temporary that
/// is written back to the memory slot of `slot`.
// Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1472-1493 (Variable, init_destination),
// OTP-29.1.1.
#[derive(Clone, Copy)]
pub(super) struct PairVar {
    pub(super) reg: Gpr,
    slot: Option<ArgVal>,
}

/// Moves a runtime hook argument into place. `SCHEDULER_REGS` in an argument list stands for
/// `reg`, which is loaded as erts does with `load_x_reg_array`.
// Port of erts/emulator/beam/jit/arm/beam_asm.hpp:276-282 (load_x_reg_array), OTP-29.1.1.
pub(super) fn move_hook_arg(
    e: &mut arinsal_a64::enc::Emitter,
    target: Gpr,
    arg: Gpr,
) -> Result<(), arinsal_a64::enc::EncodeError> {
    if arg == SCHEDULER_REGS {
        crate::arm::beam_asm::load_x_reg_array(e, target)
    } else if target != arg {
        e.mov_reg(target, arg)
    } else {
        Ok(())
    }
}

/// Byte offset of a word from its base register for the operands that live in memory.
fn memory_slot(arg: ArgVal) -> Option<(Gpr, u32)> {
    match arg.untyped() {
        ArgVal {
            ty: Type::YReg,
            val: i,
        } => (i as u32).checked_mul(8).map(|offset| (E, offset)),
        ArgVal {
            ty: Type::XReg,
            val: i,
        } if i >= u64::from(NUM_REGISTER_BACKED_XREGS) => {
            Some((SCHEDULER_REGS, crate::arm::beam_asm::x_ref(i as u32)))
        }
        _ => None,
    }
}

/// Errors while emitting or finalizing a native module.
#[derive(Debug)]
pub enum ModuleError {
    /// Underlying branch or instruction encoding error.
    Buffer(BufferError),
    /// Executable memory allocation or write error.
    Exec(ExecError),
    /// An operand or label is invalid for this operation.
    InvalidOperand(&'static str),
    /// A label was defined more than once.
    DuplicateLabel(u32),
}

impl From<BufferError> for ModuleError {
    fn from(value: BufferError) -> Self {
        Self::Buffer(value)
    }
}
impl From<ExecError> for ModuleError {
    fn from(value: ExecError) -> Self {
        Self::Exec(value)
    }
}

/// `struct patch { Label where; ... }` of `literals[index].patches`: the word that holds the
/// literal, resolved against the code holder when the loader patches it.
// Port of erts/emulator/beam/jit/beam_jit_common.hpp (BeamModuleAssembler::patch),
// OTP-29.1.1.
#[derive(Clone, Copy)]
pub(super) enum Patch {
    /// A literal-pool word of the text, by relocation id (`embed_constant`).
    Pool(usize),
    /// Byte offset of an inline text-section data word (`embed_vararg_rodata`).
    Text(usize),
    /// Index of a read-only data word (`embed_vararg_rodata` into `rodata`).
    Rodata(usize),
}

/// BEAM label ids below this are dense (the labels of the file); the compiler's own labels
/// start far above and stay in a map.
const DENSE_LABEL_IDS: u32 = 0x7000_0000;

/// The assembler label of each BEAM label id: a vector for the dense ids, as asmjit's label
/// entries are, and a map for the synthesized ones.
#[derive(Default)]
struct LabelIds {
    dense: Vec<Option<Label>>,
    sparse: IdMap<Option<Label>>,
}

impl LabelIds {
    fn slot(&mut self, id: u32) -> &mut Option<Label> {
        if id < DENSE_LABEL_IDS {
            let index = id as usize;
            if index >= self.dense.len() {
                self.dense.resize(index + 1, None);
            }
            &mut self.dense[index]
        } else {
            self.sparse.entry(id).or_insert(None)
        }
    }

    /// `rawLabels[id]`, when the label was used.
    fn get(&self, id: u32) -> Option<Label> {
        if id < DENSE_LABEL_IDS {
            self.dense.get(id as usize).copied().flatten()
        } else {
            self.sparse.get(&id).copied().flatten()
        }
    }
}

/// The BEAM label ids that are bound.
#[derive(Default)]
struct DefinedLabels {
    dense: Vec<bool>,
    sparse: IdMap<()>,
}

impl DefinedLabels {
    /// Marks `id` bound; whether it already was.
    fn insert(&mut self, id: u32) -> bool {
        if id < DENSE_LABEL_IDS {
            let index = id as usize;
            if index >= self.dense.len() {
                self.dense.resize(index + 1, false);
            }
            std::mem::replace(&mut self.dense[index], true)
        } else {
            self.sparse.insert(id, ()).is_some()
        }
    }
}

/// Builds one module's native code and associates BEAM labels with code offsets.
pub struct BeamModuleAssembler {
    pub(super) code: CodeBuffer,
    /// 64-bit words in BeamAsm's module-local read-only data section.
    pub(super) rodata_words: Vec<u64>,
    /// Relocations from read-only words to module code labels.
    pub(super) rodata_label_patches: Vec<(usize, Label)>,
    /// Literal relocations to read-only words: (literal id, word index).
    pub(super) rodata_pointer_patches: Vec<(usize, usize)>,
    /// `literals[index].patches`: literal table index to the words holding the literal.
    pub(super) literals: crate::common::types::StdUnorderedMap<i64, Vec<Patch>>,
    /// `strings` patch offsets and their literal-pool relocation IDs.
    strings: Vec<(u64, usize)>,
    /// `imports[index].patches`: import table index to literal-pool relocation IDs.
    pub(super) imports: crate::common::types::StdUnorderedMap<u32, Vec<usize>>,
    pub(super) lambdas: IdMap<Vec<usize>>,
    /// `beam`: the file the assembler emits, set by the constructor.
    pub(crate) beam_file: crate::common::raw::BeamFileRef,
    /// Test support: the file `beam` points at when a test supplies none.
    #[cfg(test)]
    pub(crate) test_file: crate::common::raw::TestBeamFile,
    /// Inline text-data relocations to module code labels.
    pub(super) code_label_patches: Vec<(usize, Label)>,
    pub(super) reg_cache: crate::regcache::RegCache,
    /// `ga`: the address of every global fragment (`ga->get_<fragment>()`), indexed by
    /// [`GlobalLabels`].
    ga: Vec<Option<usize>>,
    /// `bif_table[e->bif_number].f` of the `call_bif_mfa` being emitted, resolved by the loader.
    current_bif_mfa_function: Option<usize>,
    /// The `send/2` trap export and BIF of the `send` being emitted, resolved by the loader.
    send_target: Option<(usize, usize)>,
    labels: LabelIds,
    defined: DefinedLabels,
    lambda_labels: IdMap<Label>,
    lambda_specs: IdMap<(u32, u8, u8)>,
    pub(super) defined_lambdas: IdMap<()>,
    /// Arity of the function being emitted: the live X registers at its `i_test_yield`.
    function_arity: u8,
    /// Whether this host can execute AArch64 Large System Extension atomics.
    coverage_lse: bool,
    catch_patches: Vec<(usize, Label)>,
    /// Module-local dispatch stubs for process-wide executable fragments.
    /// Shared fragment call targets in first-use order: the stubs are emitted in that order, so
    /// the layout does not depend on hash order.
    dispatch_fragments: Vec<(usize, Label)>,
    /// Shared `element/2` error raisers (entered after the guard fragment failed, entered with
    /// the arguments in x0 and x1), bound in `finalize` when used.
    /// Offset right after the current function's entry label (its `i_breakpoint_trampoline`).
    entry_offset: Option<usize>,
    entry_label: Option<Label>,
    /// `code_header`: the label of the module's `BeamCodeHeader` at the start of the text,
    /// with the room of `functions[0..=num_functions]` (absent in a NIF stub assembler).
    code_header: Option<(Label, usize)>,
    /// `beamasm_embed_rodata` / `beamasm_embed_bss`: the named sections of the `.rodata`
    /// section, after the vararg words, in embedding order (the line and debug tables, the
    /// string table, the attribute and compile chunks, the checksum).
    rodata: Vec<(&'static str, Vec<u8>)>,
    /// Return address of the latest emitted native exception branch, as used by `emit_line`.
    pub(super) last_error_offset: usize,
    next_fresh_label: u32,
    /// `logger`: the `+JDdump` listing (`setLogger(<module>.asm)`), written at codegen.
    logger: Option<(std::path::PathBuf, String)>,
    /// `functions`: the label of each function, in emission order, whose `ErtsCodeInfo`
    /// fills the code header's function table.
    functions: Vec<u32>,
    /// `current_label`: the BEAM label bound last.
    current_label: u32,
    /// `on_load`: the entry label of the `-on_load` function.
    on_load: Option<u32>,
    /// `code_end`: bound by `int_code_end` at the end of the last function.
    code_end: Option<Label>,
    /// The code holder after `codegen`: where the module was placed, which the `getCode` and
    /// `patch*` calls of the loader resolve labels and patch sites against.
    placed: Option<Placed>,
}

/// The state of erts' `CodeHolder` after `BeamAssembler::codegen` relocated the code to its
/// base: the label offsets and the literal-pool sites, against the executable span. The text
/// starts at the base (with the code header first), the `.rodata` section follows it.
struct Placed {
    /// `getBaseAddress()`: executable address of the text, which starts the span.
    base: usize,
    /// Byte offset of the base in the span's writable view (`rw_base`).
    span_offset: usize,
    /// Byte length of the text (`a.offset()` after codegen).
    text_size: usize,
    /// Byte offset from the base of the `.rodata` section.
    rodata_offset: usize,
    /// `code.label_offset_from_base(label)`.
    labels: arinsal_a64::buf::LabelTable,
    /// Byte offset from the base of each literal-pool word, by relocation id.
    literal_relocations: Vec<usize>,
    /// Byte offset from the base of each named `.rodata` section, by label.
    sections: Vec<(&'static str, usize)>,
}

/// One entry of the module's dispatch table: a thunk that jumps to a process-wide fragment.
///
/// The loader's line-breakpoint reader (`line_breakpoint_state`) recognizes a trampoline's `bl`
/// target by encoding this same thunk for the fragment, as erts'
/// `BeamGlobalAssembler::is_line_breakpoint_trampoline` recomputes the `mov`/`br` words from
/// the expected address, so both sides stay on one encoding.
// Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:599-604 (emit_int_code_end dispatch
// table), OTP-29.1.1.
pub fn emit_dispatch_stub(
    e: &mut arinsal_a64::enc::Emitter,
    target: usize,
) -> Result<(), arinsal_a64::enc::EncodeError> {
    // The branch thunk may destroy SUPER_TMP, as may the fragment it enters.
    e.mov_const(SUPER_TMP, target as u64)?;
    e.br(SUPER_TMP)
}

impl BeamModuleAssemblerCommon for BeamModuleAssembler {
    fn beam_type_entry(&self, index: u32) -> ArgType {
        self.beam_file.type_entry(index)
    }

    fn beamfile_get_literal(&self, index: i64) -> u64 {
        BeamModuleAssembler::beamfile_get_literal(self, index)
    }
}

use crate::common::beam_asm_h::{
    BEAM_ASM_FUNC_PROLOGUE_SIZE, BEAM_ASM_NFUNC_SIZE, BEAM_NATIVE_MIN_FUNC_SZ, FUNC_INFO_BYTES,
    NIF_STUB_CODE_BYTES,
};

/// Builds the `ErtsCodeInfo` and `call_nif` code of a NIF stub into `buf`
/// (`ErtsNifBeamStub.info` followed by `.code`): `i_func_info` for the MFA, a breakpoint
/// trampoline that only reserves its space, and `call_nif normal_fptr lib dirty_fptr`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:542-575 (beamasm_emit_call_nif),
// OTP-29.1.1.
pub fn beamasm_emit_call_nif(
    (module, function, arity): (u64, u64, u8),
    normal_fptr: u64,
    lib: u64,
    dirty_fptr: u64,
    ga: &crate::beam_asm_global::BeamGlobalAssembler,
    buf: &mut [u8; FUNC_INFO_BYTES + NIF_STUB_CODE_BYTES],
) -> Result<(), ModuleError> {
    let mut ba = BeamModuleAssembler::new(ga);
    ba.emit_i_func_label(ArgVal::label(1))?;
    // The stub starts at the aligned label; a fresh assembler pads before it.
    let start = ba.code.offset();
    ba.emit_i_func_info(
        ArgVal::word(1),
        ArgVal::immed(module),
        ArgVal::immed(function),
        ArgVal::word(u64::from(arity)),
    )?;
    ba.emit_aligned_label(ArgVal::label(2), ArgVal::word(8))?;
    ba.emit_i_breakpoint_trampoline()?;
    ba.emit_call_nif(
        ArgVal::word(normal_fptr),
        ArgVal::word(lib),
        ArgVal::word(dirty_fptr),
    )?;
    let words = ba.code.finish()?;
    let size = words.len() * 4 - start;
    if size > buf.len() {
        return Err(ModuleError::InvalidOperand(
            "call_nif stub exceeds ErtsNifBeamStub",
        ));
    }
    // ERTS_CT_ASSERT(sizeof(stub->code) <= BEAM_NATIVE_MIN_FUNC_SZ * sizeof(Eterm)).
    let bytes = words
        .iter()
        .flat_map(|word| word.to_le_bytes())
        .skip(start)
        .take(size)
        .collect::<Vec<_>>();
    buf.fill(0);
    buf[..size].copy_from_slice(&bytes);
    Ok(())
}

/// erts `EXC_FUNCTION_CLAUSE` (error.h: `(6 << EXC_OFFSET) | EXC_ERROR`), OTP-29.1.1.
pub use crate::exc::EXC_FUNCTION_CLAUSE;

impl BeamModuleAssembler {
    /// `BeamModuleAssembler::emit(specific_op, args)`: the generated `beamasm_emit.h` switch
    /// calls the `emit_<name>` of `opc[specific_op]` with its massaged operands.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:443-463 (BeamModuleAssembler::emit),
    // OTP-29.1.1.
    pub fn emit(&mut self, specific_op: usize, args: &[ArgVal]) -> Result<(), ModuleError> {
        if self.has_logger()
            && let Some((name, _)) = arinsal_beamops::specific_op(specific_op as u16)
        {
            self.comment(name);
        }
        // `tbz`/`tbnz` reach only ±32KB: each instruction flushes the veneers of forward short
        // branches before they fall out of range.
        self.check_pending_stubs()?;
        arinsal_beamops::beamasm_emit!(self, specific_op, args)
    }

    /// `ga->get_<fragment>()`.
    pub(crate) fn ga(&self, label: crate::beam_asm_global::GlobalLabels) -> usize {
        self.ga
            .get(label as usize)
            .copied()
            .flatten()
            .unwrap_or_else(|| panic!("global fragment {label:?} is not emitted"))
    }

    /// The `call_bif_mfa` BIF the loader resolved for the next `emit_call_bif_mfa`.
    pub fn set_call_bif_mfa_function(&mut self, function: usize) {
        self.current_bif_mfa_function = Some(function);
    }

    /// The `send/2` trap export and BIF the loader resolved for the next `emit_send`.
    pub fn set_send_target(&mut self, export: usize, function: usize) {
        self.send_target = Some((export, function));
    }

    /// `current_bif_mfa_function`, taken by `emit_call_bif_mfa`.
    pub(crate) fn take_call_bif_mfa_function(&mut self) -> Result<usize, ModuleError> {
        self.current_bif_mfa_function
            .take()
            .ok_or(ModuleError::InvalidOperand(
                "call_bif_mfa was not resolved by the loader",
            ))
    }

    /// `send_target`, taken by `emit_send`.
    pub(crate) fn take_send_target(&mut self) -> Result<(usize, usize), ModuleError> {
        self.send_target.take().ok_or(ModuleError::InvalidOperand(
            "send target was not resolved by the loader",
        ))
    }

    /// An operand with its compiler type: `getTypeEntry` of a typed register, the
    /// `getTypeUnion` of a literal, otherwise any type.
    // Port of erts/emulator/beam/jit/beam_jit_common.hpp:229-282 (getTypeEntry, getTypeUnion),
    // OTP-29.1.1.
    pub(crate) fn typed_arg(&self, arg: ArgVal) -> crate::types::TypedArg {
        let ty = match arg.ty {
            Type::XReg | Type::YReg if arg.type_index() != 0 => self.get_type_entry(arg),
            Type::Literal => ArgType {
                union_bits: self.get_type_union(arg),
                min: None,
                max: None,
                unit: 1,
            },
            _ => ArgType::ANY,
        };
        crate::types::TypedArg::new(arg, ty)
    }

    /// `beam->checksum`'s module: the module atom of the file being emitted.
    pub(crate) fn module_atom(&self) -> arinsal_term::Atom {
        self.beam_file.module_atom()
    }
}

impl BeamModuleAssembler {
    /// `beamfile_get_literal(beam, index)`.
    // Port of erts/emulator/beam/beam_file.c:1977-1990 (beamfile_get_literal), OTP-29.1.1.
    pub fn beamfile_get_literal(&self, index: i64) -> u64 {
        self.beam_file.literal(index)
    }

    /// Resolves a constant operand as the erts emitter does before inspecting its term word.
    pub(super) fn constant_word(&self, value: ArgVal) -> Option<u64> {
        match value {
            ArgVal {
                ty: Type::Immediate,
                val: word,
            } => Some(word),
            ArgVal {
                ty: Type::Literal,
                val: index,
            } => Some(self.beamfile_get_literal(index as i64)),
            _ => None,
        }
    }

    /// `embed_vararg_rodata(args, reg)`: points `reg` at a table of the operands, one 8-byte
    /// word each: X and Y registers as loader-tagged words (`make_loader_x_reg` /
    /// `make_loader_y_reg`), literals as patch words, labels as their addresses. Up to six
    /// operands are inlined in the text section behind a branch.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:104-141 (embed_vararg_rodata),
    // OTP-29.1.1.
    pub(super) fn embed_vararg_rodata(
        &mut self,
        args: &[ArgVal],
        reg: Gpr,
    ) -> Result<(), ModuleError> {
        // erl_term.h: `make_loader_x_reg`, `make_loader_y_reg`.
        const LOADER_TAG_SIZE: u32 = 4;
        const LOADER_X_REG: u64 = 0x3;
        const LOADER_Y_REG: u64 = 0x7;
        enum Word {
            Value(u64),
            Literal(i64),
            Label(Label),
        }
        let mut words = Vec::with_capacity(args.len());
        for arg in args {
            words.push(match *arg {
                ArgVal {
                    ty: Type::XReg,
                    val,
                } => Word::Value(
                    ((val & u64::from(crate::common::args::REG_MASK)) << LOADER_TAG_SIZE)
                        | LOADER_X_REG,
                ),
                ArgVal {
                    ty: Type::YReg,
                    val,
                } => Word::Value(
                    ((val & u64::from(crate::common::args::REG_MASK)) << LOADER_TAG_SIZE)
                        | LOADER_Y_REG,
                ),
                ArgVal {
                    ty: Type::Literal,
                    val: index,
                } => Word::Literal(index as i64),
                ArgVal {
                    ty: Type::Label,
                    val: id,
                } => Word::Label(self.label(id as u32)),
                ArgVal {
                    ty: Type::Immediate,
                    val: word,
                }
                | ArgVal {
                    ty: Type::Word,
                    val: word,
                } => Word::Value(word),
                _ => return Err(ModuleError::InvalidOperand("vararg rodata operand")),
            });
        }
        if args.len() <= 6 {
            let data = self.code.new_label();
            let next = self.code.new_label();
            self.code.adr(reg, data)?;
            self.code.b(next)?;
            self.code.align_data_u64();
            self.code.bind(data)?;
            for word in words {
                let site = self.code.offset();
                match word {
                    Word::Value(value) => self.code.data_u64(value),
                    Word::Literal(index) => {
                        self.code.data_u64(self.beamfile_get_literal(index));
                        self.literals
                            .entry(index)
                            .or_default()
                            .push(Patch::Text(site));
                    }
                    Word::Label(label) => {
                        self.code.data_u64(0);
                        self.code_label_patches.push((site, label));
                    }
                }
            }
            self.code.bind(next)?;
        } else {
            let relocation = self.code.ldr_literal_reloc(reg)?;
            self.rodata_pointer_patches
                .push((relocation, self.rodata_words.len()));
            for word in words {
                let index = self.rodata_words.len();
                match word {
                    Word::Value(value) => self.rodata_words.push(value),
                    Word::Literal(literal) => {
                        self.rodata_words.push(self.beamfile_get_literal(literal));
                        self.literals
                            .entry(literal)
                            .or_default()
                            .push(Patch::Rodata(index));
                    }
                    Word::Label(label) => {
                        self.rodata_words.push(0);
                        self.rodata_label_patches.push((index, label));
                    }
                }
            }
        }
        Ok(())
    }

    /// Loads a literal through a patch slot owned by its literal index.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:118-132, OTP-29.1.1.
    fn load_literal(&mut self, dst: Gpr, index: i64) -> Result<(), ModuleError> {
        self.preserve_cache(&[dst], |this| {
            if let Some(relocation) =
                this.code
                    .ldr_patched_constant(dst, Type::Literal as u8, index as u64)?
            {
                this.literals
                    .entry(index)
                    .or_default()
                    .push(Patch::Pool(relocation));
            }
            Ok(())
        })
    }

    /// Loads `erts_this_node->sysname`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_node), OTP-29.1.1.
    pub fn emit_node(&mut self, dst: ArgVal) -> Result<(), ModuleError> {
        let this_node = arinsal_term::erts_this_node_addr();
        self.code.emit(|e| {
            e.mov_const(Gpr::x(8), this_node as u64)?;
            e.ldr_uoff(Gpr::x(8), Gpr::x(8), 0)?;
            e.ldr_uoff(
                Gpr::x(8),
                Gpr::x(8),
                arinsal_term::ERL_NODE_SYSNAME_OFFSET as u32,
            )
        })?;
        self.store_register(dst, Gpr::x(8))
    }

    /// `BeamModuleAssembler(ga, mod, num_labels)`: a module assembler without a code header
    /// (the NIF stub of `beamasm_emit_call_nif`), whose code calls the fragments of `ga`.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:275-280 (BeamModuleAssembler::
    // BeamModuleAssembler, `ga(_ga)`), OTP-29.1.1.
    pub fn new(ga: &crate::beam_asm_global::BeamGlobalAssembler) -> Self {
        let mut this = Self::blank();
        this.ga = crate::beam_asm_global::GLOBAL_LABELS
            .iter()
            .map(|&label| ga.get_ptr(label))
            .collect();
        this
    }

    /// The members of a module assembler before `ga` and the code header are set.
    pub(crate) fn blank() -> Self {
        let code = CodeBuffer::new();
        let assembler = Self {
            code,
            rodata_words: Vec::new(),
            rodata_label_patches: Vec::new(),
            rodata_pointer_patches: Vec::new(),
            literals: Default::default(),
            strings: Vec::new(),
            imports: Default::default(),
            lambdas: IdMap::default(),
            beam_file: Default::default(),
            #[cfg(test)]
            test_file: crate::common::raw::TestBeamFile::new(),
            ga: Vec::new(),
            current_bif_mfa_function: None,
            send_target: None,
            code_label_patches: Vec::new(),
            reg_cache: crate::regcache::RegCache::new(SCHEDULER_REGS, E),
            labels: LabelIds::default(),
            defined: DefinedLabels::default(),
            lambda_labels: IdMap::default(),
            lambda_specs: IdMap::default(),
            defined_lambdas: IdMap::default(),
            function_arity: 0,
            coverage_lse: has_lse_at_runtime(),
            catch_patches: Vec::new(),
            dispatch_fragments: Vec::new(),
            entry_offset: None,
            entry_label: None,
            code_header: None,
            rodata: Vec::new(),
            last_error_offset: 0,
            next_fresh_label: 0x7000_0000,
            logger: None,
            functions: Vec::new(),
            current_label: 0,
            on_load: None,
            code_end: None,
            placed: None,
        };
        #[cfg(test)]
        let assembler = assembler.with_test_file();
        assembler
    }

    /// Test support: `beam` points at the assembler's own file until a test supplies one.
    #[cfg(test)]
    fn with_test_file(mut self) -> Self {
        self.beam_file = self.test_file.beam_file_ref();
        self
    }

    /// `setLogger(path)`: the listing of the module goes to `path` when the file can be
    /// created.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:198-215 (BeamAssemblerCommon::
    // setLogger), OTP-29.1.1.
    pub fn set_logger_file(&mut self, path: impl AsRef<Path>) {
        let path = path.as_ref();
        if std::fs::File::create(path).is_ok() {
            self.logger = Some((path.to_owned(), String::new()));
        }
    }

    /// `logger.file()`: whether a listing is being written.
    #[inline]
    pub fn has_logger(&self) -> bool {
        self.logger.is_some()
    }

    /// `comment(text)`: a `# text` line in the listing.
    // Port of erts/emulator/beam/jit/beam_jit_common.hpp:94-99 (BeamAssemblerCommon::comment),
    // OTP-29.1.1.
    pub fn comment(&mut self, text: &str) {
        if let Some((_, listing)) = &mut self.logger {
            listing.push_str("# ");
            listing.push_str(text);
            listing.push('\n');
        }
    }

    /// The listing collected so far, taken. `None` without a logger.
    pub fn take_logger_text(&mut self) -> Option<String> {
        self.logger
            .as_mut()
            .map(|(_, listing)| std::mem::take(listing))
    }

    /// `beamasm_embed_bss(ba, label, size)`: `size` zeroed bytes in the `.rodata` section
    /// under `label`.
    // Port of erts/emulator/beam/jit/beam_jit_main.cpp:613-618 (beamasm_embed_bss) and
    // beam_jit_common.cpp:174-182 (BeamAssemblerCommon::embed_bss), OTP-29.1.1.
    pub fn embed_bss(&mut self, label: &'static str, size: usize) {
        self.rodata.push((label, vec![0; size]));
    }

    /// `beamasm_embed_rodata(ba, label, data, size)`: a copy of `data` in the image under
    /// `label`.
    // Port of erts/emulator/beam/jit/beam_jit_main.cpp:603-611 (beamasm_embed_rodata) and
    // beam_jit_common.cpp:163-172 (BeamAssemblerCommon::embed_rodata), OTP-29.1.1.
    pub fn embed_rodata(&mut self, label: &'static str, data: &[u8]) {
        self.rodata.push((label, data.to_vec()));
    }

    /// `BeamModuleAssembler(ga, mod, num_labels, num_functions, file)`: a module assembler
    /// whose text starts with the module's `BeamCodeHeader` and `functions[0..=num_functions]`,
    /// bound as `code_header`.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:84-102 (BeamModuleAssembler::
    // BeamModuleAssembler), OTP-29.1.1.
    pub fn with_code_header(
        ga: &crate::beam_asm_global::BeamGlobalAssembler,
        num_functions: usize,
        beam: crate::common::BeamFileRef,
    ) -> Result<Self, ModuleError> {
        let mut this = Self::new(ga);
        // `beam(file)`; a test assembler without a file keeps its own.
        #[cfg(test)]
        if !beam.is_null() {
            this.beam_file = beam;
        }
        #[cfg(not(test))]
        {
            this.beam_file = beam;
        }
        let code_header = this.code.new_label();
        this.code.emit(|e| e.align(2))?;
        this.code.bind(code_header)?;
        // `embed_zeros(sizeof(BeamCodeHeader) + sizeof(ErtsCodeInfo *) * num_functions)`; the
        // header ends with `functions[1]`, so the table has room for the module end.
        let size = std::mem::size_of::<BeamCodeHeader>() + 8 * num_functions;
        debug_assert_eq!(size % 8, 0);
        for _ in 0..size / 8 {
            this.code.data_u64(0);
        }
        this.code_header = Some((code_header, num_functions));
        Ok(this)
    }

    /// Moves past an exception return address before the next line mapping is registered.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp, OTP-29.1.1.
    pub fn flush_last_error(&mut self) -> Result<(), ModuleError> {
        if self.code.offset() == self.last_error_offset {
            self.code.emit(|emitter| {
                emitter.nop();
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Returns the current module-local machine-code offset.
    pub fn code_offset(&self) -> usize {
        self.code.offset()
    }

    pub(super) fn label(&mut self, id: u32) -> Label {
        let slot = self.labels.slot(id);
        if slot.is_none() {
            *slot = Some(self.code.new_label());
        }
        let label = slot.expect("label was just created");
        self.code.mark_beam_label(label);
        label
    }

    pub(super) fn lambda_label(&mut self, id: u32) -> Label {
        *self
            .lambda_labels
            .entry(id)
            .or_insert_with(|| self.code.new_label())
    }

    /// Reserves the entry address represented by one BEAM lambda-table slot.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:355-370, OTP-29.1.1.
    pub fn register_lambda(
        &mut self,
        index: u32,
        target: u32,
        total_arity: u8,
        num_free: u8,
    ) -> Result<(), ModuleError> {
        if self.lambda_specs.contains_key(&index) {
            return Err(ModuleError::DuplicateLabel(index));
        }
        if num_free > total_arity {
            return Err(ModuleError::InvalidOperand("invalid lambda table entry"));
        }
        let trampoline = if num_free == 0 {
            self.label(target)
        } else {
            self.code.new_label()
        };
        self.lambda_labels.insert(index, trampoline);
        self.lambda_specs
            .insert(index, (target, total_arity, num_free));
        Ok(())
    }

    /// Emits table trampolines that had no corresponding operation in the code stream.
    pub fn emit_missing_lambda_trampolines(&mut self) -> Result<(), ModuleError> {
        let mut specs = self
            .lambda_specs
            .iter()
            .map(|(&index, &(target, arity, free))| (index, target, arity, free))
            .collect::<Vec<_>>();
        specs.sort_unstable_by_key(|spec| spec.0);
        for (index, target, arity, free) in specs {
            if free != 0 && !self.defined_lambdas.contains_key(&index) {
                self.emit_i_lambda_trampoline(
                    ArgVal::fun_entry(index),
                    ArgVal::label(target),
                    ArgVal::word(u64::from(arity)),
                    ArgVal::word(u64::from(free)),
                )?;
            }
        }
        Ok(())
    }

    pub(super) fn add_catch_patch(&mut self, offset: usize, handler: Label) {
        self.catch_patches.push((offset, handler));
    }

    /// Pads with NOPs to an 8-byte boundary, then binds a function's label: the start of its
    /// `i_func_info` slot.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:550-559 (emit_aligned_label and
    // emit_i_func_label), OTP-29.1.1.
    pub fn emit_i_func_label(&mut self, label: ArgVal) -> Result<(), ModuleError> {
        self.flush_last_error()?;
        self.align_code(8)?;
        self.emit_label(label)
    }

    /// `a.align(AlignMode::kCode, alignment)`: NOP padding up to `alignment` bytes.
    fn align_code(&mut self, alignment: usize) -> Result<(), ModuleError> {
        while !self.code.offset().is_multiple_of(alignment) {
            self.code.emit(|e| {
                e.nop();
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Binds a BEAM label at the current offset.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:541-548 (emit_label), OTP-29.1.1.
    pub fn emit_label(&mut self, label: ArgVal) -> Result<(), ModuleError> {
        let id = label.val as u32;
        if self.defined.insert(id) {
            return Err(ModuleError::DuplicateLabel(id));
        }
        let label = self.label(id);
        self.code.bind(label)?;
        self.current_label = id;
        Ok(())
    }

    /// `emit_on_load`: the function whose entry label was bound last is the `-on_load`
    /// function.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:561-563 (emit_on_load),
    // OTP-29.1.1.
    pub fn emit_on_load(&mut self) -> Result<(), ModuleError> {
        self.on_load = Some(self.current_label);
        Ok(())
    }

    /// Returns a label id that no BEAM label uses, for code the compiler synthesizes.
    pub fn fresh_label_id(&mut self) -> u32 {
        self.next_fresh_label += 1;
        self.next_fresh_label
    }

    /// `aligned_label Label Alignment`: the function entry (ops.tab rewrites `func_prologue`
    /// to it), bound after `Alignment` bytes of padding.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:550-554 (emit_aligned_label),
    // OTP-29.1.1.
    pub fn emit_aligned_label(
        &mut self,
        label: ArgVal,
        alignment: ArgVal,
    ) -> Result<(), ModuleError> {
        self.align_code(alignment.val as usize)?;
        self.emit_i_entry_label(label.val as u32)
    }

    /// Binds the aligned entry label without changing the owning function label.
    // Port of erts/emulator/beam/jit/arm/ops.tab:925-936, OTP-29.1.1.
    pub fn emit_i_entry_label(&mut self, id: u32) -> Result<(), ModuleError> {
        if self.defined.insert(id) {
            return Err(ModuleError::DuplicateLabel(id));
        }
        let label = self.label(id);
        self.code.bind(label)?;
        self.current_label = id;
        self.entry_label = Some(label);
        self.entry_offset = Some(self.code.offset());
        Ok(())
    }

    /// Emits `b.cond` to this module's dispatch stub of the process-wide fragment `target`.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:724, OTP-29.1.1.
    pub(super) fn fragment_branch_cond(
        &mut self,
        cond: Cond,
        target: usize,
    ) -> Result<(), ModuleError> {
        let label = self.fragment_label(target);
        self.code.b_cond(cond, label)?;
        Ok(())
    }

    /// Emits a non-linking branch to a process-wide fragment through this module's dispatch stub.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:724, OTP-29.1.1.
    pub(super) fn fragment_branch(&mut self, target: usize) -> Result<(), ModuleError> {
        let label = self.fragment_label(target);
        self.code.b(label)?;
        Ok(())
    }

    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:724, OTP-29.1.1.
    pub(super) fn fragment_label(&mut self, target: usize) -> Label {
        match self
            .dispatch_fragments
            .iter()
            .find(|(known, _)| *known == target)
        {
            Some(&(_, label)) => label,
            None => {
                let label = self.code.new_label();
                self.code.mark_beam_label(label);
                self.dispatch_fragments.push((target, label));
                label
            }
        }
    }

    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:585, OTP-29.1.1.
    fn flush_dispatch_fragments(&mut self) -> Result<(), ModuleError> {
        const DISP_UNKNOWN: usize = (32 << 10) - 4 - arinsal_a64::buf::STUB_CHECK_INTERVAL;
        self.code.mark_unreachable();
        self.code
            .flush_pending_stubs(self.dispatch_fragments.len() * 32 + DISP_UNKNOWN)?;
        for (target, label) in std::mem::take(&mut self.dispatch_fragments) {
            self.code.bind(label)?;
            self.code.emit(|e| emit_dispatch_stub(e, target))?;
        }
        self.code.mark_unreachable();
        Ok(())
    }

    /// Emits the patchable native entry trampoline used by local call tracing.
    ///
    /// Disabled, `b next` skips the call of the shared breakpoint fragment. Enabled, the
    /// branch becomes a NOP and the fragment runs the breakpoint, then returns to `next`.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:231-250
    // (emit_i_breakpoint_trampoline), OTP-29.1.1.
    pub fn emit_i_breakpoint_trampoline(&mut self) -> Result<(), ModuleError> {
        self.emit_enter_frame()?;
        let next = self.code.new_label();
        self.code.b(next)?;
        if self.code_header.is_some() {
            let fragment = self.ga(GlobalLabels::IBreakpointTrampolineShared);
            self.fragment_call(fragment)?;
        } else {
            // A NIF stub (no code header): the trampoline is never used as-is, but its space
            // is reserved.
            self.code.emit(|e| {
                e.udf(0xB1F);
                Ok(())
            })?;
        }
        self.code.bind(next)?;
        debug_assert_eq!(
            self.entry_offset
                .map(|entry| entry + BEAM_ASM_FUNC_PROLOGUE_SIZE),
            Some(self.code.offset())
        );
        Ok(())
    }

    /// Records line metadata, loads the live count into `TMP1`, and aligns the next
    /// line-breakpoint trampoline so its branch can be rewritten atomically.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:3203-3222 (emit_i_debug_line),
    // OTP-29.1.1.
    pub fn emit_i_debug_line(
        &mut self,
        _loc: ArgVal,
        _index: ArgVal,
        live: ArgVal,
    ) -> Result<(), ModuleError> {
        // `emit_validate(Live)` only emits code in DEBUG builds.
        self.code.emit(|e| e.mov_const(Gpr::x(8), live.val))?;
        self.align_code(8)
    }

    /// Emits the patchable line-breakpoint prologue that follows `i_debug_line`.
    ///
    /// Disabled, `b next` skips the shared line-breakpoint fragment. Enabled, the branch
    /// becomes a NOP and the fragment calls `erts_internal:breakpoint/4` in native code.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:337-348
    // (emit_i_line_breakpoint_trampoline), OTP-29.1.1.
    pub fn emit_i_line_breakpoint_trampoline(&mut self) -> Result<(), ModuleError> {
        let fragment = self.ga(GlobalLabels::ILineBreakpointTrampolineShared);
        let next = self.code.new_label();
        self.code.b(next)?;
        self.fragment_call(fragment)?;
        self.code.bind(next)?;
        Ok(())
    }

    /// Pads the function that ends here to `BEAM_NATIVE_MIN_FUNC_SZ` words from its entry, so
    /// a later `load_nif` can copy its `call_nif` stub over the body.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:163-173 (emit_i_nif_padding),
    // OTP-29.1.1.
    pub fn emit_i_nif_padding(&mut self) -> Result<(), ModuleError> {
        let minimum_size = std::mem::size_of::<u64>() * BEAM_NATIVE_MIN_FUNC_SZ;
        let Some(prev_func_start) = self.entry_offset else {
            return Err(ModuleError::InvalidOperand(
                "i_nif_padding has no owning function",
            ));
        };
        let diff = self.code.offset() - prev_func_start;
        if diff < minimum_size {
            self.code.emit(|e| {
                for _ in 0..(minimum_size - diff) / 4 {
                    e.embed_uint32(0);
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Emits `call_bif_mfa M F A`, the body of a BIF export: ARG3 = this function's entry,
    /// ARG2 = its `ErtsCodeMFA`, ARG4 = `func` (`bif_table[e->bif_number].f` of the active
    /// export), then a branch to `call_bif_shared`.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:820-838 (emit_call_bif_mfa), OTP-29.1.1.
    pub fn emit_call_bif_mfa(
        &mut self,
        _m: ArgVal,
        _f: ArgVal,
        _a: ArgVal,
    ) -> Result<(), ModuleError> {
        let func = self.take_call_bif_mfa_function()?;
        let call_bif_shared = self.ga(GlobalLabels::CallBifShared);
        let Some(current) = self.entry_label else {
            return Err(ModuleError::InvalidOperand(
                "call_bif_mfa has no function entry",
            ));
        };
        self.code.adr(Gpr::x(2), current)?;
        self.code.emit(|e| {
            e.sub_imm(
                Gpr::x(1),
                Gpr::x(2),
                core::mem::size_of::<crate::bif::ErtsCodeMfa>() as u16,
                false,
            )
        })?;
        self.code.ldr_literal(Gpr::x(3), func as u64)?;
        self.fragment_branch(call_bif_shared)
    }

    /// Emits `call_nif Func NifMod DirtyFunc`: a branch over the three words of an
    /// `ErtsNativeFunc` (`func`, `m`, `dfunc`), then the jump to `call_nif_yield_helper` with
    /// the function's entry in ARG3. The sequence is copied over function bodies by
    /// `load_nif_1st_finisher`, so it is position-independent.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:956-992 (emit_call_nif), OTP-29.1.1.
    pub fn emit_call_nif(
        &mut self,
        func: ArgVal,
        nif_mod: ArgVal,
        dirty_func: ArgVal,
    ) -> Result<(), ModuleError> {
        let (func, nif_mod, dirty_func) = (func.val, nif_mod.val, dirty_func.val);
        let (Some(current), Some(entry)) = (self.entry_label, self.entry_offset) else {
            return Err(ModuleError::InvalidOperand(
                "call_nif has no function entry",
            ));
        };
        let dispatch = self.code.new_label();
        self.code.b(dispatch)?;
        // Everything before this, including the breakpoint trampoline, is the
        // `call_bif_nif` field of ErtsNativeFunc.
        debug_assert!(self.code.offset().is_multiple_of(8));
        self.code.emit(|e| {
            e.embed_uint64(func);
            e.embed_uint64(nif_mod);
            e.embed_uint64(dirty_func);
            Ok(())
        })?;
        // `call_nif_yield_helper` computes the address of `dispatch` from this.
        debug_assert_eq!(self.code.offset() - entry, BEAM_ASM_NFUNC_SIZE + 24);
        self.code.bind(dispatch)?;
        self.code.adr(Gpr::x(2), current)?;
        // pic_jmp (beam_asm.hpp): an absolute jump, the copy runs from another address.
        let helper = self.ga(GlobalLabels::CallNifYieldHelper) as u64;
        self.code.emit(|e| {
            e.mov_const(SUPER_TMP, helper)?;
            e.br(SUPER_TMP)
        })?;
        Ok(())
    }

    /// Emits the `ErtsCodeInfo` slot that precedes a function's entry: the `bl` into the shared
    /// function clause fragment, the breakpoint flag, the generic breakpoint word and the MFA.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:499-540 (emit_i_func_info) and
    // 484-497 (emit_i_func_info_shared), OTP-29.1.1: the `bl` return address points four bytes
    // into the slot, where the global fragment derives the MFA and sets `c_p->current`.
    pub fn emit_i_func_info(
        &mut self,
        label: ArgVal,
        module: ArgVal,
        function: ArgVal,
        arity: ArgVal,
    ) -> Result<(), ModuleError> {
        let (module, function) = (module.val, function.val);
        let arity = arity.val as u8;
        self.functions.push(label.val as u32);
        self.function_arity = arity;
        let start = self.code.offset();
        if self.code_header.is_some() {
            self.fragment_call(self.ga(GlobalLabels::FuncInfoShared))?;
        } else {
            // `code_header.is_valid()` is false when erts builds the temporary NIF stub.
            self.code.emit(|encoder| {
                encoder.udf(0xF1F0);
                Ok(())
            })?;
        }
        self.code.emit(|e| {
            e.embed_uint32(0);
            e.embed_uint64(0);
            e.embed_uint64(module);
            e.embed_uint64(function);
            e.embed_uint64(u64::from(arity));
            Ok(())
        })?;
        debug_assert_eq!(self.code.offset() - start, FUNC_INFO_BYTES);
        Ok(())
    }

    /// Pushes the BEAM continuation pointer onto the Erlang stack.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:429-431 (emit_enter_erlang_frame), OTP-29.1.1.
    pub fn emit_enter_frame(&mut self) -> Result<(), ModuleError> {
        self.code.emit(|e| e.str_pre(Gpr::x(30), E, -8))?;
        Ok(())
    }

    /// Pops the BEAM continuation pointer from the Erlang stack.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:429-433, OTP-29.1.1
    pub fn emit_leave_frame(&mut self) -> Result<(), ModuleError> {
        self.code.emit(|e| e.ldr_post(Gpr::x(30), E, 8))?;
        crate::emit_validate_native_cursor(&mut self.code)?;
        Ok(())
    }

    /// Emits a direct local call with an Erlang continuation on the stack.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:71-74, OTP-29.1.1
    pub fn call(&mut self, target: u32) -> Result<(), ModuleError> {
        crate::emit_validate_native_cursor(&mut self.code)?;
        let target_label = self.label(target);
        self.code.bl(target_label)?;
        Ok(())
    }

    /// Emits a tail call after releasing the requested Y frame.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:77-80, OTP-29.1.1
    pub fn call_last(&mut self, target: u32, deallocate: u32) -> Result<(), ModuleError> {
        self.deallocate(deallocate)?;
        self.call_only(target)
    }

    /// Moves a value and performs a local call.
    pub fn move_call(&mut self, src: ArgVal, dst: ArgVal, target: u32) -> Result<(), ModuleError> {
        self.move_(src, dst)?;
        self.call(target)
    }

    /// Moves a value, deallocates the frame, and performs a local tail call.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:83-115 (emit_move_call_last), OTP-29.1.1
    pub fn move_call_last(
        &mut self,
        src: ArgVal,
        dst: ArgVal,
        target: u32,
        deallocate: u32,
    ) -> Result<(), ModuleError> {
        if let ArgVal {
            ty: Type::YReg,
            val: src_index,
        } = src.untyped()
            && matches!(dst, ArgVal { ty: Type::XReg, .. })
        {
            let bytes = u64::from(deallocate) * 8;
            if src_index == 0 && deallocate == 1 {
                let var = self.pair_destination(dst, TMP)?;
                self.code.emit(|e| e.ldp_post(var.reg, Gpr::x(30), E, 16))?;
                self.flush_var(var)?;
                return self.branch_to_label(target);
            } else if src_index == 0 && bytes < 256 {
                let var = self.pair_destination(dst, TMP)?;
                self.code.emit(|e| e.ldr_post(var.reg, E, bytes as i16))?;
                self.flush_var(var)?;
                return self.call_only(target);
            } else if src_index + 1 == u64::from(deallocate) {
                let var = self.pair_destination(dst, TMP)?;
                self.safe_ldp(var.reg, Gpr::x(30), E, (src_index * 8) as u32)?;
                self.flush_var(var)?;
                let frame = (deallocate + 1) * 8;
                let imm = u16::try_from(frame).map_err(|_| {
                    ModuleError::InvalidOperand("stack deallocation exceeds immediate range")
                })?;
                self.code.emit(|e| e.add_imm(E, E, imm, false))?;
                return self.branch_to_label(target);
            }
        }
        self.move_(src, dst)?;
        self.call_last(target, deallocate)
    }

    // `a.b(resolve_beam_label(CallTarget, disp128MB)); mark_unreachable();` of
    // instr_call.cpp:95-96,108-109 (emit_move_call_last).
    fn branch_to_label(&mut self, target: u32) -> Result<(), ModuleError> {
        crate::emit_validate_native_cursor(&mut self.code)?;
        let target = self.label(target);
        self.code.b(target)?;
        self.code.mark_unreachable();
        Ok(())
    }

    /// Loads the `Export` of the import-table entry `index` through a patch slot the finalize
    /// fills.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:971 (`imports[index].patches`
    // of a moved import), OTP-29.1.1.
    fn load_import(&mut self, dst: Gpr, index: u32) -> Result<(), ModuleError> {
        if let Some(relocation) =
            self.code
                .ldr_patched_constant(dst, Type::Export as u8, u64::from(index))?
        {
            self.imports.entry(index).or_default().push(relocation);
        }
        Ok(())
    }

    /// Dispatches through the address word of the `Export` of import `index`.
    ///
    /// Port of erts/emulator/beam/jit/arm/instr_call.cpp:150-164 (emit_i_call_ext,
    /// emit_i_call_ext_only), OTP-29.1.1: the export is loaded into ARG1 (`x0`), its address
    /// for the active code index is called or branched to, and nothing else is set up. The
    /// export trampoline and the other fragments between caller and callee take what they need
    /// from `x30`, which for a non-tail call is the return address (erts keeps it in the stack
    /// frame pushed by the trampoline) and for a tail call the caller's continuation.
    pub fn dispatch_import(&mut self, import: u32, tail: bool) -> Result<(), ModuleError> {
        self.load_import(Gpr::x(0), import)?;
        if tail {
            self.emit_leave_frame()?;
        }
        self.code.emit(|e| {
            // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:388-403
            // (emit_setup_dispatchable_call), OTP-29.1.1.
            if tail {
                e.ldr_regoff(SUPER_TMP, Gpr::x(0), Gpr::x(24), 3)?;
                e.br(SUPER_TMP)
            } else {
                e.ldr_regoff(TMP1, Gpr::x(0), Gpr::x(24), 3)?;
                e.blr(TMP1)
            }
        })?;
        if tail {
            // instr_call.cpp:163 (emit_i_call_ext_only).
            self.code.mark_unreachable();
        }
        Ok(())
    }

    /// Dispatches a light BIF without manufacturing an Erlang stack frame.
    ///
    /// Port of erts/emulator/beam/jit/arm/instr_bif.cpp:595-610 (emit_call_light_bif), OTP-29.1.1.
    /// The reduction check, the error pc and the trap continuation live in the shared
    /// fragment, the same place as `call_light_bif_shared`. ARG3 is the entry, ARG4 the
    /// export and ARG8 the BIF. The export is the one of import `import`.
    pub fn dispatch_light_bif(
        &mut self,
        fragment: usize,
        import: u32,
        bif: usize,
    ) -> Result<(), ModuleError> {
        self.light_bif_call(fragment, bif, |this| this.load_import(Gpr::x(3), import))
    }

    /// `dispatch_light_bif` for a call whose export is a fixed address, not an import
    /// (`BIF_TRAP_EXPORT(BIF_send_2)` of `send`).
    pub(super) fn dispatch_light_bif_export(
        &mut self,
        fragment: usize,
        export: usize,
        bif: usize,
    ) -> Result<(), ModuleError> {
        self.light_bif_call(fragment, bif, |this| {
            this.code.ldr_literal(Gpr::x(3), export as u64)?;
            Ok(())
        })
    }

    fn light_bif_call(
        &mut self,
        fragment: usize,
        bif: usize,
        load_export: impl FnOnce(&mut Self) -> Result<(), ModuleError>,
    ) -> Result<(), ModuleError> {
        let entry = self.code.new_label();
        self.code.bind(entry)?;
        // ARG4 = export and ARG8 = BIF, from the literal pool. ARG3 = this entry (the address
        // a yield resumes at).
        load_export(self)?;
        if bif != 0 {
            self.code.ldr_literal(Gpr::x(7), bif as u64)?;
        }
        self.code.adr(Gpr::x(2), entry)?;
        // One module-local veneer per fragment. `x30` is the next instruction.
        self.fragment_call(fragment)
    }

    /// Reads a process-dictionary value through the process runtime.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:319-329 (`emit_i_get`), OTP-29.1.1.
    // `emit_enter_runtime<>()` is an empty update set: `get/1` does not allocate, so
    // HTOP, E, FCALLS and the callee-saved X cache are not stored or reloaded.
    pub fn emit_process_dictionary_get(
        &mut self,
        source: ArgVal,
        destination: ArgVal,
        helper: usize,
    ) -> Result<(), ModuleError> {
        self.mov_arg_to_reg(Gpr::x(1), source)?;
        crate::emit_enter_runtime(&mut self.code, 6, crate::Update::NONE)?;
        self.code.emit(|e| e.mov_reg(Gpr::x(0), C_P))?;
        self.fragment_call(helper)?;
        crate::emit_leave_runtime(&mut self.code, 6, crate::Update::NONE)?;
        self.store_register(destination, Gpr::x(0))
    }

    /// Emits one OTP function or line coverage update.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:3172 (`emit_coverage`), OTP-29.1.1.
    pub fn emit_coverage(&mut self, address: usize, flags: bool) -> Result<(), ModuleError> {
        let address_reg = Gpr::x(8);
        let value_reg = Gpr::x(9);
        self.code
            .emit(|encoder| encoder.mov_const(address_reg, address as u64))?;
        if flags {
            if address & 0xff != 0 {
                self.code
                    .emit(|encoder| encoder.strb_uoff(address_reg, address_reg, 0))?;
            } else {
                self.code.emit(|encoder| encoder.mov_const(value_reg, 1))?;
                self.code
                    .emit(|encoder| encoder.strb_uoff(value_reg, address_reg, 0))?;
            }
        } else if self.coverage_lse {
            self.code.emit(|encoder| encoder.mov_const(value_reg, 1))?;
            self.code
                .emit(|encoder| encoder.ldaddal(value_reg, value_reg, address_reg))?;
        } else {
            let retry = self.code.new_label();
            self.code.bind(retry)?;
            self.code
                .emit(|encoder| encoder.ldaxr(value_reg, address_reg))?;
            self.code
                .emit(|encoder| encoder.add_imm(value_reg, value_reg, 1, false))?;
            self.code
                .emit(|encoder| encoder.stlxr(Gpr::w(10), value_reg, address_reg))?;
            self.code.cbnz(Gpr::w(10), retry)?;
        }
        Ok(())
    }

    /// `erlang:yield/0`: `true` in XREG0, then a context switch through `dispatch_return`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:3121-3124 (emit_i_yield),
    // OTP-29.1.1.
    pub fn emit_i_yield(&mut self) -> Result<(), ModuleError> {
        let true_word = arinsal_term::Term::atom(arinsal_term::atoms::TRUE).tagged_word();
        self.code.emit(|e| e.mov_const(XREGS[0], true_word))?;
        self.fragment_call(self.ga(GlobalLabels::DispatchReturn))
    }

    /// `erlang:hibernate/0`: `erts_hibernate` shrinks the process, then it schedules out
    /// through `dispatch_return` and resumes after the instruction with `ok` in XREG0.
    // Port of erts/emulator/beam/jit/arm/instr_trace.cpp:222-239 (emit_i_hibernate),
    // OTP-29.1.1.
    pub fn emit_i_hibernate(&mut self) -> Result<(), ModuleError> {
        let update = crate::Update::REDUCTIONS
            .union(crate::Update::HEAP)
            .union(crate::Update::STACK);
        crate::emit_enter_runtime(&mut self.code, 0, update)?;
        let hibernate = crate::rt::addr(crate::raw::erts_hibernate as *const ()) as u64;
        self.code.emit(|e| {
            e.mov_reg(Gpr::x(0), C_P)?;
            crate::arm::beam_asm::load_x_reg_array(e, Gpr::x(1))?;
            e.mov_const(Gpr::x(2), 0)?;
            e.mov_const(Gpr::x(17), hibernate)?;
            e.blr(Gpr::x(17))
        })?;
        crate::emit_leave_runtime(&mut self.code, 0, update)?;
        let ok = arinsal_term::Term::atom(arinsal_term::atoms::OK).tagged_word();
        self.code.emit(|e| {
            e.ldr_uoff(Gpr::w(9), C_P, process::FLAGS as u32)?;
            e.and_imm(
                Gpr::w(9),
                Gpr::w(9),
                u64::from(!arinsal_term::pflags::F_HIBERNATE_SCHED),
            )?;
            e.str_uoff(Gpr::w(9), C_P, process::FLAGS as u32)?;
            e.mov_const(XREGS[0], ok)
        })?;
        self.fragment_call(self.ga(GlobalLabels::DispatchReturn))
    }

    /// Emits a local tail call without pushing another continuation.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:118-123, OTP-29.1.1
    pub fn call_only(&mut self, target: u32) -> Result<(), ModuleError> {
        crate::emit_validate_native_cursor(&mut self.code)?;
        self.emit_leave_frame()?;
        let target = self.label(target);
        self.code.b(target)?;
        self.code.mark_unreachable();
        Ok(())
    }

    /// Emits an unconditional local branch without changing frame or reduction state.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1127-1129, OTP-29.1.1
    pub fn jump(&mut self, target: u32) -> Result<(), ModuleError> {
        let target = self.label(target);
        self.code.b(target)?;
        self.code.mark_unreachable();
        Ok(())
    }

    /// Branches to a module label when an X register contains zero.
    pub fn branch_if_zero(&mut self, reg: ArgVal, target: u32) -> Result<(), ModuleError> {
        let ArgVal {
            ty: Type::XReg,
            val: index,
        } = reg.untyped()
        else {
            return Err(ModuleError::InvalidOperand("CBZ requires X register"));
        };
        if index >= 6 {
            return Err(ModuleError::InvalidOperand(
                "X register index must be below 6",
            ));
        }
        let label = self.label(target);
        self.code.cbz(XREGS[index as usize], label)?;
        Ok(())
    }

    /// Branches to a module label when the supplied hardware register is zero.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1127-1129, OTP-29.1.1.
    pub fn branch_if_zero_register(&mut self, reg: Gpr, target: u32) -> Result<(), ModuleError> {
        let label = self.label(target);
        self.code.cbz(reg, label)?;
        Ok(())
    }

    /// Branches when the immediately preceding comparison guard failed.
    ///
    /// Comparison guards use x10 for their predicate so their X-register
    /// operands remain available on the failure edge.
    pub fn branch_if_guard_false(&mut self, target: u32) -> Result<(), ModuleError> {
        let label = self.label(target);
        self.code.cbz(Gpr::x(10), label)?;
        Ok(())
    }

    /// Emits the standard BEAM return and reduction accounting fragment.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:30-66 (emit_dispatch_return,
    // emit_return), OTP-29.1.1.
    pub fn return_(&mut self) -> Result<(), ModuleError> {
        self.emit_return_do(false)
    }

    /// `emit_return_do(set_I)`: pops the continuation and returns through
    /// `emit_dispatch_return`; `set_I` also stores it in `c_p->i`.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:38-66 (emit_dispatch_return,
    // emit_return_do), OTP-29.1.1.
    pub fn emit_return_do(&mut self, set_i: bool) -> Result<(), ModuleError> {
        crate::emit_validate_native_cursor(&mut self.code)?;
        self.emit_leave_frame()?;
        if set_i || arinsal_alloc::erts_alcu_enable_code_atags() {
            // See emit_i_test_yield.
            self.code
                .emit(|e| e.str_uoff(Gpr::x(30), C_P, process::I as u32))?;
        }
        // The reduction test stays in module code (a shared fragment cost dialyzer dearly).
        self.code.emit(|e| e.subs_imm(FCALLS, FCALLS, 1, false))?;
        self.fragment_branch_cond(Cond::Mi, self.ga(GlobalLabels::DispatchReturn))?;
        self.code.emit(|e| e.ret(Gpr::x(30)))?;
        self.code.mark_unreachable();
        Ok(())
    }

    /// Emits a deallocation followed by the standard return.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:223-230 and instr_call.cpp:45-68, OTP-29.1.1
    pub fn deallocate_return(&mut self, words: u32) -> Result<(), ModuleError> {
        self.deallocate(words)?;
        self.return_()
    }

    /// Moves a value, deallocates the frame, and returns to the saved continuation.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:79-115, OTP-29.1.1
    pub fn move_deallocate_return(
        &mut self,
        src: ArgVal,
        dst: ArgVal,
        words: u32,
    ) -> Result<(), ModuleError> {
        self.move_(src, dst)?;
        self.deallocate_return(words)
    }

    /// Reserves stack words for a Y frame and initializes them to nil.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:218-221, OTP-29.1.1
    pub fn allocate(&mut self, words: u32, _live: u32) -> Result<(), ModuleError> {
        if words != 0 {
            let bytes = words
                .checked_mul(8)
                .ok_or(ModuleError::InvalidOperand("stack allocation overflow"))?;
            // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:738-758 (sub), OTP-29.1.1.
            if bytes < (1 << 24) {
                let low = (bytes & 0xfff) as u16;
                let high = (bytes >> 12) as u16;
                if low != 0 {
                    self.code.emit(|e| e.sub_imm(E, E, low, false))?;
                }
                if high != 0 {
                    self.code.emit(|e| e.sub_imm(E, E, high, true))?;
                }
            } else {
                self.code.emit(|e| {
                    e.mov_const(SUPER_TMP, u64::from(bytes))?;
                    e.sub_reg(E, E, SUPER_TMP, Shift::Lsl, 0)
                })?;
            }
        }
        Ok(())
    }

    /// Checks stack and heap space before reserving a Y frame.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:218-221, OTP-29.1.1.
    pub fn allocate_checked(&mut self, words: u32, live: u32) -> Result<(), ModuleError> {
        self.emit_stack_check(words, live)?;
        self.allocate(words, live)
    }

    /// Stack allocation variant with explicit nil initialization.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:218-221, OTP-29.1.1
    pub fn allocate_zero(&mut self, words: u32, _live: u32) -> Result<(), ModuleError> {
        self.allocate(words, 0)?;
        self.init_yregs(0, words)
    }

    /// Checks stack and heap space before reserving and initializing a Y frame.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:218-221, OTP-29.1.1.
    pub fn allocate_zero_checked(&mut self, words: u32, live: u32) -> Result<(), ModuleError> {
        self.emit_stack_check(words, live)?;
        self.allocate_zero(words, live)
    }

    /// Releases stack words.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:223-230, OTP-29.1.1
    pub fn deallocate(&mut self, words: u32) -> Result<(), ModuleError> {
        if words != 0 {
            let bytes = words
                .checked_mul(8)
                .ok_or(ModuleError::InvalidOperand("stack deallocation overflow"))?;
            // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:760-780 (add), OTP-29.1.1.
            if bytes < (1 << 24) {
                let low = (bytes & 0xfff) as u16;
                let high = (bytes >> 12) as u16;
                if low != 0 {
                    self.code.emit(|e| e.add_imm(E, E, low, false))?;
                }
                if high != 0 {
                    self.code.emit(|e| e.add_imm(E, E, high, true))?;
                }
            } else {
                self.code.emit(|e| {
                    e.mov_const(SUPER_TMP, u64::from(bytes))?;
                    e.add_reg(E, E, SUPER_TMP, Shift::Lsl, 0)
                })?;
            }
        }
        Ok(())
    }

    /// Removes words from the top of a frame by advancing the stack cursor.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:511-514 (emit_trim), OTP-29.1.1.
    pub fn trim(&mut self, words: u32, _remaining: u32) -> Result<(), ModuleError> {
        self.trim_preserve_cache(words)
    }

    /// `move` fused with a trim: a post-index `ldr` when the source is Y0, a pre-index `str`
    /// when the destination is the first slot that survives the trim.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:559-600 (emit_move_trim), OTP-29.1.1.
    pub fn move_trim(&mut self, src: ArgVal, dst: ArgVal, words: u32) -> Result<(), ModuleError> {
        let trim = words
            .checked_mul(8)
            .and_then(|bytes| i16::try_from(bytes).ok())
            .filter(|bytes| *bytes < 256);
        if let (
            ArgVal {
                ty: Type::YReg,
                val: 0,
            },
            Some(trim),
        ) = (src.untyped(), trim)
            && let Some(trimmed) = dst.trimmed(words)
        {
            let to = self.pair_destination(trimmed, Gpr::x(8))?;
            self.code.emit(|e| e.ldr_post(to.reg, E, trim))?;
            return self.flush_var(to);
        }
        if let (
            ArgVal {
                ty: Type::YReg,
                val: index,
            },
            Some(trim),
        ) = (dst, trim)
            && index == u64::from(words)
        {
            let value = self.source_reg_into(src, Gpr::x(8))?;
            self.code.emit(|e| e.str_pre(value, E, trim))?;
            return Ok(());
        }
        self.move_(src, dst)?;
        self.trim_preserve_cache(words)
    }

    /// Two Y moves fused with a trim: one `ldp` (post-index when the sources start at Y0) and a
    /// pre-index `str` when a destination is the first slot that survives the trim.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:521-557 (emit_move_two_trim),
    // OTP-29.1.1.
    pub fn move_two_trim(
        &mut self,
        src1: u32,
        dst1: ArgVal,
        src2: u32,
        dst2: ArgVal,
        words: u32,
    ) -> Result<(), ModuleError> {
        let trim = words
            .checked_mul(8)
            .and_then(|bytes| i16::try_from(bytes).ok())
            .filter(|bytes| *bytes < 256);
        if src2 != src1 + 1 {
            self.emit_store_two_values(ArgVal::yreg(src1), dst1, ArgVal::yreg(src2), dst2)?;
            return self.trim_preserve_cache(words);
        }
        let first = self.pair_destination(dst1, Gpr::x(8))?;
        let second = self.pair_destination(dst2, Gpr::x(9))?;
        if src1 == 0
            && let Some(trim) = trim
            && let (Some(trimmed1), Some(trimmed2)) = (dst1.trimmed(words), dst2.trimmed(words))
        {
            self.code
                .emit(|e| e.ldp_post(first.reg, second.reg, E, trim))?;
            let first = self.pair_destination(trimmed1, Gpr::x(8))?;
            let second = self.pair_destination(trimmed2, Gpr::x(9))?;
            return self.flush_vars(first, second);
        }
        self.safe_ldp(first.reg, second.reg, E, src1 * 8)?;
        if let (
            ArgVal {
                ty: Type::YReg,
                val: index,
            },
            Some(trim),
        ) = (dst1, trim)
            && index == u64::from(words)
        {
            self.flush_var(second)?;
            self.code.emit(|e| e.str_pre(first.reg, E, trim))?;
        } else if let (
            ArgVal {
                ty: Type::YReg,
                val: index,
            },
            Some(trim),
        ) = (dst2, trim)
            && index == u64::from(words)
        {
            self.flush_var(first)?;
            self.code.emit(|e| e.str_pre(second.reg, E, trim))?;
        } else {
            self.flush_vars(first, second)?;
            self.trim_preserve_cache(words)?;
        }
        Ok(())
    }

    /// Initializes `count` consecutive Y slots starting at `first`.
    pub fn init_yregs(&mut self, first: u32, count: u32) -> Result<(), ModuleError> {
        let registers: Vec<u32> = (first..first.saturating_add(count)).collect();
        self.init_yregs_list(&registers)
    }

    /// Initializes Y slots: runs of four or more slots with vector stores of the all-ones
    /// word, shorter runs with `stp` and `str` of the nil immediate.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:424-508 (emit_init_yregs), OTP-29.1.1.
    pub fn init_yregs_list(&mut self, registers: &[u32]) -> Result<(), ModuleError> {
        const MAX_LDP_STP_DISPLACEMENT: u32 = 0x3f;
        const MAX_LDUR_STUR_DISPLACEMENT: u32 = 0xff;
        let nil = Gpr::x(8);
        let vector = VecReg(0);
        let mut x_initialized = false;
        let mut q_initialized = false;
        let mut index = 0;
        while index < registers.len() {
            let mut first_y = registers[index];
            let mut slots = 1u32;
            while index + (slots as usize) < registers.len() {
                if first_y + slots != registers[index + slots as usize] {
                    break;
                }
                slots += 1;
            }
            index += slots as usize;
            while slots >= 4 && first_y.is_multiple_of(2) && first_y <= 2 * MAX_LDP_STP_DISPLACEMENT
            {
                if !q_initialized {
                    self.code.emit(|e| e.movi_2d(vector, u64::MAX))?;
                    q_initialized = true;
                }
                let offset = first_y_offset(first_y)?;
                self.code
                    .emit(|e| e.stp_q(vector, vector, E, offset as i16))?;
                first_y += 4;
                slots -= 4;
            }
            while slots >= 2
                && q_initialized
                && (first_y.is_multiple_of(2) || first_y * 8 <= MAX_LDUR_STUR_DISPLACEMENT)
            {
                let offset = first_y_offset(first_y)?;
                if offset % 16 == 0 && offset / 16 <= 0xfff {
                    self.code.emit(|e| e.str_q_uoff(vector, E, offset))?;
                } else {
                    self.code.emit(|e| e.stur_q(vector, E, offset as i16))?;
                }
                first_y += 2;
                slots -= 2;
            }
            while slots >= 2 {
                if !x_initialized {
                    self.mov_value(nil, 0x3b)?;
                    x_initialized = true;
                }
                let offset = first_y_offset(first_y)?;
                if first_y <= MAX_LDP_STP_DISPLACEMENT {
                    self.code.emit(|e| e.stp(nil, nil, E, offset as i16))?;
                    first_y += 2;
                    slots -= 2;
                } else {
                    self.code.emit(|e| e.str_uoff(nil, E, offset))?;
                    first_y += 1;
                    slots -= 1;
                }
            }
            if slots == 1 {
                let offset = first_y_offset(first_y)?;
                if q_initialized {
                    self.code.emit(|e| e.str_d_uoff(vector, E, offset))?;
                } else {
                    if !x_initialized {
                        self.mov_value(nil, 0x3b)?;
                        x_initialized = true;
                    }
                    self.code.emit(|e| e.str_uoff(nil, E, offset))?;
                }
            }
        }
        Ok(())
    }

    /// Moves a typed value between X registers, Y slots, and immediates.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:760-780, OTP-29.1.1
    pub fn move_(&mut self, src: ArgVal, dst: ArgVal) -> Result<(), ModuleError> {
        match dst {
            ArgVal {
                ty: Type::XReg,
                val: i,
            } if i < 6 => {
                let to = XREGS[i as usize];
                let from = self.source_reg_into(src, to)?;
                if from != to {
                    self.preserve_cache(&[to], |this| {
                        this.code.emit(|e| e.mov_reg(to, from))?;
                        Ok(())
                    })?;
                }
                self.cache_invalidate_reg(to);
                Ok(())
            }
            ArgVal { ty: Type::YReg, .. } | ArgVal { ty: Type::XReg, .. } => {
                let from = self.source_reg_into(src, SUPER_TMP)?;
                self.store_operand(dst, from)
            }
            _ => Err(ModuleError::InvalidOperand("destination must be X or Y")),
        }
    }

    /// Loads any source operand (cached X, X array, Y, immediate, literal, export or label)
    /// into `dst`.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1757-1762 (mov_arg(Gp, ArgVal)), OTP-29.1.1.
    pub fn mov_arg_to_reg(&mut self, dst: Gpr, src: ArgVal) -> Result<(), ModuleError> {
        let reg = self.source_reg_into(src, dst)?;
        if reg != dst {
            self.code.emit(|e| e.mov_reg(dst, reg))?;
        }
        Ok(())
    }

    /// Stores `src` into a register operand (cached X, X array or Y).
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1764-1767 (mov_arg(ArgVal, Gp)), OTP-29.1.1.
    pub fn mov_reg_to_arg(&mut self, dst: ArgVal, src: Gpr) -> Result<(), ModuleError> {
        self.store_operand(dst, src)
    }

    /// Parallel move of two values: both sources are read before either destination is
    /// written (`load_two_xregs x10 x11 x11 x0` must read the old X11).
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:602-630 (emit_store_two_values,
    // emit_load_two_xregs), OTP-29.1.1.
    pub fn emit_store_two_values(
        &mut self,
        src1: ArgVal,
        dst1: ArgVal,
        src2: ArgVal,
        dst2: ArgVal,
    ) -> Result<(), ModuleError> {
        if !is_register_backed(dst1)
            && matches!(
                dst1,
                ArgVal { ty: Type::YReg, .. } | ArgVal { ty: Type::XReg, .. }
            )
            && !is_register_backed(dst2)
            && matches!(
                dst2,
                ArgVal { ty: Type::YReg, .. } | ArgVal { ty: Type::XReg, .. }
            )
        {
            let (first, second) = self.load_two_sources(src1, Gpr::x(8), src2, Gpr::x(9))?;
            let first = PairVar {
                reg: first,
                slot: Some(dst1),
            };
            let second = PairVar {
                reg: second,
                slot: Some(dst2),
            };
            return self.flush_vars(first, second);
        }
        self.mov_arg_to_reg(TMP, src1)?;
        self.mov_arg_to_reg(Gpr::x(10), src2)?;
        self.store_operand(dst1, TMP)?;
        self.store_operand(dst2, Gpr::x(10))
    }

    /// Picks the register a destination is computed in: the register itself for a
    /// register-backed X register, `tmp` for one that lives in memory.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1482-1493 (init_destination), OTP-29.1.1.
    pub(super) fn pair_destination(&self, dst: ArgVal, tmp: Gpr) -> Result<PairVar, ModuleError> {
        match dst {
            ArgVal {
                ty: Type::XReg,
                val: i,
            } if i < 6 => Ok(PairVar {
                reg: XREGS[i as usize],
                slot: None,
            }),
            ArgVal { ty: Type::YReg, .. } | ArgVal { ty: Type::XReg, .. } => Ok(PairVar {
                reg: tmp,
                slot: Some(dst),
            }),
            _ => Err(ModuleError::InvalidOperand(
                "destination must be an X or Y register",
            )),
        }
    }

    /// Writes a destination back to memory when it does not live in a register.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1667-1673 (flush_var), OTP-29.1.1.
    pub(super) fn flush_var(&mut self, var: PairVar) -> Result<(), ModuleError> {
        if let Some(slot) = var.slot {
            self.store_operand(slot, var.reg)?;
        } else {
            self.cache_invalidate_reg(var.reg);
        }
        Ok(())
    }

    /// Writes two destinations back to memory, as one `stp` when their slots are adjacent.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1696-1714 (flush_vars), OTP-29.1.1.
    pub(super) fn flush_vars(
        &mut self,
        first: PairVar,
        second: PairVar,
    ) -> Result<(), ModuleError> {
        if let (Some(slot1), Some(slot2)) = (first.slot, second.slot)
            && let (Some((base1, offset1)), Some((base2, offset2))) =
                (memory_slot(slot1), memory_slot(slot2))
            && base1 == base2
        {
            if offset1 + 8 == offset2 {
                return self.stp_cache(first.reg, second.reg, base1, offset1);
            } else if offset1 == offset2 + 8 {
                return self.stp_cache(second.reg, first.reg, base1, offset2);
            }
        }
        self.flush_var(first)?;
        self.flush_var(second)
    }

    /// Materializes a byte address beyond the load/store displacement range.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1809-1826,1872-1896, OTP-29.1.1.
    fn far_address(&mut self, base: Gpr, offset: u32) -> Result<Gpr, ModuleError> {
        self.add(SUPER_TMP, base, u64::from(offset))?;
        Ok(SUPER_TMP)
    }

    /// Adds a nonnegative immediate with the ARM assembler's split displacement encoding.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:760-780, OTP-29.1.1.
    pub(super) fn add(&mut self, to: Gpr, src: Gpr, value: u64) -> Result<(), ModuleError> {
        let mut src = src;
        if value == 0 {
            if to != src {
                self.code.emit(|e| e.mov_reg(to, src))?;
            }
        } else if value < (1 << 24) {
            let low = (value & 0xfff) as u16;
            let high = (value >> 12) as u16;
            if low != 0 {
                self.code.emit(|e| e.add_imm(to, src, low, false))?;
                src = to;
            }
            if high != 0 {
                self.code.emit(|e| e.add_imm(to, src, high, true))?;
            }
        } else {
            self.code.emit(|e| {
                e.mov_const(SUPER_TMP, value)?;
                e.add_reg(to, src, SUPER_TMP, Shift::Lsl, 0)
            })?;
        }
        Ok(())
    }

    /// Loads two consecutive words, as one `ldp` when the offset is in its range.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1872-1896 (safe_ldp), OTP-29.1.1.
    pub(super) fn safe_ldp(
        &mut self,
        first: Gpr,
        second: Gpr,
        base: Gpr,
        offset: u32,
    ) -> Result<(), ModuleError> {
        if offset <= 8 * 0x3F {
            self.preserve_cache(&[first, second], |this| {
                this.code
                    .emit(|e| e.ldp(first, second, base, offset as i16))?;
                Ok(())
            })?;
        } else if offset < 8 * 0xFFF {
            self.code.emit(|e| {
                e.ldr_uoff(first, base, offset)?;
                e.ldr_uoff(second, base, offset + 8)
            })?;
        } else {
            let address = self.far_address(base, offset)?;
            self.code.emit(|e| e.ldp(first, second, address, 0))?;
        }
        Ok(())
    }

    /// Stores two consecutive words, as one `stp` when the offset is in its range.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1809-1826 (safe_stp), OTP-29.1.1.
    pub(super) fn safe_stp(
        &mut self,
        first: Gpr,
        second: Gpr,
        base: Gpr,
        offset: u32,
    ) -> Result<(), ModuleError> {
        if offset <= 8 * 0x3F {
            self.code
                .emit(|e| e.stp(first, second, base, offset as i16))?;
        } else if offset < 8 * 0xFFF {
            self.code.emit(|e| {
                e.str_uoff(first, base, offset)?;
                e.str_uoff(second, base, offset + 8)
            })?;
        } else {
            let address = self.far_address(base, offset)?;
            self.code.emit(|e| e.stp(first, second, address, 0))?;
        }
        Ok(())
    }

    /// Loads two consecutive memory words into two distinct X registers with one `ldp`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:616-630 (emit_load_two_xregs),
    // OTP-29.1.1.
    pub fn emit_load_two_xregs(
        &mut self,
        src1: ArgVal,
        dst1: ArgVal,
        src2: ArgVal,
        dst2: ArgVal,
    ) -> Result<(), ModuleError> {
        let (Some((base, offset)), Some((base2, offset2))) = (memory_slot(src1), memory_slot(src2))
        else {
            return Err(ModuleError::InvalidOperand(
                "load_two_xregs sources must be memory words",
            ));
        };
        if base != base2 || offset + 8 != offset2 {
            return Err(ModuleError::InvalidOperand(
                "load_two_xregs sources must be consecutive",
            ));
        }
        let first = self.pair_destination(dst1, TMP)?;
        let second = self.pair_destination(dst2, Gpr::x(10))?;
        self.safe_ldp(first.reg, second.reg, base, offset)?;
        self.flush_vars(first, second)
    }

    /// Loads an operand into any register: the cached register of a memory operand when the
    /// cache holds it and the emitter does not write that register (`avoid`), otherwise `tmp`.
    ///
    /// The result must be consumed without writing a register outside `avoid` first.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1575-1584 (load_source without a tmp),
    // OTP-29.1.1.
    pub(super) fn load_source_any(
        &mut self,
        src: ArgVal,
        tmp: Gpr,
        avoid: &[Gpr],
    ) -> Result<Gpr, ModuleError> {
        if let Some((base, offset)) = memory_slot(src) {
            let slot = crate::regcache::Slot { base, offset };
            if let Some(reg) = self.cache_find(slot)
                && !avoid.contains(&reg)
            {
                self.ldr_cached(reg, slot)?;
                return Ok(reg);
            }
        }
        self.source_reg_into(src, tmp)
    }

    /// Loads an immediate term the way `load_source` does: a value that fits 32 bits (signed or
    /// unsigned) is a `mov`, anything else is an `ldr` from the literal pool. The register cache
    /// survives except for `dst`.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1498-1553 (load_source for literals,
    // immediates and words), OTP-29.1.1.
    pub(super) fn mov_value(&mut self, dst: Gpr, value: u64) -> Result<(), ModuleError> {
        let fits = i32::try_from(value as i64).is_ok() || u32::try_from(value).is_ok();
        if !fits {
            self.preserve_cache(&[dst], |this| Ok(this.code.ldr_literal(dst, value)?))
        } else {
            self.preserve_cache(&[dst], |this| {
                this.code.emit(|e| e.mov_const(dst, value))?;
                Ok(())
            })
        }
    }

    /// Loads two operands into `tmp1` and `tmp2`, with one `ldp` when both live in consecutive
    /// memory slots, in either order.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1586-1604 (load_sources), OTP-29.1.1.
    pub(super) fn load_two_sources(
        &mut self,
        src1: ArgVal,
        tmp1: Gpr,
        src2: ArgVal,
        tmp2: Gpr,
    ) -> Result<(Gpr, Gpr), ModuleError> {
        if let (Some((base1, offset1)), Some((base2, offset2))) =
            (memory_slot(src1), memory_slot(src2))
            && base1 == base2
        {
            if offset1 + 8 == offset2 {
                self.safe_ldp(tmp1, tmp2, base1, offset1)?;
                return Ok((tmp1, tmp2));
            } else if offset2 + 8 == offset1 {
                self.safe_ldp(tmp2, tmp1, base1, offset2)?;
                return Ok((tmp1, tmp2));
            }
        }
        let first = self.source_reg_into(src1, tmp1)?;
        let second = self.source_reg_into(src2, tmp2)?;
        Ok((first, second))
    }

    pub(super) fn source_reg(&mut self, src: ArgVal) -> Result<Gpr, ModuleError> {
        self.source_reg_into(src, TMP)
    }

    /// Calls the process-wide `garbage_collect` fragment.
    ///
    /// ARG3 (x2) holds `HTOP` plus the bytes the check needed, ARG4 (x3) the live X count.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:150-157 (emit_gc_test:
    // `fragment_call(ga->get_garbage_collect())`), OTP-29.1.1.
    pub(super) fn gc_fragment_call(&mut self) -> Result<(), ModuleError> {
        let garbage_collect = self.ga(GlobalLabels::GarbageCollect);
        if garbage_collect == 0 {
            return Err(ModuleError::InvalidOperand(
                "heap check needs the process-wide garbage_collect fragment",
            ));
        }
        self.fragment_call(garbage_collect)
    }

    /// Emits a direct call to a module-local stub for a process-wide executable fragment.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1440-1454 and
    // beam_asm_module.cpp:596-603,724-732 (fragment_call / resolve_fragment), OTP-29.1.1.
    pub(super) fn fragment_call(&mut self, target: usize) -> Result<(), ModuleError> {
        let label = self.fragment_label(target);
        self.code.bl(label)?;
        Ok(())
    }

    /// Like [`Self::source_reg`], but materializes memory and immediate operands in `scratch`
    /// so that two operands can be live at once.
    pub(super) fn source_reg_into(
        &mut self,
        src: ArgVal,
        scratch: Gpr,
    ) -> Result<Gpr, ModuleError> {
        match src {
            ArgVal {
                ty: Type::XReg,
                val: i,
            } if i as u32 & REG_MASK < 6 => Ok(XREGS[(i as u32 & REG_MASK) as usize]),
            // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:252-259
            // (getXRef), OTP-29.1.1.
            ArgVal {
                ty: Type::XReg,
                val: i,
            } => {
                let offset = crate::arm::beam_asm::x_ref(i as u32 & REG_MASK);
                self.ldr_cached(
                    scratch,
                    crate::regcache::Slot {
                        base: SCHEDULER_REGS,
                        offset,
                    },
                )?;
                Ok(scratch)
            }
            ArgVal {
                ty: Type::YReg,
                val: i,
            } => {
                let offset = (i as u32 & REG_MASK) * 8;
                self.ldr_cached(scratch, crate::regcache::Slot { base: E, offset })?;
                Ok(scratch)
            }
            // `mov_arg`: `isImmed()` and `isWord()` are both `mov_imm`.
            ArgVal {
                ty: Type::Immediate | Type::Word,
                val: v,
            } => {
                self.mov_value(scratch, v)?;
                Ok(scratch)
            }
            ArgVal {
                ty: Type::Literal,
                val: index,
            } => {
                self.load_literal(scratch, index as i64)?;
                Ok(scratch)
            }
            // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:955-958, OTP-29.1.1.
            ArgVal {
                ty: Type::BytePtr,
                val: index,
            } => {
                self.preserve_cache(&[scratch], |this| {
                    if let Some(relocation) =
                        this.code
                            .ldr_patched_constant(scratch, Type::BytePtr as u8, index)?
                    {
                        this.strings.push((index, relocation));
                    }
                    Ok(())
                })?;
                Ok(scratch)
            }
            ArgVal {
                ty: Type::Export,
                val: v,
            } => {
                self.code.emit(|e| e.mov_const(scratch, v))?;
                Ok(scratch)
            }
            ArgVal {
                ty: Type::Label,
                val: id,
            } => {
                let label = self.label(id as u32);
                self.code.adr(scratch, label)?;
                Ok(scratch)
            }
            _ => Err(ModuleError::InvalidOperand("invalid move source")),
        }
    }

    /// Calls a C runtime hook with the process pointer in x0 and published BeamAsm state.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:459-601, OTP-29.1.1
    /// Leaves the current instruction through `fail`, or raises `error:badarg` when there is
    /// no failure label.
    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp (emit_raise_badarg / fail label), OTP-29.1.1.
    /// `mfa` is the guard BIF the raise names (`emit_raise_exception(&mfa)`); it is unused when
    /// `fail` is a label.
    pub(super) fn emit_guard_fail(&mut self, fail: u32, mfa: usize) -> Result<(), ModuleError> {
        if fail != 0 {
            let label = self.label(fail);
            self.code.b(label)?;
            return Ok(());
        }
        let badarg = arinsal_term::Term::atom(
            arinsal_term::global_atoms()
                .intern("badarg")
                .map_err(|_| ModuleError::InvalidOperand("badarg atom"))?,
        )
        .tagged_word();
        self.code.emit(|e| {
            e.mov_const(Gpr::x(9), crate::exc::EXC_BADARG)?;
            e.str_uoff(Gpr::x(9), C_P, process::FREASON as u32)?;
            e.mov_const(Gpr::x(9), badarg)?;
            e.str_uoff(Gpr::x(9), C_P, process::FVALUE as u32)
        })?;
        self.branch_error_with_mfa(mfa)
    }

    /// The label of the shared slow-path fragment calling `helper` with operation `op`
    /// (ARG2 = left, ARG3 = right, result in ARG1, pending exception flag in x9), created on
    /// first use and emitted by `finalize`.
    // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:114-143 (emit_plus_body_shared and
    // the other *_body_shared fragments), OTP-29.1.1
    /// `init_destination`: the cached register of an X destination, otherwise `scratch`.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1479-1491, OTP-29.1.1.
    pub(super) fn init_destination(&self, dst: ArgVal, scratch: Gpr) -> Gpr {
        match dst {
            ArgVal {
                ty: Type::XReg,
                val: i,
            } if i < 6 => XREGS[i as usize],
            _ => scratch,
        }
    }

    /// `emit_raise_exception()`: the return address of the fragment call is the error address.
    // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:239-254
    // (BeamModuleAssembler::emit_raise_exception), OTP-29.1.1.
    pub(super) fn branch_error(&mut self) -> Result<(), ModuleError> {
        self.fragment_call(self.ga(GlobalLabels::RaiseExceptionNullExp))?;
        // `line` instructions need the latest offset that may throw an exception.
        self.last_error_offset = self.code.offset();
        Ok(())
    }

    /// `emit_raise_exception(&mfa)`: the BIF MFA the stacktrace names travels in ARG4.
    // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:243-254
    // (BeamModuleAssembler::emit_raise_exception), OTP-29.1.1.
    pub(super) fn branch_error_with_mfa(&mut self, mfa: usize) -> Result<(), ModuleError> {
        self.code.emit(|e| e.mov_const(Gpr::x(3), mfa as u64))?;
        self.fragment_call(self.ga(GlobalLabels::RaiseException))?;
        self.last_error_offset = self.code.offset();
        Ok(())
    }

    /// `emit_enter_runtime; runtime_call(helper, c_p, args...); emit_leave_runtime`: the
    /// caller tests the helper's result itself, as each erts emitter does (THE_NON_VALUE,
    /// a zero export); a runtime call never signals failure through `c_p->freason`.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp (runtime_call), OTP-29.1.1.
    pub(super) fn emit_runtime_hook(
        &mut self,
        helper: usize,
        args: &[Gpr],
        live: usize,
        update: crate::Update,
    ) -> Result<(), ModuleError> {
        if args.len() > 5 {
            return Err(ModuleError::InvalidOperand(
                "runtime hook has too many arguments",
            ));
        }
        crate::emit_enter_runtime(&mut self.code, live, update)?;
        self.code.emit(|e| {
            e.mov_reg(Gpr::x(0), C_P)?;
            for (index, arg) in args.iter().copied().enumerate() {
                move_hook_arg(e, Gpr::x(index as u8 + 1), arg)?;
            }
            Ok(())
        })?;
        self.fragment_call(helper)?;
        crate::emit_leave_runtime(&mut self.code, live, update)?;
        Ok(())
    }

    /// Swaps two X/Y register values, including mixed register pairs.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:632-648 (emit_swap), OTP-29.1.1
    pub fn swap(&mut self, left: ArgVal, right: ArgVal) -> Result<(), ModuleError> {
        let left = self.register_value(left)?;
        let right = self.register_value(right)?;
        if let ArgVal {
            ty: Type::XReg,
            val: index @ 0..NUM_REGISTER_BACKED_XREGS_U64,
        } = left
        {
            let register = XREGS[index as usize];
            self.load_register(right, TMP)?;
            self.store_register(right, register)?;
            self.code.emit(|e| e.mov_reg(register, TMP))?;
            return Ok(());
        }
        if is_register_backed(right) {
            return self.swap(right, left);
        }
        let second_tmp = Gpr::x(10);
        match (memory_slot(left), memory_slot(right)) {
            (Some((base1, offset1)), Some((base2, offset2))) if base1 == base2 => {
                if offset1 + 8 == offset2 {
                    self.safe_ldp(TMP, second_tmp, base1, offset1)?;
                } else if offset1 == offset2 + 8 {
                    self.safe_ldp(second_tmp, TMP, base1, offset2)?;
                } else {
                    self.load_register(left, TMP)?;
                    self.load_register(right, second_tmp)?;
                }
            }
            _ => {
                self.load_register(left, TMP)?;
                self.load_register(right, second_tmp)?;
            }
        }
        let into_right = PairVar {
            reg: TMP,
            slot: Some(right),
        };
        let into_left = PairVar {
            reg: second_tmp,
            slot: Some(left),
        };
        self.flush_vars(into_right, into_left)
    }

    fn register_value(&self, arg: ArgVal) -> Result<ArgVal, ModuleError> {
        let arg = arg.untyped();
        match arg {
            ArgVal {
                ty: Type::XReg,
                val: i,
            } if i < 6 => Ok(arg),
            ArgVal { ty: Type::YReg, .. } => Ok(arg),
            ArgVal {
                ty: Type::XReg,
                val: i,
            } if i < 1024 => Ok(arg),
            _ => Err(ModuleError::InvalidOperand(
                "swap operands must be X or Y registers",
            )),
        }
    }

    fn load_register(&mut self, src: ArgVal, dst: Gpr) -> Result<(), ModuleError> {
        self.load_operand(src, dst)
    }

    pub(super) fn store_register(&mut self, dst: ArgVal, src: Gpr) -> Result<(), ModuleError> {
        self.store_operand(dst, src)
    }

    /// Loads an X register (cached or in the scheduler register array) or a Y slot into `dst`.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:252-276 (getXRef, getYRef), OTP-29.1.1.
    pub(super) fn load_operand(&mut self, src: ArgVal, dst: Gpr) -> Result<(), ModuleError> {
        match src.untyped() {
            ArgVal {
                ty: Type::XReg,
                val: i,
            } if i < 6 => {
                if dst != XREGS[i as usize] {
                    self.preserve_cache(&[dst], |this| {
                        this.code.emit(|e| e.mov_reg(dst, XREGS[i as usize]))?;
                        Ok(())
                    })?;
                }
            }
            ArgVal {
                ty: Type::XReg,
                val: i,
            } if i < 1024 => {
                self.ldr_cached(
                    dst,
                    crate::regcache::Slot {
                        base: SCHEDULER_REGS,
                        offset: crate::arm::beam_asm::x_ref(i as u32),
                    },
                )?;
            }
            ArgVal {
                ty: Type::YReg,
                val: i,
            } => {
                let offset = i
                    .checked_mul(8)
                    .ok_or(ModuleError::InvalidOperand("Y register offset overflow"))?;
                self.ldr_cached(
                    dst,
                    crate::regcache::Slot {
                        base: E,
                        offset: offset as u32,
                    },
                )?;
            }
            _ => {
                return Err(ModuleError::InvalidOperand(
                    "operand must be an X or Y register",
                ));
            }
        }
        Ok(())
    }

    /// Stores `src` into an X register (cached or in the scheduler register array) or a Y slot.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:252-276 (getXRef, getYRef), OTP-29.1.1.
    pub(super) fn store_operand(&mut self, dst: ArgVal, src: Gpr) -> Result<(), ModuleError> {
        match dst {
            ArgVal {
                ty: Type::XReg,
                val: i,
            } if i as u32 & REG_MASK < 6 => {
                let target = XREGS[(i as u32 & REG_MASK) as usize];
                if src != target {
                    self.preserve_cache(&[target], |this| {
                        this.code.emit(|e| e.mov_reg(target, src))?;
                        Ok(())
                    })?;
                }
            }
            ArgVal {
                ty: Type::XReg,
                val: i,
            } => {
                self.str_cache(
                    src,
                    crate::regcache::Slot {
                        base: SCHEDULER_REGS,
                        offset: crate::arm::beam_asm::x_ref(i as u32 & REG_MASK),
                    },
                )?;
            }
            ArgVal {
                ty: Type::YReg,
                val: i,
            } => {
                let offset = (i as u32 & REG_MASK) * 8;
                self.str_cache(src, crate::regcache::Slot { base: E, offset })?;
            }
            _ => {
                return Err(ModuleError::InvalidOperand(
                    "destination must be an X or Y register",
                ));
            }
        }
        Ok(())
    }

    /// Checks whether pending branch/literal stubs need to be emitted.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:796-814, OTP-29.1.1
    pub fn check_pending_stubs(&mut self) -> Result<(), ModuleError> {
        self.code.check_pending_stubs()?;
        Ok(())
    }

    /// Marks this point unreachable and flushes stubs about to fall out of range; used
    /// within BEAM instructions that end in a branch followed by a label.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:877-880
    // (mark_unreachable_check_pending_stubs), OTP-29.1.1.
    pub(crate) fn mark_unreachable_check_pending_stubs(&mut self) -> Result<(), ModuleError> {
        self.code.mark_unreachable();
        self.check_pending_stubs()
    }

    /// Emits an encoded instruction sequence for specialized operations not yet wrapped here.
    pub fn emit_raw(
        &mut self,
        encode: impl FnOnce(&mut Emitter) -> Result<(), arinsal_a64::enc::EncodeError>,
    ) -> Result<(), ModuleError> {
        self.code.emit(encode)?;
        Ok(())
    }

    /// `codegen(allocator, &executable, &writable, in_hdr, &out_exec_hdr, &out_rw_hdr)`:
    /// moves the module into executable memory (the text, which starts with the code header,
    /// then the `.rodata` section), copies `in_hdr` into the module's header and fills its
    /// `on_load` and function table (each function's `ErtsCodeInfo`, then the end of the
    /// module code). Returns the span (both views) and the executable header address. The
    /// assembler keeps the placement for the `get_code` and `patch_*` calls of
    /// `beam_load_finish_emit` and `beam_load_finalize_code`.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:217-256 (BeamModuleAssembler::codegen)
    // and 108-140 (BeamAssembler::codegen), jit/beam_jit_main.cpp:620-633 (beamasm_codegen),
    // OTP-29.1.1.
    pub fn codegen(&mut self, in_hdr: &BeamCodeHeader) -> Result<(CodeMemory, usize), ModuleError> {
        let (code_header, num_functions) = self.code_header.ok_or(ModuleError::InvalidOperand(
            "module assembler has no code header",
        ))?;
        if self.functions.len() > num_functions {
            return Err(ModuleError::InvalidOperand(
                "more functions than the code header holds",
            ));
        }
        let (mut words, labels, literal_relocations) =
            std::mem::take(&mut self.code).finish_with_labels_and_relocations()?;
        let code_bytes_len = words.len() * 4;
        // The `.rodata` section (alignment 8) follows the text: the vararg words, then the
        // embedded sections back to back, as `embed_rodata` / `embed_bss` emit them.
        let rodata_offset = code_bytes_len.next_multiple_of(8);
        let mut rodata_at = Vec::with_capacity(self.rodata.len());
        let mut total_bytes = rodata_offset + self.rodata_words.len() * 8;
        for (_, data) in &self.rodata {
            rodata_at.push(total_bytes);
            total_bytes += data.len();
        }
        let mut memory = CodeMemory::new(total_bytes)?;
        let base = memory.alloc(total_bytes)?;
        let sections: Vec<(&'static str, usize)> = self
            .rodata
            .iter()
            .zip(&rodata_at)
            .map(|((label, _), &at)| (*label, at))
            .collect();

        // Port of erts/emulator/beam/jit/beam_jit_common.cpp:130-133 (codegen), OTP-29.1.1.
        let code_base = memory.ptr_at(base) as usize;
        labels.relocate(&mut words, code_base);
        for (site, label) in std::mem::take(&mut self.code_label_patches) {
            let address = code_base + *labels.get(&label).expect("select label is bound");
            arinsal_a64::buf::LabelTable::write_address(&mut words, site, address);
        }
        for (word, label) in std::mem::take(&mut self.rodata_label_patches) {
            self.rodata_words[word] =
                (code_base + *labels.get(&label).expect("select label is bound")) as u64;
        }
        for (literal_id, word) in std::mem::take(&mut self.rodata_pointer_patches) {
            let site = literal_relocations[literal_id];
            let address = code_base + rodata_offset + word * 8;
            arinsal_a64::buf::LabelTable::write_address(&mut words, site, address);
        }
        let rodata_sections = std::mem::take(&mut self.rodata);
        memory.write(base, total_bytes, |dst| {
            for ((_, data), &at) in rodata_sections.iter().zip(&rodata_at) {
                dst[at..at + data.len()].copy_from_slice(data);
            }
            let (text, rodata) = dst.split_at_mut(rodata_offset);
            for (chunk, word) in text[..code_bytes_len]
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(&words)
            {
                *chunk = word.to_le_bytes();
            }
            text[code_bytes_len..].fill(0);
            for (chunk, word) in rodata
                .as_chunks_mut::<8>()
                .0
                .iter_mut()
                .zip(&self.rodata_words)
            {
                *chunk = word.to_le_bytes();
            }
        })?;
        if let Some((path, listing)) = &self.logger {
            let _ = std::fs::write(path, listing);
        }
        self.placed = Some(Placed {
            base: code_base,
            span_offset: base,
            text_size: code_bytes_len,
            rodata_offset,
            labels,
            literal_relocations,
            sections,
        });
        // `code_hdr_rw` is the header in the writable view at
        // `code.label_offset_from_base(code_header)`; `in_hdr`, `on_load` and the function
        // table go through it.
        let header_offset = base + self.placed()?.labels[&code_header];
        let mut hdr = *in_hdr;
        hdr.on_load = self.get_on_load().unwrap_or(0);
        let mut head = hdr.head_words().to_vec();
        for &label in &self.functions {
            let ci = self
                .get_code(label)
                .ok_or(ModuleError::InvalidOperand("function label is unbound"))?;
            head.push(ci as u64);
        }
        // `module_end = code.base_address() + a.offset()`.
        let module_end = code_base + code_bytes_len;
        head.push(module_end as u64);
        memory.write(header_offset, head.len() * 8, |dst| {
            for (chunk, word) in dst.as_chunks_mut::<8>().0.iter_mut().zip(&head) {
                *chunk = word.to_le_bytes();
            }
        })?;
        let code_hdr = memory.ptr_at(header_offset) as usize;
        Ok((memory, code_hdr))
    }

    fn placed(&self) -> Result<&Placed, ModuleError> {
        self.placed
            .as_ref()
            .ok_or(ModuleError::InvalidOperand("module is not generated"))
    }

    /// `getBaseAddress()`: the address the code offsets (`a.offset()`, the line instructions'
    /// positions) count from.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:78-80 (getBaseAddress), OTP-29.1.1.
    pub fn get_base_address(&self) -> Option<usize> {
        let placed = self.placed.as_ref()?;
        Some(placed.base)
    }

    /// `a.offset()` after codegen: the size of the module code from the base address.
    pub fn get_offset(&self) -> usize {
        self.placed
            .as_ref()
            .map_or_else(|| self.code.offset(), |placed| placed.text_size)
    }

    /// `getCode(BeamLabel)`: the executable address of a BEAM label after codegen.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:74-77 (getCode), OTP-29.1.1.
    pub fn get_code(&self, label: u32) -> Option<usize> {
        let label = self.labels.get(label)?;
        let placed = self.placed.as_ref()?;
        Some(placed.base + *placed.labels.get(&label)?)
    }

    /// `getLambda(index)`: the code of lambda `index` (its trampoline).
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:79-82 (getLambda), OTP-29.1.1.
    pub fn get_lambda(&self, index: u32) -> Option<usize> {
        let label = *self.lambda_labels.get(&index)?;
        let placed = self.placed.as_ref()?;
        Some(placed.base + *placed.labels.get(&label)?)
    }

    /// `functions`: the label of each function, in emission order.
    pub fn functions(&self) -> &[u32] {
        &self.functions
    }

    /// `getOnLoad()`: the `ErtsCodeInfo` of the `-on_load` function, if any.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:498-504 (getOnLoad), OTP-29.1.1.
    pub fn get_on_load(&self) -> Option<usize> {
        Some(self.get_code(self.on_load?)? - FUNC_INFO_BYTES)
    }

    /// `beamasm_get_rodata(ba, label)`: the executable address of the embedded section
    /// `label`.
    // Port of erts/emulator/beam/jit/beam_jit_main.cpp:598-601 (beamasm_get_rodata), OTP-29.1.1.
    pub fn get_rodata(&self, label: &str) -> Option<usize> {
        let placed = self.placed.as_ref()?;
        placed
            .sections
            .iter()
            .find(|(name, _)| *name == label)
            .map(|&(_, at)| placed.base + at)
    }

    /// The span offset of the literal-pool word of `relocation`.
    fn literal_site(placed: &Placed, relocation: usize) -> usize {
        placed.span_offset + placed.literal_relocations[relocation]
    }

    /// `rw_base + getOffset(patch.where)`: the span offset of a literal patch.
    fn patch_site(placed: &Placed, patch: Patch) -> usize {
        match patch {
            Patch::Pool(relocation) => Self::literal_site(placed, relocation),
            Patch::Text(offset) => placed.span_offset + offset,
            Patch::Rodata(word) => placed.span_offset + placed.rodata_offset + word * 8,
        }
    }

    /// `patchCatches(rw_base)`: allocates a catch index for every `catch` handler, chaining
    /// them from `BEAM_CATCHES_NIL`, and patches each site's `movz`/`movk` with its catch tag.
    /// Returns the head of the module's catch chain.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:506-531 (patchCatches), OTP-29.1.1.
    pub fn patch_catches(&self, rw: &mut CodeMemory) -> Result<u32, ModuleError> {
        let placed = self.placed()?;
        let mut catch_no = crate::raw::BEAM_CATCHES_NIL;
        for &(site, handler) in &self.catch_patches {
            let handler = placed.base
                + *placed
                    .labels
                    .get(&handler)
                    .ok_or(ModuleError::InvalidOperand("catch handler is unbound"))?;
            catch_no = crate::raw::beam_catches_cons_nil(handler, catch_no);
            let tag = crate::catch::make_catch(catch_no);
            // With the current tag scheme, more than 33 million catches can exist at once.
            assert!(tag >> 31 == 0, "catch table exhausted");
            // `movz w9, #lo; movk w9, #hi, lsl 16`.
            let movz = 0x5280_0009_u32 | (((tag & 0xffff) as u32) << 5);
            let movk = 0x72a0_0009_u32 | ((((tag >> 16) & 0xffff) as u32) << 5);
            let mut words = [0u8; 8];
            words[..4].copy_from_slice(&movz.to_le_bytes());
            words[4..].copy_from_slice(&movk.to_le_bytes());
            rw.write_bytes(placed.span_offset + site, &words)?;
        }
        Ok(catch_no)
    }

    /// `patchImport(rw_base, index, import)`: the `Export` into every use of the import
    /// entry `index`.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:533-543 (patchImport), OTP-29.1.1.
    pub fn patch_import(
        &self,
        rw: &mut CodeMemory,
        index: u32,
        import: usize,
    ) -> Result<(), ModuleError> {
        let placed = self.placed()?;
        for &relocation in self.imports.get(&index).into_iter().flatten() {
            rw.write_bytes(
                Self::literal_site(placed, relocation),
                &import.to_le_bytes(),
            )?;
        }
        Ok(())
    }

    /// `patchLambda(rw_base, index, fe)`: the fun entry `fe` into every use of lambda `index`.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:545-555 (patchLambda), OTP-29.1.1.
    pub fn patch_lambda(
        &self,
        rw: &mut CodeMemory,
        index: u32,
        fe: usize,
    ) -> Result<(), ModuleError> {
        let placed = self.placed()?;
        for &relocation in self.lambdas.get(&index).into_iter().flatten() {
            rw.write_bytes(Self::literal_site(placed, relocation), &fe.to_le_bytes())?;
        }
        Ok(())
    }

    /// `patchLiteral(rw_base, index, lit)`: the moved literal `lit` into every use of `index`.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:557-567 (patchLiteral), OTP-29.1.1.
    pub fn patch_literal(
        &self,
        rw: &mut CodeMemory,
        index: i64,
        lit: u64,
    ) -> Result<(), ModuleError> {
        let placed = self.placed()?;
        for &patch in self.literals.get(&index).into_iter().flatten() {
            rw.write_bytes(Self::patch_site(placed, patch), &lit.to_le_bytes())?;
        }
        Ok(())
    }

    /// `patchStrings(rw_base, string_table)`: the address of each string in the module's
    /// string table into its uses.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:569-579 (patchStrings), OTP-29.1.1.
    pub fn patch_strings(
        &self,
        rw: &mut CodeMemory,
        string_table: usize,
    ) -> Result<(), ModuleError> {
        let placed = self.placed()?;
        for &(index, relocation) in &self.strings {
            let pointer = string_table as u64 + index;
            rw.write_bytes(
                Self::literal_site(placed, relocation),
                &pointer.to_le_bytes(),
            )?;
        }
        Ok(())
    }
}

fn has_lse_at_runtime() -> bool {
    #[cfg(target_arch = "aarch64")]
    {
        std::arch::is_aarch64_feature_detected!("lse")
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        false
    }
}

/// The emitters of erts' `BEAMASM_PROTOS` that `beamasm_emit!` calls with the massaged
/// operands of their specific instruction.
impl BeamModuleAssembler {
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp (emit_line), OTP-29.1.1.
    pub fn emit_line(&mut self, _loc: ArgVal) -> Result<(), ModuleError> {
        self.flush_last_error()
    }

    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp (emit_func_line), OTP-29.1.1.
    pub fn emit_func_line(&mut self, _loc: ArgVal) -> Result<(), ModuleError> {
        Ok(())
    }

    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp (emit_empty_func_line),
    // OTP-29.1.1.
    pub fn emit_empty_func_line(&mut self) -> Result<(), ModuleError> {
        Ok(())
    }

    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp (emit_executable_line),
    // OTP-29.1.1.
    pub fn emit_executable_line(
        &mut self,
        _loc: ArgVal,
        _index: ArgVal,
    ) -> Result<(), ModuleError> {
        Ok(())
    }

    /// `int_code_end`: binds `code_end` (the end of the last function), then the dispatch
    /// table of the fragments the module calls and every remaining stub.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:583-609 (emit_int_code_end),
    // OTP-29.1.1.
    pub fn emit_int_code_end(&mut self) -> Result<(), ModuleError> {
        let code_end = self.code.new_label();
        self.code.bind(code_end)?;
        self.code_end = Some(code_end);
        self.emit_nyi(c"int_code_end")?;
        self.flush_dispatch_fragments()?;
        // Emit all remaining stubs.
        self.code.flush_pending_stubs(usize::MAX)?;
        Ok(())
    }

    /// `code_end` after codegen: the end of the last function.
    pub fn get_code_end(&self) -> Option<usize> {
        let placed = self.placed.as_ref()?;
        Some(placed.base + *placed.labels.get(&self.code_end?)?)
    }

    /// Flushes the stubs due within the next two check intervals, so none lands inside the
    /// function prologue or NIF padding that follows.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:788-794 (emit_i_flush_stubs),
    // OTP-29.1.1.
    pub fn emit_i_flush_stubs(&mut self) -> Result<(), ModuleError> {
        self.code.flush_stubs_before_function()?;
        Ok(())
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:3168-3170 (emit_mark_unreachable),
    // OTP-29.1.1.
    pub fn emit_mark_unreachable(&mut self) -> Result<(), ModuleError> {
        self.code.mark_unreachable();
        Ok(())
    }

    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp (emit_nif_start), OTP-29.1.1.
    pub fn emit_nif_start(&mut self) -> Result<(), ModuleError> {
        Ok(())
    }

    /// `emit_validate(Arity)` only emits code in DEBUG builds.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_i_validate), OTP-29.1.1.
    pub fn emit_i_validate(&mut self, _arity: ArgVal) -> Result<(), ModuleError> {
        Ok(())
    }

    /// `i_test_yield`: the reduction test of a function prologue, right after its breakpoint
    /// trampoline; out of reductions, `i_test_yield_shared` switches out with the function's
    /// entry in ARG3.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:3097-3119 (emit_i_test_yield),
    // OTP-29.1.1.
    pub fn emit_i_test_yield(&mut self) -> Result<(), ModuleError> {
        let current = self.entry_label.ok_or(ModuleError::InvalidOperand(
            "i_test_yield outside a function",
        ))?;
        debug_assert_eq!(
            self.entry_offset.map(|entry| self.code.offset() - entry),
            Some(crate::beam_asm_global::FUNC_PROLOGUE_SIZE)
        );
        self.code.adr(Gpr::x(2), current)?;
        if arinsal_alloc::erts_alcu_enable_code_atags() {
            // Point-of-origin allocation tags improve when `c_p->i` is updated often.
            self.code
                .emit(|e| e.str_uoff(Gpr::x(2), C_P, process::I as u32))?;
        }
        self.code.emit(|e| e.subs_imm(FCALLS, FCALLS, 1, false))?;
        self.fragment_branch_cond(Cond::Le, self.ga(GlobalLabels::ITestYieldShared))
    }

    /// `emit_error(SYSTEM_LIMIT)`: `c_p->freason`, then the shared raise.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_system_limit_body,
    // emit_error), OTP-29.1.1.
    pub fn emit_system_limit_body(&mut self) -> Result<(), ModuleError> {
        self.code.emit(|e| {
            e.mov_const(TMP1, crate::exc::EXC_SYSTEM_LIMIT)?;
            e.str_uoff(TMP1, C_P, process::FREASON as u32)
        })?;
        self.branch_error()?;
        self.code.mark_unreachable();
        Ok(())
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_allocate), OTP-29.1.1.
    pub fn emit_allocate(&mut self, need_stack: ArgVal, live: ArgVal) -> Result<(), ModuleError> {
        self.allocate_checked(need_stack.val as u32, live.val as u32)
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_deallocate), OTP-29.1.1.
    pub fn emit_deallocate(&mut self, deallocate: ArgVal) -> Result<(), ModuleError> {
        self.deallocate(deallocate.val as u32)
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_trim), OTP-29.1.1.
    pub fn emit_trim(&mut self, words: ArgVal, remaining: ArgVal) -> Result<(), ModuleError> {
        self.trim(words.val as u32, remaining.val as u32)
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_init_yregs), OTP-29.1.1.
    pub fn emit_init_yregs(&mut self, _size: ArgVal, args: &[ArgVal]) -> Result<(), ModuleError> {
        let registers: Vec<u32> = args.iter().map(|arg| arg.untyped().val as u32).collect();
        self.init_yregs_list(&registers)
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_i_move), OTP-29.1.1.
    pub fn emit_i_move(&mut self, src: ArgVal, dst: ArgVal) -> Result<(), ModuleError> {
        self.move_(src, dst)
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_move_trim), OTP-29.1.1.
    pub fn emit_move_trim(
        &mut self,
        src: ArgVal,
        dst: ArgVal,
        words: ArgVal,
    ) -> Result<(), ModuleError> {
        self.move_trim(src, dst, words.val as u32)
    }

    /// Both Y sources are read before either destination is written, then the frame is
    /// trimmed.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_move_two_trim), OTP-29.1.1.
    pub fn emit_move_two_trim(
        &mut self,
        src1: ArgVal,
        dst1: ArgVal,
        src2: ArgVal,
        dst2: ArgVal,
        words: ArgVal,
    ) -> Result<(), ModuleError> {
        self.move_two_trim(
            src1.untyped().val as u32,
            dst1,
            src2.untyped().val as u32,
            dst2,
            words.val as u32,
        )
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_swap), OTP-29.1.1.
    pub fn emit_swap(&mut self, r1: ArgVal, r2: ArgVal) -> Result<(), ModuleError> {
        self.swap(r1, r2)
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_swap2), OTP-29.1.1.
    pub fn emit_swap2(&mut self, r1: ArgVal, r2: ArgVal, r3: ArgVal) -> Result<(), ModuleError> {
        self.swap(r1, r2)?;
        self.swap(r2, r3)
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_swap3), OTP-29.1.1.
    pub fn emit_swap3(
        &mut self,
        r1: ArgVal,
        r2: ArgVal,
        r3: ArgVal,
        r4: ArgVal,
    ) -> Result<(), ModuleError> {
        self.swap(r1, r2)?;
        self.swap(r2, r3)?;
        self.swap(r3, r4)
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_swap4), OTP-29.1.1.
    pub fn emit_swap4(
        &mut self,
        r1: ArgVal,
        r2: ArgVal,
        r3: ArgVal,
        r4: ArgVal,
        r5: ArgVal,
    ) -> Result<(), ModuleError> {
        self.swap(r1, r2)?;
        self.swap(r2, r3)?;
        self.swap(r3, r4)?;
        self.swap(r4, r5)
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_i_get_tuple_element),
    // OTP-29.1.1.
    pub fn emit_i_get_tuple_element(
        &mut self,
        src: ArgVal,
        element: ArgVal,
        dst: ArgVal,
    ) -> Result<(), ModuleError> {
        self.emit_get_tuple_element(src, element.val as u32, dst)
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_i_get), OTP-29.1.1.
    pub fn emit_i_get(&mut self, src: ArgVal, dst: ArgVal) -> Result<(), ModuleError> {
        self.mov_arg_to_reg(Gpr::x(1), src)?;
        crate::emit_enter_runtime(&mut self.code, 6, crate::Update::NONE)?;
        self.code.emit(|e| e.mov_reg(Gpr::x(0), C_P))?;
        self.fragment_call(crate::rt::addr(crate::raw::erts_pd_hash_get as *const ()))?;
        crate::emit_leave_runtime(&mut self.code, 6, crate::Update::NONE)?;
        self.store_register(dst, Gpr::x(0))
    }

    /// `erts_pd_hash_get_with_hx(c_p, Hash, Src)`: the loader computed the key's hash.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_i_get_hash), OTP-29.1.1.
    pub fn emit_i_get_hash(
        &mut self,
        src: ArgVal,
        hash: ArgVal,
        dst: ArgVal,
    ) -> Result<(), ModuleError> {
        self.mov_arg_to_reg(Gpr::x(1), hash)?;
        self.mov_arg_to_reg(Gpr::x(2), src)?;
        crate::emit_enter_runtime(&mut self.code, 6, crate::Update::NONE)?;
        self.code.emit(|e| e.mov_reg(Gpr::x(0), C_P))?;
        self.fragment_call(crate::rt::addr(
            crate::raw::erts_pd_hash_get_with_hx as *const (),
        ))?;
        crate::emit_leave_runtime(&mut self.code, 6, crate::Update::NONE)?;
        self.store_register(dst, Gpr::x(0))
    }

    // Port of erts/emulator/beam/jit/arm/instr_call.cpp (emit_return), OTP-29.1.1.
    pub fn emit_return(&mut self) -> Result<(), ModuleError> {
        self.return_()
    }

    // Port of erts/emulator/beam/jit/arm/instr_call.cpp (emit_move_deallocate_return),
    // OTP-29.1.1.
    pub fn emit_move_deallocate_return(&mut self) -> Result<(), ModuleError> {
        self.move_deallocate_return(ArgVal::yreg(0), ArgVal::xreg(0), 1)
    }

    // Port of erts/emulator/beam/jit/arm/instr_call.cpp (emit_i_call), OTP-29.1.1.
    pub fn emit_i_call(&mut self, call_target: ArgVal) -> Result<(), ModuleError> {
        self.call(call_target.val as u32)
    }

    // Port of erts/emulator/beam/jit/arm/instr_call.cpp (emit_i_call_last), OTP-29.1.1.
    pub fn emit_i_call_last(
        &mut self,
        call_target: ArgVal,
        deallocate: ArgVal,
    ) -> Result<(), ModuleError> {
        self.call_last(call_target.val as u32, deallocate.val as u32)
    }

    // Port of erts/emulator/beam/jit/arm/instr_call.cpp (emit_i_call_only), OTP-29.1.1.
    pub fn emit_i_call_only(&mut self, call_target: ArgVal) -> Result<(), ModuleError> {
        self.call_only(call_target.val as u32)
    }

    // Port of erts/emulator/beam/jit/arm/instr_call.cpp (emit_move_call_last), OTP-29.1.1.
    pub fn emit_move_call_last(
        &mut self,
        src: ArgVal,
        dst: ArgVal,
        call_target: ArgVal,
        deallocate: ArgVal,
    ) -> Result<(), ModuleError> {
        self.move_call_last(src, dst, call_target.val as u32, deallocate.val as u32)
    }

    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:172-207 (emit_move_call_ext_last),
    // OTP-29.1.1.
    pub fn emit_move_call_ext_last(
        &mut self,
        src: ArgVal,
        dst: ArgVal,
        exp: ArgVal,
        deallocate: ArgVal,
    ) -> Result<(), ModuleError> {
        let import = exp.val as u32;
        let deallocate = deallocate.val as u32;
        if let ArgVal {
            ty: Type::YReg,
            val: src_index,
        } = src.untyped()
            && matches!(dst, ArgVal { ty: Type::XReg, .. })
        {
            let bytes = u64::from(deallocate) * 8;
            if src_index == 0 && deallocate == 1 {
                let var = self.pair_destination(dst, TMP)?;
                self.load_import(Gpr::x(0), import)?;
                self.code.emit(|e| e.ldp_post(var.reg, Gpr::x(30), E, 16))?;
                self.flush_var(var)?;
                return self.branch_dispatchable_arg1();
            } else if src_index == 0 && bytes < 256 {
                let var = self.pair_destination(dst, TMP)?;
                self.code.emit(|e| e.ldr_post(var.reg, E, bytes as i16))?;
                self.flush_var(var)?;
                return self.dispatch_import(import, true);
            } else if src_index + 1 == u64::from(deallocate) {
                let var = self.pair_destination(dst, TMP)?;
                self.load_import(Gpr::x(0), import)?;
                self.safe_ldp(var.reg, Gpr::x(30), E, (src_index * 8) as u32)?;
                self.flush_var(var)?;
                let frame = (deallocate + 1) * 8;
                let imm = u16::try_from(frame).map_err(|_| {
                    ModuleError::InvalidOperand("stack deallocation exceeds immediate range")
                })?;
                self.code.emit(|e| e.add_imm(E, E, imm, false))?;
                return self.branch_dispatchable_arg1();
            }
        }
        self.move_(src, dst)?;
        self.deallocate(deallocate)?;
        self.dispatch_import(import, true)
    }

    /// `branch(emit_setup_dispatchable_call(ARG1)); mark_unreachable();`: tail-calls
    /// `Export.dispatch.addresses[active_code_ix]` of the export in ARG1.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:315-318,388-403 (branch,
    // emit_setup_dispatchable_call), OTP-29.1.1.
    fn branch_dispatchable_arg1(&mut self) -> Result<(), ModuleError> {
        self.code.emit(|e| {
            e.ldr_regoff(SUPER_TMP, Gpr::x(0), Gpr::x(24), 3)?;
            e.br(SUPER_TMP)
        })?;
        self.code.mark_unreachable();
        Ok(())
    }
}

#[cfg(all(test, target_arch = "aarch64"))]
mod runtime_sync_tests {
    use super::*;

    #[test]
    fn disabled_line_breakpoint_branches_past_the_fragment_call() {
        let mut assembler = BeamModuleAssembler::blank();
        let mut ga = vec![None; crate::beam_asm_global::GLOBAL_LABELS.len()];
        ga[GlobalLabels::ILineBreakpointTrampolineShared as usize] = Some(0x1000);
        assembler.ga = ga;
        assembler
            .emit_i_debug_line(ArgVal::word(7), ArgVal::word(1), ArgVal::word(9))
            .unwrap();
        let branch = assembler.code.offset();
        assembler.emit_i_line_breakpoint_trampoline().unwrap();
        let next = assembler.code.offset();
        assert_eq!(branch % 8, 0);
        assert!(next - branch > 4);
        // The fragment call goes through a dispatch stub, bound when the stubs are flushed.
        assembler.flush_dispatch_fragments().unwrap();
        let (words, _) = assembler.code.finish_with_labels().unwrap();
        similar_asserts::assert_eq!(
            words[branch / 4],
            0x1400_0000 | ((next - branch) / 4) as u32
        );
    }
}

fn first_y_offset(index: u32) -> Result<u32, ModuleError> {
    index
        .checked_mul(8)
        .ok_or(ModuleError::InvalidOperand("Y register offset overflow"))
}
