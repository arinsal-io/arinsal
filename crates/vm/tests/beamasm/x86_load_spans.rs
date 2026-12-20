//! A module loaded on this node through the real loader (`beamfile_read`,
//! `beam_load_prepare_emit`, the `load_code` loop with the transformation engine and
//! `beam_load_emit_op`), recording the code each instruction emitted into `stp->ba`, so that
//! the x86 code can be byte-compared with erts' `+JDdump` listing instruction by instruction.
//! The loop is the loader's own `load_code` (erts/emulator/beam/beam_load.c, OTP-29.1.1),
//! recording through `arinsal_beamjit::replay_code`.

use arinsal_beamops::{CoverageMode, LoaderState};
use arinsal_term::{Term, global_atoms};
use arinsal_x64::buf::Section;
use std::ops::Range;

/// The code one specific instruction emitted.
#[derive(Clone, Debug)]
pub(crate) struct OpSpan {
    /// `module:function/arity` of the function the instruction belongs to (empty before the
    /// first `i_func_info`).
    pub function: String,
    /// `opc[specific_op].name`, the listing's spelling (`i_move_sd`).
    pub name: &'static str,
    /// The instruction's bytes in the text section.
    pub code: Range<usize>,
    /// The instruction's bytes in the read-only data section.
    pub data: Range<usize>,
}

/// A prepared module: `stp` with its module assembler (`stp->ba`), before codegen.
pub(crate) struct Loaded {
    pub stp: Box<LoaderState>,
    pub spans: Vec<OpSpan>,
}

impl Loaded {
    /// `stp->ba`.
    pub fn ba(&self) -> &arinsal_beamasm::beam_asm_module::BeamModuleAssembler {
        arinsal_beamjit::beamasm_ba(&self.stp).expect("stp->ba of beam_load_prepare_emit")
    }

    /// `stp->ba`, to generate code with.
    pub fn ba_mut(&mut self) -> &mut arinsal_beamasm::beam_asm_module::BeamModuleAssembler {
        arinsal_beamjit::beamasm_ba_mut(&mut self.stp).expect("stp->ba of beam_load_prepare_emit")
    }

    /// The text section emitted so far.
    pub fn code(&self) -> Vec<u8> {
        self.ba().asm.a.bytes(Section::Code).to_vec()
    }
}

impl Drop for Loaded {
    fn drop(&mut self) {
        // `beam_load_prepared_dtor`: the assembler goes first.
        arinsal_beamjit::beamasm_delete_assembler(&mut self.stp);
    }
}

fn offsets(stp: &LoaderState) -> (usize, usize) {
    let a = &arinsal_beamjit::beamasm_ba(stp)
        .expect("stp->ba of beam_load_prepare_emit")
        .asm
        .a;
    (a.bytes(Section::Code).len(), a.bytes(Section::Data).len())
}

/// The spans of the instructions `load_code` emits, by function.
struct Spans {
    module: String,
    function: String,
    at: (usize, usize),
    spans: Vec<OpSpan>,
}

/// Every instruction is loaded and emitted, as in the load.
impl arinsal_beamjit::Replay for Spans {
    fn read(
        &mut self,
        _: &LoaderState,
        _: i32,
        _: &[arinsal_beamops::BeamOpArg],
    ) -> arinsal_beamops::ReadStep {
        arinsal_beamops::ReadStep::Load
    }

    fn emit(&mut self, _: &mut LoaderState, _: u16) -> bool {
        true
    }

    fn record(
        &mut self,
        stp: &LoaderState,
        specific: u16,
        _: &[arinsal_beamasm::common::args::ArgVal],
    ) -> bool {
        Spans::record(self, stp, specific);
        true
    }
}

impl Spans {
    fn record(&mut self, stp: &LoaderState, specific: u16) {
        let (name, _) = arinsal_beamops::specific_op(specific).expect("a specific instruction");
        if name.starts_with("i_func_info") {
            let function = Term::from_immed_word(stp.function)
                .and_then(Term::as_atom)
                .map(|atom| global_atoms().text(atom))
                .unwrap_or("?");
            self.function = format!("{}:{function}/{}", self.module, stp.arity);
        }
        let next = offsets(stp);
        let (code_start, data_start) = std::mem::replace(&mut self.at, next);
        let (code_end, data_end) = next;
        self.spans.push(OpSpan {
            function: self.function.clone(),
            name,
            code: code_start..code_end,
            data: data_start..data_end,
        });
    }
}

/// Loads `bytes` up to the end of `load_code` on the running node (`crate::common::node()`
/// must be up: the BIF imports and the send trap export are the node's).
pub(crate) fn load(bytes: &[u8]) -> Result<Loaded, String> {
    let mut loaded = Loaded {
        stp: Box::new(LoaderState::new()),
        spans: Vec::new(),
    };
    let stp = &mut loaded.stp;
    arinsal_beamops::beamfile_read(bytes, &mut stp.beam).map_err(|error| format!("{error:?}"))?;
    arinsal_beamjit::beam_load_prepare_emit(
        arinsal_vm::erts_bga(),
        stp,
        None,
        false,
        CoverageMode::None,
    )
    .map_err(|error| error.to_string())?;
    let mut spans = Spans {
        module: global_atoms().text(stp.module_atom()).to_owned(),
        function: String::new(),
        at: offsets(stp),
        spans: Vec::new(),
    };
    arinsal_beamjit::replay_code(stp, bytes, &mut spans).map_err(|error| error.text)?;
    loaded.spans = spans.spans;
    Ok(loaded)
}
