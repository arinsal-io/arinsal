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
            Err(VmError::Exception { reason, .. }) => CallResult::Exception {
                class: "error".into(),
                reason: OwnedTerm::Atom(reason),
                stack_top: None,
            },
            Err(VmError::Raised(raised)) => CallResult::Exception {
                class: format!("{:?}", raised.class).to_lowercase(),
                reason: raised.reason,
                stack_top: Some(raised.stack),
            },
            Err(error) => CallResult::TransportError(error.to_string()),
        }
    }

    fn load(&mut self, _module: &str, beam: &[u8]) -> Result<(), Error> {
        self.load_bytes(beam)
            .map(|_| ())
            .map_err(|e| Error::Protocol(e.to_string()))
    }
}
