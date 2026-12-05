//! Adapter for the differential testing contract.
use crate::{Vm, VmError};
use arinsal_difftest::{CallResult, Error};
use arinsal_etf::OwnedTerm;
use arinsal_term::{VecHeap, from_owned};

impl arinsal_difftest::Vm for Vm {
    fn call(&mut self, module: &str, function: &str, args: &[OwnedTerm]) -> CallResult {
        let mut argument_heap = VecHeap::new();
        let mut terms = Vec::with_capacity(args.len());
        for arg in args {
            match from_owned(arg, &mut argument_heap) {
                Ok(term) => terms.push(term),
                Err(error) => return CallResult::TransportError(format!("argument: {error:?}")),
            }
        }
        let result = self
            .eval_scheduled(module, function, &terms, 1)
            .map(|outcome| outcome.term);
        match result {
            Ok(term) => CallResult::Ok(term),
            Err(VmError::Raised(raised)) => CallResult::Exception {
                class: format!("{:?}", raised.class).to_lowercase(),
                reason: raised.reason,
                stack_top: Some(raised.stack),
            },
            Err(error) => CallResult::TransportError(error.to_string()),
        }
    }

    fn load(&mut self, module: &str, beam: &[u8]) -> Result<(), Error> {
        match self.call(
            "erlang",
            "load_module",
            &[OwnedTerm::atom(module), OwnedTerm::Binary(beam.to_vec())],
        ) {
            CallResult::Ok(OwnedTerm::Tuple(ref values))
                if values.as_slice() == [OwnedTerm::atom("module"), OwnedTerm::atom(module)] =>
            {
                Ok(())
            }
            CallResult::Ok(term) => Err(Error::Reference(term)),
            other => Err(Error::Protocol(format!("load reply: {other:?}"))),
        }
    }
}
