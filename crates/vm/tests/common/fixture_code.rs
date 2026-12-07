//! Fixture loads through the BIF entry points of erts/emulator/beam/beam_bif_load.c.

use super::eval_carrier::{EvalError, Vm};
use arinsal_etf::OwnedTerm;
use arinsal_term::{Term, VecHeap, from_owned, global_atoms};

/// The module name of a BEAM file: the first entry of its `AtU8` chunk, read as `beam_lib`
/// reads it, without a runtime.
pub(crate) fn beam_module_name(beam: &[u8]) -> String {
    let chunk = arinsal_beamops::iff_init(beam)
        .and_then(|iff| arinsal_beamops::iff_read_chunk(&iff, arinsal_beam::make_iff_id(b"AtU8")))
        .filter(|chunk| !chunk.is_empty())
        .expect("BEAM file with an atom chunk");
    let count = i32::from_be_bytes(chunk[..4].try_into().unwrap());
    let (len, start) = if count >= 0 {
        (usize::from(chunk[4]), 5)
    } else if chunk[4] & 0x08 == 0 {
        (usize::from(chunk[4] >> 4), 5)
    } else {
        ((usize::from(chunk[4] >> 5) << 8) | usize::from(chunk[5]), 6)
    };
    String::from_utf8(chunk[start..start + len].to_vec()).expect("UTF-8 module name")
}

/// The module name of `bytes`, its atom and the beam as a binary term on the returned heap.
fn module_and_code(bytes: &[u8]) -> Result<(String, Term, Term, VecHeap), EvalError> {
    let module = beam_module_name(bytes);
    let name = Term::atom(
        global_atoms()
            .intern(&module)
            .map_err(|error| EvalError::Load(format!("{error:?}")))?,
    );
    let mut heap = VecHeap::new();
    let code = from_owned(&OwnedTerm::Binary(bytes.to_vec()), &mut heap)
        .map_err(|error| EvalError::Load(format!("{error:?}")))?;
    Ok((module, name, code, heap))
}

/// Load a fixture through the node's Erlang loading entry point.
pub(crate) fn load(vm: &mut Vm, bytes: &[u8]) -> Result<(), EvalError> {
    let (module, name, code, _heap) = module_and_code(bytes)?;
    // A module already loaded on the shared test node keeps its code, as the removed
    // `Vm::load_bytes` did; cases that need a fresh copy use `load_fresh`.
    let loaded = vm.eval_scheduled("erlang", "module_loaded", &[name], 1)?;
    if loaded.term == OwnedTerm::atom("true") {
        return Ok(());
    }
    load_module(vm, &module, name, code)
}

/// Load a new version of a module over its current code, as `code:load_binary/3` does:
/// `erts_code_purger:purge/1`, then `erlang:load_module/2`. The previous version stays as old
/// code.
#[allow(dead_code)]
pub(crate) fn load_over(vm: &mut Vm, bytes: &[u8]) -> Result<(), EvalError> {
    let (module, name, code, _heap) = module_and_code(bytes)?;
    vm.eval_scheduled("erts_code_purger", "purge", &[name], 1)?;
    load_module(vm, &module, name, code)
}

fn load_module(vm: &mut Vm, module: &str, name: Term, code: Term) -> Result<(), EvalError> {
    // erlang.erl:load_module/2 invokes prepare_loading/2 and finish_loading/1.
    let result = vm.eval_scheduled("erlang", "load_module", &[name, code], 1)?;
    match &result.term {
        OwnedTerm::Tuple(values)
            if values.as_slice() == [OwnedTerm::atom("module"), OwnedTerm::atom(module)]
                || values.as_slice() == [OwnedTerm::atom("error"), OwnedTerm::atom("on_load")] =>
        {
            Ok(())
        }
        _ => Err(EvalError::Load(result.text())),
    }
}
