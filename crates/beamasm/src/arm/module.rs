//! Module-local BeamAsm code generation, labels, and code placement.
//! Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp, OTP-29.1.1.

use super::beam_asm::{C_P, E, SCHEDULER_REGS, SUPER_TMP, XREGS};
use crate::beam_asm_global::GlobalLabels;
use crate::common::args::{
    ArgAtom, ArgLabel, ArgLambda, ArgLiteral, ArgWord, ArgXRegister, ArgYRegister, Type,
};
pub use crate::common::beam_code::BeamCodeHeader;
use crate::common::process;
use crate::common::types::{ArgType, BeamModuleAssemblerCommon, StdUnorderedMap};
use crate::{Update, emit_enter_runtime};
use std::path::Path;

pub use crate::common::args::ArgVal;
use arinsal_a64::{
    buf::{CodeBuffer, Label, Logger},
    enc::{Cond, Emitter, Gpr},
    exec::CodeMemory,
};

const ARG1: Gpr = Gpr::x(0);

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

/// A lambda's trampoline and its fun entry patch sites.
// Port of erts/emulator/beam/jit/beam_jit_common.hpp:158-165 (patch_lambda), OTP-29.1.1.
#[derive(Default)]
pub(super) struct LambdaPatch {
    pub(super) patches: Vec<Patch>,
    trampoline: Label,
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
    /// `strings` patch offsets and their literal-pool relocation IDs, with the offset of the
    /// `ldr` that first loads each (beyond erts: where tier-2 reads the installed string
    /// table, `Tier2ModuleLayout::string_site`).
    pub(super) strings: Vec<(u64, usize, usize)>,
    /// Beyond erts: the return address (as a text offset) and fun Y slot of every threading
    /// site (`i_call_fun2_linear`), for the module's site table.
    pub(super) linear_sites: Vec<(usize, u16)>,
    /// Beyond erts: the return address (as a text offset), fun Y slot and number of every
    /// entry site (`i_call_fun2_entry`), until the end of the module's code, where the loader
    /// confirms the ones that are threading sites ([`Self::confirm_entry_sites`]).
    pub(super) entry_sites: Vec<(usize, u16, u32)>,
    /// `imports[index].patches`: import table index to literal-pool relocation IDs.
    pub(super) imports: crate::common::types::StdUnorderedMap<u32, Vec<usize>>,
    pub(super) lambdas: StdUnorderedMap<u32, LambdaPatch>,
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
    pub(super) ga: Vec<Option<usize>>,
    /// `rawLabels`: assembler labels keyed by BEAM label number.
    raw_labels: StdUnorderedMap<u32, Label>,
    /// Whether this host can execute AArch64 Large System Extension atomics.
    pub(super) coverage_lse: bool,
    pub(super) catch_patches: Vec<(usize, Label)>,
    /// Module-local dispatch stubs for process-wide executable fragments.
    /// Shared fragment call targets in first-use order: the stubs are emitted in that order, so
    /// the layout does not depend on hash order.
    pub(super) dispatch_fragments: Vec<(usize, Label)>,
    /// `code_header`: the label of the module's `BeamCodeHeader` at the start of the text,
    /// with the room of `functions[0..=num_functions]` (absent in a NIF stub assembler).
    code_header: Option<(Label, usize)>,
    /// `LoaderState::may_load_nif`: `load_nif` can replace the module's functions.
    pub may_load_nif: bool,
    /// `beamasm_embed_rodata` / `beamasm_embed_bss`: the named sections of the `.rodata`
    /// section, after the vararg words, in embedding order (the line and debug tables, the
    /// string table, the attribute and compile chunks, the checksum).
    rodata: Vec<(&'static str, Vec<u8>)>,
    /// Return address of the latest emitted native exception branch, as used by `emit_line`.
    pub(super) last_error_offset: usize,
    /// `functions`: the label of each function, in emission order, whose `ErtsCodeInfo`
    /// fills the code header's function table.
    functions: Vec<u32>,
    /// `current_label`: the BEAM label bound last.
    pub(super) current_label: Option<Label>,
    /// `on_load`: the entry label of the `-on_load` function.
    on_load: Option<Label>,
    /// `code_end`: bound by `int_code_end` at the end of the last function.
    code_end: Option<Label>,
    /// The code holder after `codegen`: where the module was placed, which the `getCode` and
    /// `patch*` calls of the loader resolve labels and patch sites against.
    placed: Option<Placed>,
}

/// The state of erts' `CodeHolder` after `BeamAssembler::codegen` relocated the code to its
/// base: the label offsets and the literal-pool sites, against the executable span. The text
/// starts at the base (with the code header first), the `.rodata` section follows it.
pub(super) struct Placed {
    /// `getBaseAddress()`: executable address of the text, which starts the span.
    base: usize,
    /// Byte length of the text (`a.offset()` after codegen).
    text_size: usize,
    /// Byte offset from the base of the `.rodata` section.
    pub(super) rodata_offset: usize,
    /// Byte length of the `.rodata` section.
    rodata_size: usize,
    /// `code.label_offset_from_base(label)`.
    labels: arinsal_a64::buf::LabelTable,
    /// Byte offset from the base of each literal-pool word, by relocation id.
    literal_relocations: Vec<usize>,
    /// Byte offset from the base of each named `.rodata` section, by label.
    sections: Vec<(&'static str, usize)>,
}

/// The flattened code of `BeamAssemblerCommon::codegen` before it is placed: the text words
/// with their labels and literal-pool sites, and the layout of the `.rodata` section after it.
pub(super) struct Flattened {
    words: Vec<u32>,
    labels: arinsal_a64::buf::LabelTable,
    literal_relocations: Vec<usize>,
    /// Byte length of the text.
    code_bytes_len: usize,
    /// Byte offset of the `.rodata` section.
    rodata_offset: usize,
    /// Byte offset of each named `.rodata` section.
    rodata_at: Vec<usize>,
    /// Bytes the placed code occupies.
    pub(super) total_bytes: usize,
}

#[cfg(test)]
#[test]
#[should_panic(expected = "no entry found for key")]
fn resolve_beam_label_rejects_a_missing_key() {
    BeamModuleAssembler::blank().resolve_beam_label(ArgLabel::new(1));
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
    info: &arinsal_term::ErtsCodeInfo,
    normal_fptr: u64,
    lib: u64,
    dirty_fptr: u64,
    ga: &crate::beam_asm_global::BeamGlobalAssembler,
    buf: &mut [u8; FUNC_INFO_BYTES + NIF_STUB_CODE_BYTES],
) {
    // `BeamModuleAssembler ba(bga, info->mfa.module, 3)`: the base constructor
    // `BeamAssembler(getAtom(mod))` logs to `<mod>.asm` under `+JDdump`; there is no file.
    let logger_file = arinsal_beamops::ERTS_JIT_ASM_DUMP
        .load(core::sync::atomic::Ordering::Relaxed)
        .then(|| {
            let atoms = arinsal_term::global_atoms();
            let name = info
                .mfa
                .module
                .as_atom()
                .map(|atom| atoms.text(atom))
                .unwrap_or_default();
            std::path::PathBuf::from(format!("{name}.asm"))
        });
    let mut ba = BeamModuleAssembler::with_logger(
        ga,
        3,
        crate::common::BeamFileRef::default(),
        logger_file.as_deref(),
    );
    ba.emit_i_func_label(ArgLabel::new(1));
    // The stub starts at the aligned label; a fresh assembler pads before it.
    let start = ba.code.offset();
    ba.emit_i_func_info(
        ArgVal::word(1).r#as(),
        ArgVal::immed(info.mfa.module.tagged_word()).r#as(),
        ArgVal::immed(info.mfa.function.tagged_word()).r#as(),
        ArgVal::word(info.mfa.arity as u64).r#as(),
    );
    ba.emit_aligned_label(ArgLabel::new(2), ArgVal::word(8).r#as());
    ba.emit_i_breakpoint_trampoline();
    ba.emit_call_nif(
        ArgVal::word(normal_fptr).r#as(),
        ArgVal::word(lib).r#as(),
        ArgVal::word(dirty_fptr).r#as(),
    );
    // ERTS_ASSERT (beam_jit_common.cpp:92-93, BeamAssemblerCommon::codegen).
    let words = ba
        .code
        .finish()
        .unwrap_or_else(|error| panic!("Could not flatten code: {error}"));
    let size = words.len() * 4 - start;
    debug_assert!(size <= buf.len(), "call_nif stub exceeds ErtsNifBeamStub");
    // ERTS_CT_ASSERT(sizeof(stub->code) <= BEAM_NATIVE_MIN_FUNC_SZ * sizeof(Eterm)).
    let bytes = words
        .iter()
        .flat_map(|word| word.to_le_bytes())
        .skip(start)
        .take(size)
        .collect::<Vec<_>>();
    buf.fill(0);
    buf[..size].copy_from_slice(&bytes);
}

/// erts `EXC_FUNCTION_CLAUSE` (error.h: `(6 << EXC_OFFSET) | EXC_ERROR`), OTP-29.1.1.
pub use crate::exc::EXC_FUNCTION_CLAUSE;

impl BeamModuleAssembler {
    /// `BeamModuleAssembler::emit(specific_op, args)`: the generated `beamasm_emit.h` switch
    /// calls the `emit_<name>` of `opc[specific_op]` with its massaged operands.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:443-463 (BeamModuleAssembler::emit),
    // OTP-29.1.1.
    pub fn emit(&mut self, specific_op: usize, args: &[ArgVal]) -> bool {
        // Flush short-branch veneers before the next instruction can exceed their reach.
        self.check_pending_stubs();
        if self.has_logger()
            && let Some((name, _)) = arinsal_beamops::specific_op(specific_op as u16)
        {
            self.comment(name);
        }
        arinsal_beamops::beamasm_emit!(self, specific_op, args);
        true
    }

    /// `ga->get_<fragment>()`.
    pub(crate) fn ga(&self, label: crate::beam_asm_global::GlobalLabels) -> usize {
        self.ga
            .get(label as usize)
            .copied()
            .flatten()
            .unwrap_or_else(|| panic!("global fragment {label:?} is not emitted"))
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

    /// `embed_vararg_rodata(args, reg)`: points `reg` at a table of the operands, one 8-byte
    /// word each: X and Y registers as loader-tagged words (`make_loader_x_reg` /
    /// `make_loader_y_reg`), literals as patch words, labels as their addresses. Up to six
    /// operands are inlined in the text section behind a branch.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:104-141 (embed_vararg_rodata),
    // OTP-29.1.1.
    pub(super) fn embed_vararg_rodata(&mut self, args: &[ArgVal], reg: Gpr) {
        self.embed_vararg_words(args, None, reg)
    }

    /// [`Self::embed_vararg_rodata`] followed (beyond erts, docs/runtime/maps-in-place-update.md)
    /// by the frame offset and lambda of a linear map update.
    pub(super) fn embed_vararg_rodata_linear(
        &mut self,
        args: &[ArgVal],
        frame: u32,
        lambda: ArgLambda,
        reg: Gpr,
    ) {
        self.embed_vararg_words(args, Some((frame, lambda)), reg)
    }

    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:104-141 (embed_vararg_rodata),
    // OTP-29.1.1.
    fn embed_vararg_words(&mut self, args: &[ArgVal], linear: Option<(u32, ArgLambda)>, reg: Gpr) {
        // erl_term.h: `make_loader_x_reg`, `make_loader_y_reg`.
        const LOADER_TAG_SIZE: u32 = 4;
        const LOADER_X_REG: u64 = 0x3;
        const LOADER_Y_REG: u64 = 0x7;
        enum Word {
            Value(u64),
            Literal(i64),
            Label(Label),
            Lambda(u32),
        }
        let mut words = Vec::with_capacity(args.len());
        for arg in args {
            words.push(match arg.ty {
                Type::XReg => Word::Value(
                    (u64::from(arg.r#as::<ArgXRegister>().get()) << LOADER_TAG_SIZE) | LOADER_X_REG,
                ),
                Type::YReg => Word::Value(
                    (u64::from(arg.r#as::<ArgYRegister>().get()) << LOADER_TAG_SIZE) | LOADER_Y_REG,
                ),
                Type::Literal => Word::Literal(arg.r#as::<ArgLiteral>().get()),
                Type::Label => Word::Label(self.resolve_beam_label(arg.r#as())),
                Type::Immediate => Word::Value(arg.val),
                Type::Word => Word::Value(arg.r#as::<ArgWord>().get()),
                _ => unreachable!("vararg rodata operand"),
            });
        }
        if let Some((frame, lambda)) = linear {
            words.extend([Word::Value(frame.into()), Word::Lambda(lambda.get() as u32)]);
        }
        if args.len() <= 6 && !(args.is_empty() && linear.is_some()) {
            let data = self.code.new_label();
            let next = self.code.new_label();
            self.code.adr(reg, data);
            self.code.b(next);
            self.code.align_data_u64();
            self.code.bind(data);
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
                    Word::Lambda(index) => {
                        self.code.data_u64(0);
                        let patches = &mut self.lambdas.entry(index).or_default().patches;
                        patches.push(Patch::Text(site));
                    }
                }
            }
            self.code.bind(next);
        } else {
            let relocation = self.code.ldr_literal_reloc(reg);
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
                    Word::Lambda(lambda) => {
                        self.rodata_words.push(0);
                        let patches = &mut self.lambdas.entry(lambda).or_default().patches;
                        patches.push(Patch::Rodata(index));
                    }
                }
            }
        }
    }

    /// Loads a literal through a patch slot owned by its literal index.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:118-132, OTP-29.1.1.
    pub(super) fn load_literal(&mut self, dst: Gpr, index: i64) {
        self.preserve_cache(&[dst], |this| {
            if let Some(relocation) =
                this.code
                    .ldr_patched_constant(dst, Type::Literal as u8, index as u64)
            {
                this.literals
                    .entry(index)
                    .or_default()
                    .push(Patch::Pool(relocation));
            }
        })
    }
    /// `BeamModuleAssembler(ga, mod, num_labels)`: a module assembler without a code header
    /// (the NIF stub of `beamasm_emit_call_nif`), whose code calls the fragments of `ga`, with
    /// the labels `1..num_labels` created up front.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:275-367 (BeamModuleAssembler::
    // BeamModuleAssembler, `ga(_ga)` and the unnamed-label branch), OTP-29.1.1.
    pub fn new(ga: &crate::beam_asm_global::BeamGlobalAssembler, num_labels: u32) -> Self {
        Self::with_logger(ga, num_labels, crate::common::BeamFileRef::default(), None)
    }

    /// `BeamModuleAssembler(ga, mod, num_labels, file)` with the logger of the base
    /// constructor attached first: with a logger, the labels are named `F/A` (from the file's
    /// exports and locals) or `label_N`.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:275-354 (BeamModuleAssembler::
    // BeamModuleAssembler) and :198-215 (BeamAssemblerCommon::setLogger), OTP-29.1.1.
    fn with_logger(
        ga: &crate::beam_asm_global::BeamGlobalAssembler,
        num_labels: u32,
        beam: crate::common::BeamFileRef,
        logger_file: Option<&Path>,
    ) -> Self {
        let mut this = Self::blank();
        this.ga = crate::beam_asm_global::GLOBAL_LABELS
            .iter()
            .map(|&label| ga.get_ptr(label))
            .collect();
        if let Some(path) = logger_file {
            this.set_logger_file(path);
        }
        this.raw_labels.reserve(num_labels as usize + 1);
        if this.has_logger() {
            // The named labels of the file sorted on the label id (`std::qsort(entries, ...)`).
            let mut named = if beam.is_null() {
                Vec::new()
            } else {
                beam.named_labels()
            };
            named.sort_by_key(|&(label, _)| label);
            let mut named = named.into_iter().peekable();
            for i in 1..num_labels {
                let name = match named.next_if(|&(label, _)| label == i) {
                    Some((_, name)) => name,
                    None => format!("label_{i}"),
                };
                let label = this.code.new_named_label(name);
                this.code.mark_beam_label(label);
                this.raw_labels.insert(i, label);
            }
        } else {
            // `rawLabels.emplace(i, a.new_label())`; every BEAM label is a veneer target
            // (`resolve_beam_label`).
            for i in 1..num_labels {
                let label = this.code.new_label();
                this.code.mark_beam_label(label);
                this.raw_labels.insert(i, label);
            }
        }
        if !beam.is_null() {
            // Create labels for the trampolines that unpack fun environments. `num_free == 0`
            // short-circuits directly to the target.
            for (index, lambda) in beam.lambdas().iter().enumerate() {
                let trampoline = if lambda.num_free > 0 {
                    this.code.new_label()
                } else {
                    this.raw_labels[&(lambda.label as u32)]
                };
                this.lambdas.entry(index as u32).or_default().trampoline = trampoline;
            }
        }
        this
    }

    /// `BeamModuleAssembler(ga, mod, num_labels, file)`: assembles against `ga` and `beam`
    /// without a `BeamCodeHeader` (tier-2 single-function emission).
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:275-368
    // (BeamModuleAssembler::BeamModuleAssembler(ga, mod, num_labels, file)), OTP-29.1.1.
    pub fn new_function(
        ga: &crate::beam_asm_global::BeamGlobalAssembler,
        num_labels: u32,
        beam: crate::common::BeamFileRef,
    ) -> Self {
        let mut this = Self::with_logger(ga, num_labels, beam, None);
        // `beam(file)`; a test assembler without a file keeps its own.
        #[cfg(test)]
        if !beam.is_null() {
            this.beam_file = beam;
        }
        #[cfg(not(test))]
        {
            this.beam_file = beam;
        }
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
            linear_sites: Vec::new(),
            entry_sites: Vec::new(),
            imports: Default::default(),
            lambdas: StdUnorderedMap::default(),
            beam_file: Default::default(),
            #[cfg(test)]
            test_file: crate::common::raw::TestBeamFile::new(),
            ga: Vec::new(),
            code_label_patches: Vec::new(),
            reg_cache: crate::regcache::RegCache::new(SCHEDULER_REGS, E),
            raw_labels: StdUnorderedMap::default(),
            coverage_lse: has_lse_at_runtime(),
            catch_patches: Vec::new(),
            dispatch_fragments: Vec::new(),
            code_header: None,
            may_load_nif: false,
            rodata: Vec::new(),
            last_error_offset: 0,
            functions: Vec::new(),
            current_label: None,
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
        self.code.set_logger(Logger::file(path));
    }

    /// `logger.file()`: whether a listing is being written.
    #[inline]
    pub fn has_logger(&self) -> bool {
        self.code.has_logger()
    }

    /// `comment(text)`: a `# text` line in the listing.
    // Port of erts/emulator/beam/jit/beam_jit_common.hpp:94-99 (BeamAssemblerCommon::comment),
    // OTP-29.1.1.
    pub fn comment(&mut self, text: &str) {
        self.code.comment(text);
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
        num_labels: u32,
        num_functions: usize,
        beam: crate::common::BeamFileRef,
        logger_file: Option<&Path>,
    ) -> Self {
        let mut this = Self::with_logger(ga, num_labels, beam, logger_file);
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
        this.code.emit(|e| e.align(2));
        this.code.bind(code_header);
        // `embed_zeros(sizeof(BeamCodeHeader) + sizeof(ErtsCodeInfo *) * num_functions)`; the
        // header ends with `functions[1]`, so the table has room for the module end.
        let size = std::mem::size_of::<BeamCodeHeader>() + 8 * num_functions;
        debug_assert_eq!(size % 8, 0);
        for _ in 0..size / 8 {
            this.code.data_u64(0);
        }
        this.code_header = Some((code_header, num_functions));
        this
    }

    /// Moves past an exception return address before the next line mapping is registered.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp, OTP-29.1.1.
    pub fn flush_last_error(&mut self) {
        if self.code.offset() == self.last_error_offset {
            self.code.emit(|emitter| {
                emitter.nop();
                Ok(())
            });
        }
    }

    /// Returns the current module-local machine-code offset.
    pub fn code_offset(&self) -> usize {
        self.code.offset()
    }

    /// `rawLabels.at(Lbl.get())` before the code buffer resolves branch reach.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:650-661, OTP-29.1.1.
    #[inline]
    pub fn resolve_beam_label(&self, label: ArgLabel) -> Label {
        self.raw_labels[&label.get()]
    }

    /// `lambdas[id].trampoline`.
    pub(super) fn lambda_label(&self, id: u32) -> Label {
        self.lambdas[&id].trampoline
    }

    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:959-967, OTP-29.1.1.
    pub(super) fn add_catch_patch(
        &mut self,
        relocation: usize,
        handler: crate::common::args::ArgCatch,
    ) {
        let label = u32::try_from(handler.get()).expect("catch label fits BeamLabel");
        let handler = self.resolve_beam_label(ArgLabel::new(label));
        self.catch_patches.push((relocation, handler));
    }

    /// Pads with NOPs to an 8-byte boundary, then binds a function's label: the start of its
    /// `i_func_info` slot.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:550-559 (emit_aligned_label and
    // emit_i_func_label), OTP-29.1.1.
    pub fn emit_i_func_label(&mut self, label: ArgLabel) {
        self.flush_last_error();
        self.emit_aligned_label(label, ArgVal::word(8).r#as());
    }

    /// `a.align(AlignMode::kCode, alignment)`: NOP padding up to `alignment` bytes.
    pub(super) fn align_code(&mut self, alignment: usize) {
        while !self.code.offset().is_multiple_of(alignment) {
            self.code.emit(|e| {
                e.nop();
                Ok(())
            });
        }
    }

    /// Binds a BEAM label at the current offset.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:541-548 (emit_label), OTP-29.1.1.
    pub fn emit_label(&mut self, label: ArgLabel) {
        let label = self.resolve_beam_label(label);
        self.current_label = Some(label);
        self.code.bind(label);
        self.reg_cache.invalidate_all();
    }

    /// `emit_on_load`: the function whose entry label was bound last is the `-on_load`
    /// function.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:561-563 (emit_on_load),
    // OTP-29.1.1.
    pub fn emit_on_load(&mut self) {
        self.on_load = self.current_label;
    }

    /// `aligned_label Label Alignment`: the function entry (ops.tab rewrites `func_prologue`
    /// to it), bound after `Alignment` bytes of padding.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:550-554 (emit_aligned_label),
    // OTP-29.1.1.
    pub fn emit_aligned_label(&mut self, label: ArgLabel, alignment: ArgWord) {
        self.align_code(usize::try_from(alignment.get()).expect("code alignment fits usize"));
        self.emit_label(label);
    }

    /// Emits `b.cond` to this module's dispatch stub of the process-wide fragment `target`.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:724, OTP-29.1.1.
    pub(super) fn fragment_branch_cond(&mut self, cond: Cond, target: usize) {
        let label = self.fragment_label(target);
        self.code.b_cond(cond, label);
    }

    /// Emits a non-linking branch to a process-wide fragment through this module's dispatch stub.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:724, OTP-29.1.1.
    pub(super) fn fragment_branch(&mut self, target: usize) {
        let label = self.fragment_label(target);
        self.code.b(label);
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

    /// The dispatch stubs of the fragments a single function calls, emitted after its code
    /// as `emit_int_code_end` emits a module's.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:583-609 (emit_int_code_end),
    // OTP-29.1.1.
    pub fn emit_dispatch_table(&mut self) {
        self.flush_dispatch_fragments();
    }

    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:585, OTP-29.1.1.
    fn flush_dispatch_fragments(&mut self) {
        const DISP_UNKNOWN: usize = (32 << 10) - 4 - arinsal_a64::buf::STUB_CHECK_INTERVAL;
        self.code.mark_unreachable();
        self.code
            .flush_pending_stubs(self.dispatch_fragments.len() * 32 + DISP_UNKNOWN);
        for (target, label) in std::mem::take(&mut self.dispatch_fragments) {
            self.code.bind(label);
            self.code.emit(|e| emit_dispatch_stub(e, target));
        }
        self.code.mark_unreachable();
    }

    /// Emits the patchable native entry trampoline used by local call tracing.
    ///
    /// Disabled, `b next` skips the call of the shared breakpoint fragment. Enabled, the
    /// branch becomes a NOP and the fragment runs the breakpoint, then returns to `next`.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:231-250
    // (emit_i_breakpoint_trampoline), OTP-29.1.1.
    pub fn emit_i_breakpoint_trampoline(&mut self) {
        self.emit_enter_frame();
        let next = self.code.new_label();
        self.code.b(next);
        if self.code_header.is_some() {
            let fragment = self.ga(GlobalLabels::IBreakpointTrampolineShared);
            self.fragment_call(fragment);
        } else {
            // A NIF stub (no code header): the trampoline is never used as-is, but its space
            // is reserved.
            self.code.emit(|e| {
                e.udf(0xB1F);
                Ok(())
            });
        }
        self.code.bind(next);
        debug_assert_eq!(
            self.current_label
                .and_then(|label| self.code.label_offset(label))
                .map(|entry| entry + BEAM_ASM_FUNC_PROLOGUE_SIZE),
            Some(self.code.offset())
        );
    }
    /// Emits the patchable line-breakpoint prologue that follows `i_debug_line`.
    ///
    /// Disabled, `b next` skips the shared line-breakpoint fragment. Enabled, the branch
    /// becomes a NOP and the fragment calls `erts_internal:breakpoint/4` in native code.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:337-348
    // (emit_i_line_breakpoint_trampoline), OTP-29.1.1.
    pub fn emit_i_line_breakpoint_trampoline(&mut self) {
        let fragment = self.ga(GlobalLabels::ILineBreakpointTrampolineShared);
        let next = self.code.new_label();
        self.code.b(next);
        self.fragment_call(fragment);
        self.code.bind(next);
    }

    /// Pads the function that ends here to `BEAM_NATIVE_MIN_FUNC_SZ` words from its entry, so
    /// a later `load_nif` can copy its `call_nif` stub over the body.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:163-173 (emit_i_nif_padding),
    // OTP-29.1.1.
    pub fn emit_i_nif_padding(&mut self) {
        let minimum_size = std::mem::size_of::<u64>() * BEAM_NATIVE_MIN_FUNC_SZ;
        let info = *self
            .functions
            .last()
            .expect("i_nif_padding follows a function");
        let entry = self.resolve_beam_label(ArgLabel::new(info + 1));
        let prev_func_start = self
            .code
            .label_offset(entry)
            .expect("function entry is bound");
        let diff = self.code.offset() - prev_func_start;
        if diff < minimum_size {
            self.code.emit(|e| {
                for _ in 0..(minimum_size - diff) / 4 {
                    e.embed_uint32(0);
                }
                Ok(())
            });
        }
    }

    /// Emits `call_bif_mfa M F A`, the body of a BIF export: ARG3 = this function's entry,
    /// ARG2 = its `ErtsCodeMFA`, ARG4 = `func` (`bif_table[e->bif_number].f` of the active
    /// export), then a branch to `call_bif_shared`.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:820-838 (emit_call_bif_mfa), OTP-29.1.1.
    pub fn emit_call_bif_mfa(&mut self, m: ArgAtom, f: ArgAtom, a: ArgWord) {
        let atom = |arg: ArgAtom| {
            arinsal_term::Term::from_immed_word(arg.get()).and_then(arinsal_term::Term::as_atom)
        };
        let (Some(m), Some(f)) = (atom(m), atom(f)) else {
            unreachable!("call_bif_mfa module or function")
        };
        // `e = erts_active_export_entry(M, F, A); ASSERT(e != NULL && e->bif_number != -1)`.
        let arity = u32::try_from(a.get()).expect("BIF arity fits Uint");
        let bif_number = arinsal_beamops::erts_active_export_entry((m, f, arity))
            .and_then(|e| usize::try_from(e.bif_number()).ok())
            .expect("call_bif_mfa of a function that is not a BIF");
        let func = arinsal_beamops::bif_table[bif_number].f as usize;
        let call_bif_shared = self.ga(GlobalLabels::CallBifShared);
        let Some(current) = self.current_label else {
            unreachable!("call_bif_mfa has no function entry")
        };
        self.code.adr(Gpr::x(2), current);
        self.code.emit(|e| {
            e.sub_imm(
                Gpr::x(1),
                Gpr::x(2),
                core::mem::size_of::<crate::bif::ErtsCodeMfa>() as u16,
                false,
            )
        });
        if self.has_logger() {
            let atoms = arinsal_term::global_atoms();
            let text = |atom| atoms.text(atom);
            let line = format!("HBIF: {}:{}/{}", text(m), text(f), arity);
            self.comment(&line);
        }
        self.code.emit(|e| e.mov_const(Gpr::x(3), func as u64));
        self.fragment_branch(call_bif_shared)
    }

    /// Emits `call_nif Func NifMod DirtyFunc`: a branch over the three words of an
    /// `ErtsNativeFunc` (`func`, `m`, `dfunc`), then the jump to `call_nif_yield_helper` with
    /// the function's entry in ARG3. `load_nif` copies the sequence over function
    /// bodies, so it is position-independent.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:956-992 (emit_call_nif), OTP-29.1.1.
    pub fn emit_call_nif(&mut self, func: ArgWord, nif_mod: ArgWord, dirty_func: ArgWord) {
        let current = self.current_label.expect("call_nif has no function entry");
        let dispatch = self.code.new_label();
        self.code.b(dispatch);
        // Everything before this, including the breakpoint trampoline, is the
        // `call_bif_nif` field of ErtsNativeFunc.
        debug_assert!(self.code.offset().is_multiple_of(8));
        self.code.emit(|e| {
            e.embed_uint64(func.get());
            e.embed_uint64(nif_mod.get());
            e.embed_uint64(dirty_func.get());
            Ok(())
        });
        // `call_nif_yield_helper` computes the address of `dispatch` from this.
        debug_assert_eq!(
            self.code
                .label_offset(current)
                .map(|entry| self.code.offset() - entry),
            Some(BEAM_ASM_NFUNC_SIZE + 24)
        );
        self.code.bind(dispatch);
        self.code.adr(Gpr::x(2), current);
        // pic_jmp (beam_asm.hpp): an absolute jump, the copy runs from another address.
        let helper = self.ga(GlobalLabels::CallNifYieldHelper) as u64;
        self.code.emit(|e| {
            e.mov_const(SUPER_TMP, helper)?;
            e.br(SUPER_TMP)
        });
    }

    /// Emits the `ErtsCodeInfo` slot that precedes a function's entry: the `bl` into the shared
    /// function clause fragment, the breakpoint flag, the generic breakpoint word and the MFA.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:499-540 (emit_i_func_info) and
    // 484-497 (emit_i_func_info_shared), OTP-29.1.1: the `bl` return address points four bytes
    // into the slot, where the global fragment derives the MFA and sets `c_p->current`.
    pub fn emit_i_func_info(
        &mut self,
        label: ArgWord,
        module: ArgAtom,
        function: ArgAtom,
        arity: ArgWord,
    ) {
        // The loader and emulator encode this label as a word (`i_func_info_IaaI`).
        self.functions
            .push(u32::try_from(label.get()).expect("function label fits BeamLabel"));
        let start = self.code.offset();
        if self.code_header.is_some() {
            self.fragment_call(self.ga(GlobalLabels::FuncInfoShared));
        } else {
            // `code_header.is_valid()` is false when erts builds the temporary NIF stub.
            self.code.emit(|encoder| {
                encoder.udf(0xF1F0);
                Ok(())
            });
        }
        self.code.emit(|e| {
            e.embed_uint32(0);
            e.embed_uint64(0);
            e.embed_uint64(module.get());
            e.embed_uint64(function.get());
            e.embed_uint64(arity.get());
            Ok(())
        });
        debug_assert_eq!(self.code.offset() - start, FUNC_INFO_BYTES);
    }
    /// Loads the `Export` of the import-table entry `index` through a patch slot the finalize
    /// fills.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:971 (`imports[index].patches`
    // of a moved import), OTP-29.1.1.
    pub(super) fn load_import(&mut self, dst: Gpr, index: u32) {
        if let Some(relocation) =
            self.code
                .ldr_patched_constant(dst, Type::Export as u8, u64::from(index))
        {
            self.imports.entry(index).or_default().push(relocation);
        }
    }
    /// Dispatches a light BIF without manufacturing an Erlang stack frame.
    ///
    /// Port of erts/emulator/beam/jit/arm/instr_bif.cpp:595-610 (emit_call_light_bif), OTP-29.1.1.
    /// The reduction check, the error pc and the trap continuation live in the shared
    /// fragment, the same place as `call_light_bif_shared`. ARG3 is the entry, ARG4 the
    /// export and ARG8 the BIF. The export is the one of import `import`.
    pub fn dispatch_light_bif(&mut self, fragment: usize, import: u32, bif: usize) {
        self.light_bif_call(fragment, bif, |this| this.load_import(Gpr::x(3), import))
    }

    /// `dispatch_light_bif` for a call whose export is a fixed address, not an import
    /// (`BIF_TRAP_EXPORT(BIF_send_2)` of `send`).
    pub(super) fn dispatch_light_bif_export(&mut self, fragment: usize, export: usize, bif: usize) {
        self.light_bif_call(fragment, bif, |this| {
            this.code.ldr_literal(Gpr::x(3), export as u64);
        })
    }

    pub(super) fn light_bif_call(
        &mut self,
        fragment: usize,
        bif: usize,
        load_export: impl FnOnce(&mut Self),
    ) {
        let entry = self.code.new_label();
        self.code.bind(entry);
        // ARG4 = export and ARG8 = BIF, from the literal pool. ARG3 = this entry (the address
        // a yield resumes at).
        load_export(self);
        if bif != 0 {
            self.code.ldr_literal(Gpr::x(7), bif as u64);
        }
        self.code.adr(Gpr::x(2), entry);
        // One module-local veneer per fragment. `x30` is the next instruction.
        self.fragment_call(fragment)
    }
    /// `erlang:hibernate/0`: `erts_hibernate` shrinks the process, then it schedules out
    /// through `dispatch_return` and resumes after the instruction with `ok` in XREG0.
    // Port of erts/emulator/beam/jit/arm/instr_trace.cpp:222-239 (emit_i_hibernate),
    // OTP-29.1.1.
    pub fn emit_i_hibernate(&mut self) {
        let update = crate::Update::REDUCTIONS
            .union(crate::Update::HEAP)
            .union(crate::Update::STACK);
        crate::emit_enter_runtime(&mut self.code, 0, update);
        self.code.emit(|e| {
            e.mov_reg(Gpr::x(0), C_P)?;
            crate::arm::beam_asm::load_x_reg_array(e, Gpr::x(1))?;
            e.mov_reg(Gpr::x(2), Gpr::xzr())
        });
        self.fragment_call(crate::rt::addr(crate::raw::erts_hibernate as *const ()));
        crate::emit_leave_runtime(&mut self.code, 0, update);
        let ok = arinsal_term::Term::atom(arinsal_term::atoms::OK).tagged_word();
        self.code.emit(|e| {
            e.ldr_uoff(Gpr::w(8), C_P, process::FLAGS as u32)?;
            e.and_imm(
                Gpr::w(8),
                Gpr::w(8),
                u64::from((!arinsal_term::pflags::F_HIBERNATE_SCHED).bits()),
            )?;
            e.str_uoff(Gpr::w(8), C_P, process::FLAGS as u32)?;
            e.mov_const(XREGS[0], ok)
        });
        self.fragment_call(self.ga(GlobalLabels::DispatchReturn))
    }
    /// Emits a direct call to a module-local stub for a process-wide executable fragment.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1440-1454 and
    // beam_asm_module.cpp:596-603,724-732 (fragment_call / resolve_fragment), OTP-29.1.1.
    pub(super) fn fragment_call(&mut self, target: usize) {
        let label = self.fragment_label(target);
        self.code.bl(label);
    }
    /// `emit_raise_exception()`: the return address of the fragment call is the error address.
    // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:239-254
    // (BeamModuleAssembler::emit_raise_exception), OTP-29.1.1.
    pub(super) fn branch_error(&mut self) {
        self.fragment_call(self.ga(GlobalLabels::RaiseExceptionNullExp));
        // `line` instructions need the latest offset that may throw an exception.
        self.last_error_offset = self.code.offset();
    }

    /// `emit_raise_exception(&mfa)`: the BIF MFA the stacktrace names travels in ARG4.
    // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:243-254
    // (BeamModuleAssembler::emit_raise_exception), OTP-29.1.1.
    pub(super) fn branch_error_with_mfa(&mut self, mfa: &'static arinsal_term::ErtsCodeMfa) {
        self.code
            .ldr_literal(Gpr::x(3), std::ptr::from_ref(mfa) as u64);
        self.fragment_call(self.ga(GlobalLabels::RaiseException));
        self.last_error_offset = self.code.offset();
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
    ) {
        debug_assert!(args.len() <= 5, "runtime hook has too many arguments");
        crate::emit_enter_runtime(&mut self.code, live, update);
        self.code.emit(|e| {
            e.mov_reg(Gpr::x(0), C_P)?;
            for (index, arg) in args.iter().copied().enumerate() {
                move_hook_arg(e, Gpr::x(index as u8 + 1), arg)?;
            }
            Ok(())
        });
        self.fragment_call(helper);
        crate::emit_leave_runtime(&mut self.code, live, update);
    }

    /// Checks whether pending branch/literal stubs need to be emitted.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:796-814, OTP-29.1.1
    pub fn check_pending_stubs(&mut self) {
        self.code.check_pending_stubs();
    }

    /// Marks this point unreachable and flushes stubs about to fall out of range; used
    /// within BEAM instructions that end in a branch followed by a label.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:877-880
    // (mark_unreachable_check_pending_stubs), OTP-29.1.1.
    pub(crate) fn mark_unreachable_check_pending_stubs(&mut self) {
        self.code.mark_unreachable();
        self.check_pending_stubs()
    }

    /// Emits an encoded instruction sequence for specialized operations not yet wrapped here.
    pub fn emit_raw(
        &mut self,
        encode: impl FnOnce(&mut Emitter) -> Result<(), arinsal_a64::enc::EncodeError>,
    ) {
        self.code.emit(encode);
    }

    /// `codegen(allocator, &executable, &writable, in_hdr, &out_exec_hdr, &out_rw_hdr)`:
    /// moves the module into executable memory (the text, which starts with the code header,
    /// then the `.rodata` section), copies `in_hdr` into the module's header and fills its
    /// `on_load` and function table (each function's `ErtsCodeInfo`, then the end of the
    /// module code). Returns the unsealed span and the executable header address. The
    /// assembler keeps the placement for the `get_code` and `patch_*` calls of
    /// `beam_load_finish_emit` and `beam_load_finalize_code`.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:217-256 (BeamModuleAssembler::codegen)
    // and 108-140 (BeamAssembler::codegen), jit/beam_jit_main.cpp:620-633 (beamasm_codegen),
    // OTP-29.1.1.
    pub fn codegen(&mut self, in_hdr: &BeamCodeHeader) -> (CodeMemory, usize) {
        let (code_header, num_functions) = self
            .code_header
            .expect("module assembler has no code header");
        debug_assert!(
            self.functions.len() <= num_functions,
            "more functions than the code header holds"
        );
        let flat = self
            .flatten()
            // ERTS_ASSERT (beam_jit_common.cpp:92-93, BeamAssemblerCommon::codegen).
            .unwrap_or_else(|error| panic!("Could not flatten code: {error}"));
        let total_bytes = flat.total_bytes;
        let code_bytes_len = flat.code_bytes_len;
        // Port of erts/emulator/beam/jit/beam_jit_common.cpp (BeamAssemblerCommon::codegen).
        let mut memory = CodeMemory::new(total_bytes + 16).expect("Failed to allocate module code");
        let code_base = memory.as_ptr() as usize;
        let writable = &mut memory.writable()[..total_bytes];
        self.place(flat, code_base, writable);
        // `code_hdr_rw` is the header in the writable view at
        // `code.label_offset_from_base(code_header)`; `in_hdr`, `on_load` and the function
        // table go through it.
        let header_offset = self.placed().labels[&code_header];
        let mut hdr = *in_hdr;
        hdr.on_load = self.get_on_load().unwrap_or(0);
        let mut head = hdr.head_words().to_vec();
        for &label in &self.functions {
            let ci = self.get_code(label);
            head.push(ci as u64);
        }
        // `module_end = code.base_address() + a.offset()`.
        let module_end = code_base + code_bytes_len;
        head.push(module_end as u64);
        let header = &mut writable[header_offset..header_offset + head.len() * 8];
        for (chunk, word) in header.as_chunks_mut::<8>().0.iter_mut().zip(&head) {
            *chunk = word.to_le_bytes();
        }
        let code_hdr = memory.ptr_at(header_offset) as usize;
        (memory, code_hdr)
    }

    /// The first half of `BeamAssemblerCommon::codegen`: flattens the text and lays out the
    /// `.rodata` section after it, giving the size the allocation must hold.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:87-106 (BeamAssemblerCommon::codegen:
    // `code.flatten()`, `code.resolveCrossSectionFixups()`, `code.codeSize()`), OTP-29.1.1.
    pub(super) fn flatten(&mut self) -> Result<Flattened, arinsal_a64::buf::BufferError> {
        let (words, labels, literal_relocations) =
            self.code.finish_with_labels_and_relocations()?;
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
        Ok(Flattened {
            words,
            labels,
            literal_relocations,
            code_bytes_len,
            rodata_offset,
            rodata_at,
            total_bytes,
        })
    }

    /// The second half of `BeamAssemblerCommon::codegen`: relocates the flattened code to
    /// `code_base` and copies it through `writable` (the span's writable view of
    /// `total_bytes`), then keeps the placement for `get_code` and the `patch_*` calls.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:108-140 (BeamAssemblerCommon::codegen:
    // `code.relocateToBase`, `code.copyFlattenedData`), OTP-29.1.1.
    pub(super) fn place(&mut self, flat: Flattened, code_base: usize, writable: &mut [u8]) {
        let Flattened {
            mut words,
            labels,
            literal_relocations,
            code_bytes_len,
            rodata_offset,
            rodata_at,
            total_bytes,
        } = flat;
        let sections: Vec<(&'static str, usize)> = self
            .rodata
            .iter()
            .zip(&rodata_at)
            .map(|((label, _), &at)| (*label, at))
            .collect();
        // Port of erts/emulator/beam/jit/beam_jit_common.cpp:130-133 (codegen), OTP-29.1.1.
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
        for ((_, data), &at) in rodata_sections.iter().zip(&rodata_at) {
            writable[at..at + data.len()].copy_from_slice(data);
        }
        let (text, rodata) = writable[..total_bytes].split_at_mut(rodata_offset);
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
        // BeamAssemblerCommon::codegen prints the size to its FileLogger in DEBUG builds.
        if cfg!(debug_assertions)
            && let Some(logger @ Logger::File(_)) = self.code.logger_mut()
        {
            logger.log(&format!("; CODE_SIZE: {total_bytes}\n"));
        }
        self.placed = Some(Placed {
            base: code_base,
            text_size: code_bytes_len,
            rodata_offset,
            rodata_size: total_bytes - rodata_offset,
            labels,
            literal_relocations,
            sections,
        });
    }

    /// The offset of a bound `label` from the base the code was placed at.
    pub(super) fn label_offset_from_base(&self, label: Label) -> Option<usize> {
        self.placed.as_ref()?.labels.get(&label).copied()
    }

    pub(super) fn placed(&self) -> &Placed {
        self.placed.as_ref().expect("module is not generated")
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

    /// `getCodeSize()`: the size of the whole module image.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1138-1141 (getCodeSize), OTP-29.1.1.
    pub fn get_code_size(&self) -> usize {
        let placed = self.placed();
        placed.rodata_offset + placed.rodata_size
    }

    /// `getCodeHeader()`: the executable address of the module header after codegen.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:494-496 (getCodeHeader), OTP-29.1.1.
    pub fn get_code_header(&self) -> usize {
        let (header, _) = self
            .code_header
            .expect("module assembler has no code header");
        let placed = self.placed();
        placed.base + placed.labels[&header]
    }

    /// `getCode(BeamLabel)`: the executable address of a BEAM label after codegen.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:74-77 (getCode), OTP-29.1.1.
    pub fn get_code(&self, label: u32) -> usize {
        let label = self.resolve_beam_label(ArgLabel::new(label));
        let placed = self.placed();
        placed.base + placed.labels[&label]
    }

    /// Beyond erts: at the end of the module's code, each entry site `confirmed` holds for
    /// becomes a threading site; the others stay the stock fun calls they are. The listing
    /// ends with one `# entry site N confirmed` line per confirmed site.
    pub fn confirm_entry_sites(&mut self, confirmed: impl Fn(u32) -> bool) {
        for (offset, slot, entry) in std::mem::take(&mut self.entry_sites) {
            if confirmed(entry) {
                self.linear_sites.push((offset, slot));
                if self.has_logger() {
                    self.comment(&format!("entry site {entry} confirmed"));
                }
            }
        }
    }

    /// Beyond erts: the number of threading sites, known once the module's code is emitted.
    pub fn linear_site_count(&self) -> usize {
        self.linear_sites.len()
    }

    /// Beyond erts: the return address and fun Y slot of every threading site, after codegen.
    pub fn linear_sites(&self) -> Vec<(usize, u16)> {
        let placed = self.placed();
        self.linear_sites
            .iter()
            .map(|&(offset, slot)| (placed.base + offset, slot))
            .collect()
    }

    /// `getLambda(index)`: the code of lambda `index` (its trampoline).
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:79-82 (getLambda), OTP-29.1.1.
    pub fn get_lambda(&self, index: u32) -> Option<usize> {
        let label = self.lambdas.get(&index)?.trampoline;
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
        let placed = self.placed.as_ref()?;
        Some(placed.base + *placed.labels.get(&self.on_load?)? - FUNC_INFO_BYTES)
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
    pub(super) fn literal_site(placed: &Placed, relocation: usize) -> usize {
        placed.literal_relocations[relocation]
    }

    /// `rw_base + getOffset(patch.where)`: the span offset of a literal patch.
    fn patch_site(placed: &Placed, patch: Patch) -> usize {
        match patch {
            Patch::Pool(relocation) => Self::literal_site(placed, relocation),
            Patch::Text(offset) => offset,
            Patch::Rodata(word) => placed.rodata_offset + word * 8,
        }
    }

    /// `sys_memcpy(rw_base + at, bytes)`: a store into the writable view `rw_base` of the
    /// module's span; the caller flushes the instruction cache once after all patches
    /// (`beamasm_flush_icache`), as erts does.
    pub(super) fn store(rw: &mut [u8], at: usize, bytes: &[u8]) {
        rw[at..at + bytes.len()].copy_from_slice(bytes);
    }

    /// `patchCatches(rw_base)`: allocates a catch index for every `catch` handler, chaining
    /// them from `BEAM_CATCHES_NIL`, and patches each literal-pool word with its catch tag.
    /// Returns the head of the module's catch chain.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:506-531 (patchCatches), OTP-29.1.1.
    pub fn patch_catches(&self, rw: &mut [u8]) -> u32 {
        let placed = self.placed();
        let mut catch_no = crate::raw::BEAM_CATCHES_NIL;
        for &(relocation, handler) in &self.catch_patches {
            let handler = placed.base
                + *placed
                    .labels
                    .get(&handler)
                    .expect("catch handler is unbound");
            catch_no = crate::raw::beam_catches_cons_nil(handler, catch_no);
            let tag = crate::catch::make_catch(catch_no);
            // With the current tag scheme, more than 33 million catches can exist at once.
            assert!(tag >> 31 == 0, "catch table exhausted");
            Self::store(
                rw,
                Self::literal_site(placed, relocation),
                &tag.to_le_bytes(),
            );
        }
        catch_no
    }

    /// `patchImport(rw_base, index, import)`: the `Export` into every use of the import
    /// entry `index`.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:533-543 (patchImport), OTP-29.1.1.
    pub fn patch_import(&self, rw: &mut [u8], index: u32, import: usize) {
        let placed = self.placed();
        for &relocation in self.imports.get(&index).into_iter().flatten() {
            Self::store(
                rw,
                Self::literal_site(placed, relocation),
                &import.to_le_bytes(),
            );
        }
    }

    /// `patchLambda(rw_base, index, fe)`: the fun entry `fe` into every use of lambda `index`.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:545-555 (patchLambda), OTP-29.1.1.
    pub fn patch_lambda(&self, rw: &mut [u8], index: u32, fe: usize) {
        let placed = self.placed();
        for &patch in &self.lambdas[&index].patches {
            Self::store(rw, Self::patch_site(placed, patch), &fe.to_le_bytes());
        }
    }

    /// `patchLiteral(rw_base, index, lit)`: the moved literal `lit` into every use of `index`.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:557-567 (patchLiteral), OTP-29.1.1.
    pub fn patch_literal(&self, rw: &mut [u8], index: i64, lit: u64) {
        let placed = self.placed();
        for &patch in self.literals.get(&index).into_iter().flatten() {
            Self::store(rw, Self::patch_site(placed, patch), &lit.to_le_bytes());
        }
    }

    /// `patchStrings(rw_base, string_table)`: the address of each string in the module's
    /// string table into its uses.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:569-579 (patchStrings), OTP-29.1.1.
    pub fn patch_strings(&self, rw: &mut [u8], string_table: usize) {
        let placed = self.placed();
        for &(index, relocation, _) in &self.strings {
            let pointer = string_table as u64 + index;
            Self::store(
                rw,
                Self::literal_site(placed, relocation),
                &pointer.to_le_bytes(),
            );
        }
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
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:612-618 (emit_line), OTP-29.1.1.
    pub fn emit_line(&mut self, _loc: ArgWord) {
        self.flush_last_error()
    }

    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:620-624 (emit_func_line), OTP-29.1.1.
    pub fn emit_func_line(&mut self, _loc: ArgWord) {}

    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp (emit_empty_func_line),
    // OTP-29.1.1.
    pub fn emit_empty_func_line(&mut self) {}

    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:626-628 (emit_executable_line),
    // OTP-29.1.1.
    pub fn emit_executable_line(&mut self, _loc: ArgWord, _index: ArgWord) {}

    /// `int_code_end`: binds `code_end` (the end of the last function), then the dispatch
    /// table of the fragments the module calls and every remaining stub.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:583-609 (emit_int_code_end),
    // OTP-29.1.1.
    pub fn emit_int_code_end(&mut self) {
        let code_end = self.code.new_label();
        self.code.bind(code_end);
        self.code_end = Some(code_end);
        self.emit_nyi(c"int_code_end");
        self.flush_dispatch_fragments();
        // Emit all remaining stubs.
        self.code.flush_pending_stubs(usize::MAX);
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
    pub fn emit_i_flush_stubs(&mut self) {
        self.code.flush_stubs_before_function();
    }
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp (emit_nif_start), OTP-29.1.1.
    pub fn emit_nif_start(&mut self) {}
    /// `emit_nyi(msg)`: a call to `i_emit_nyi`, which halts the emulator.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:437-444 (emit_nyi), OTP-29.1.1.
    pub(crate) fn emit_nyi(&mut self, msg: &'static core::ffi::CStr) {
        emit_enter_runtime(&mut self.code, 0, Update::NONE);
        self.code.emit(|e| e.mov_const(ARG1, msg.as_ptr() as u64));
        self.fragment_call(crate::rt::addr(crate::raw::i_emit_nyi as *const ()));
    }

    /// `i_debug_breakpoint`: only ever used as an address, never executed.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:634-636 (emit_i_debug_breakpoint),
    // OTP-29.1.1.
    pub fn emit_i_debug_breakpoint(&mut self) {
        self.emit_nyi(c"i_debug_breakpoint should never be called")
    }

    /// `i_generic_breakpoint`: only ever used as an address, never executed.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:638-640
    // (emit_i_generic_breakpoint), OTP-29.1.1.
    pub fn emit_i_generic_breakpoint(&mut self) {
        self.emit_nyi(c"i_generic_breakpoint should never be called")
    }

    /// `trace_jump`: only ever used as an address, never executed.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:642-644 (emit_trace_jump),
    // OTP-29.1.1.
    pub fn emit_trace_jump(&mut self, _arg: ArgWord) {
        self.emit_nyi(c"trace_jump should never be called")
    }

    /// `call_error_handler`: only ever used as an address, never executed.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:646-648
    // (emit_call_error_handler), OTP-29.1.1.
    pub fn emit_call_error_handler(&mut self) {
        self.emit_nyi(c"call_error_handler should never be called")
    }
}

#[cfg(all(test, target_arch = "aarch64"))]
mod runtime_sync_tests {
    use super::*;

    #[test]
    fn beam_labels_invalidate_the_register_cache_at_the_same_offset() {
        let mut assembler = BeamModuleAssembler::blank();
        let local = assembler.code.new_label();
        for id in 1..=2 {
            let label = assembler.code.new_label();
            assembler.raw_labels.insert(id, label);
        }
        let reg = Gpr::x(9);
        let slot = crate::regcache::Slot { base: E, offset: 0 };

        assembler.str_cache(reg, slot);
        let offset = assembler.code.offset();
        assembler.code.bind(local);
        assembler.ldr_cached(reg, slot);
        similar_asserts::assert_eq!(assembler.code.offset(), offset);

        assembler.emit_label(ArgLabel::new(1));
        assert!(!assembler.cache_valid());
        assembler.ldr_cached(reg, slot);
        similar_asserts::assert_eq!(assembler.code.offset(), offset + 4);

        assembler.emit_aligned_label(ArgLabel::new(2), ArgVal::word(8).r#as());
        assert!(!assembler.cache_valid());
        assembler.ldr_cached(reg, slot);
        similar_asserts::assert_eq!(assembler.code.offset(), offset + 8);
    }

    #[test]
    fn disabled_line_breakpoint_branches_past_the_fragment_call() {
        let mut assembler = BeamModuleAssembler::blank();
        let mut ga = vec![None; crate::beam_asm_global::GLOBAL_LABELS.len()];
        ga[GlobalLabels::ILineBreakpointTrampolineShared as usize] = Some(0x1000);
        assembler.ga = ga;
        assembler.emit_i_debug_line(
            ArgVal::word(7).r#as(),
            ArgVal::word(1).r#as(),
            ArgVal::word(9).r#as(),
        );
        let branch = assembler.code.offset();
        assembler.emit_i_line_breakpoint_trampoline();
        let next = assembler.code.offset();
        similar_asserts::assert_eq!(branch % 8, 0);
        assert!(next - branch > 4);
        // The fragment call goes through a dispatch stub, bound when the stubs are flushed.
        assembler.flush_dispatch_fragments();
        let (words, _) = assembler.code.finish_with_labels().unwrap();
        similar_asserts::assert_eq!(
            words[branch / 4],
            0x1400_0000 | ((next - branch) / 4) as u32
        );
    }
}
