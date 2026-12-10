//! A module loaded on this node through the real loader (`beamfile_read`,
//! `beam_load_prepare_emit`, the `load_code` loop with the transformation engine and
//! `beam_load_emit_op`), recording the code each instruction emitted into `stp->ba`, so that
//! the x86 code can be byte-compared with erts' `+JDdump` listing instruction by instruction.
//! Port of the loop of erts/emulator/beam/beam_load.c (load_code), OTP-29.1.1; the emit is the
//! node's own.

use arinsal_beamops::{CoverageMode, LoadCode, LoaderState, TeResult};
use arinsal_term::{Term, global_atoms};
use arinsal_x64::buf::Section;
use std::ops::Range;

/// The code one specific instruction emitted.
#[derive(Debug)]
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
    let module = global_atoms()
        .text(stp.module_atom())
        .unwrap_or("?")
        .to_owned();
    let mut function = String::new();
    let mut lc = LoadCode::new(stp, bytes);
    let spans = &mut loaded.spans;
    let result = (|| -> Result<(), String> {
        'get_next_instr: loop {
            lc.get_next_instr(stp).map_err(|error| error.text)?;
            'do_transform: loop {
                if stp.genop_transform() {
                    if stp.genop_is_last() {
                        continue 'get_next_instr;
                    }
                    match lc.erts_transform_engine(stp, bytes) {
                        TeResult::Fail => {}
                        TeResult::Ok if stp.genop_is_empty() => continue 'get_next_instr,
                        TeResult::Ok => continue 'do_transform,
                        TeResult::ShortWindow => continue 'get_next_instr,
                    }
                }
                stp.select_specific().map_err(|error| error.text)?;
                let (name, _) = arinsal_beamops::specific_op(stp.specific_op as u16)
                    .ok_or("no specific instruction")?;
                let (code, data) = offsets(stp);
                arinsal_beamjit::beam_load_emit_genop(stp).map_err(|error| error.text)?;
                if name.starts_with("i_func_info") {
                    let name = Term::from_immed_word(stp.function)
                        .and_then(Term::as_atom)
                        .and_then(|atom| global_atoms().text(atom))
                        .unwrap_or("?");
                    function = format!("{module}:{name}/{}", stp.arity);
                }
                let (code_end, data_end) = offsets(stp);
                spans.push(OpSpan {
                    function: function.clone(),
                    name,
                    code: code..code_end,
                    data: data..data_end,
                });
                if stp.specific_op != -1 {
                    if lc.delete_genop(stp) {
                        continue 'do_transform;
                    }
                    continue 'get_next_instr;
                }
                return Ok(());
            }
        }
    })();
    stp.beamopallocator_dtor();
    result.map(|()| loaded)
}
