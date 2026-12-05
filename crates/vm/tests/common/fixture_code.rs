//! Fixture loads through the BIF entry points of erts/emulator/beam/beam_bif_load.c.

use arinsal_etf::OwnedTerm;
use arinsal_term::{Term, VecHeap, from_owned, global_atoms};
use arinsal_vm::{Vm, VmError};

/// Load a fixture through the node's Erlang loading entry point.
pub(crate) fn load(vm: &mut Vm, bytes: &[u8]) -> Result<(), VmError> {
    let module = arinsal_beam::read(bytes)
        .map_err(|error| VmError::Load(error.to_string()))?
        .module;
    let name = Term::atom(
        global_atoms()
            .intern(&module)
            .map_err(|error| VmError::Load(format!("{error:?}")))?,
    );
    let mut heap = VecHeap::new();
    let code = from_owned(&OwnedTerm::Binary(bytes.to_vec()), &mut heap)
        .map_err(|error| VmError::Load(format!("{error:?}")))?;
    // A module already loaded on the shared test node keeps its code, as the removed
    // `Vm::load_bytes` did; cases that need a fresh copy use `load_fresh`.
    let loaded = vm.eval_scheduled("erlang", "module_loaded", &[name], 1)?;
    if loaded.term == OwnedTerm::atom("true") {
        return Ok(());
    }
    // erlang.erl:load_module/2 invokes prepare_loading/2 and finish_loading/1.
    let result = vm.eval_scheduled("erlang", "load_module", &[name, code], 1)?;
    match &result.term {
        OwnedTerm::Tuple(values)
            if values.as_slice() == [OwnedTerm::atom("module"), OwnedTerm::atom(module)]
                || values.as_slice() == [OwnedTerm::atom("error"), OwnedTerm::atom("on_load")] =>
        {
            Ok(())
        }
        _ => Err(VmError::Load(result.text())),
    }
}
