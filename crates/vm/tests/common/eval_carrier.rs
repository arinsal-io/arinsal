//! Test harness: `M:F(Args)` runs in a process of the in-process test node and the host test
//! gets the result as an owned term.
//!
//! erts has no host eval API: code runs only in processes, and a host talks to a node through a
//! port. This is the host end of such a port (what `arinsal_difftest::RefErl` is for a real
//! erl), so it is test code and no part of the runtime. The node end is
//! `eval_carrier/arinsal_eval_carrier.erl`, started by init's `-run`. Integration tests include
//! this file through `tests/common`, unit tests of the crate by path.

use arinsal_etf::OwnedTerm;
use arinsal_term::Term;
use arinsal_term::exc::Class;
use std::collections::HashMap;
use std::fmt;
use std::io::{Read, Write};
use std::ops::{Deref, DerefMut};
use std::os::fd::IntoRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};

/// The test node: [`arinsal_vm::Vm`] plus evaluation through the carrier.
pub(crate) struct Vm(arinsal_vm::Vm);

impl Deref for Vm {
    type Target = arinsal_vm::Vm;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Vm {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// Value of an evaluated call.
pub(crate) struct ScheduledResult {
    /// The result, detached from the process that computed it.
    pub term: OwnedTerm,
}

impl ScheduledResult {
    /// The printed Erlang result, rendered when asked for: printing a bignum in decimal is
    /// quadratic in its size, as erts' `write_big` is, so no result is printed unread.
    pub(crate) fn text(&self) -> String {
        self.term.to_string()
    }
}

/// A failed evaluation or fixture load.
#[derive(Debug)]
pub(crate) enum EvalError {
    /// The harness could not carry the call out.
    Unsupported(String),
    /// Uncaught Erlang exception of the evaluated call.
    Raised(Box<Raised>),
    /// A fixture module did not load.
    Load(String),
}

impl fmt::Display for EvalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(s) => write!(f, "unsupported: {s}"),
            Self::Raised(raised) => raised.fmt(f),
            Self::Load(s) => write!(f, "{s}"),
        }
    }
}

impl std::error::Error for EvalError {}

/// An uncaught Erlang exception detached from the process heap.
#[derive(Debug)]
pub(crate) struct Raised {
    /// Exception class.
    pub class: Class,
    /// Exception reason.
    pub reason: OwnedTerm,
    /// Symbolic stacktrace.
    pub stack: OwnedTerm,
}

impl fmt::Display for Raised {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let class = match self.class {
            Class::Error => "error",
            Class::Exit => "exit",
            Class::Throw => "throw",
        };
        write!(f, "** exception {class}: {}", self.reason)?;
        let OwnedTerm::List { elems, .. } = &self.stack else {
            return Ok(());
        };
        for (index, frame) in elems.iter().enumerate() {
            let OwnedTerm::Tuple(parts) = frame else {
                continue;
            };
            if parts.len() != 4 {
                continue;
            }
            let arity = match &parts[2] {
                OwnedTerm::Int(arity) => *arity as usize,
                OwnedTerm::List { elems, .. } => elems.len(),
                _ => 0,
            };
            if index == 0 {
                write!(f, "\n     in function  {}:{}/{arity}", parts[0], parts[1])?;
            } else {
                write!(f, "\n     in call from {}:{}/{arity}", parts[0], parts[1])?;
            }
            if let OwnedTerm::List { elems: args, .. } = &parts[2] {
                write!(f, "\n        called as {}:{}(", parts[0], parts[1])?;
                for (n, arg) in args.iter().enumerate() {
                    if n > 0 {
                        f.write_str(",")?;
                    }
                    write!(f, "{arg}")?;
                }
                f.write_str(")")?;
            }
            if let OwnedTerm::List { elems: entries, .. } = &parts[3] {
                let mut file = None;
                let mut line = None;
                for entry in entries {
                    let OwnedTerm::Tuple(pair) = entry else {
                        continue;
                    };
                    if pair.len() != 2 {
                        continue;
                    }
                    match (&pair[0], &pair[1]) {
                        (OwnedTerm::Atom(key), OwnedTerm::List { elems, .. }) if key == "file" => {
                            file = elems
                                .iter()
                                .map(|ch| match ch {
                                    OwnedTerm::Int(value) => char::from_u32(*value as u32),
                                    _ => None,
                                })
                                .collect::<Option<String>>();
                        }
                        (OwnedTerm::Atom(key), OwnedTerm::Int(value)) if key == "line" => {
                            line = Some(*value);
                        }
                        _ => {}
                    }
                }
                if let (Some(file), Some(line)) = (file, line) {
                    write!(f, " ({file}, line {line})")?;
                }
            }
        }
        Ok(())
    }
}

/// `+S` for the test node, recorded before `erl_start`.
static EVAL_PLUS_S: OnceLock<usize> = OnceLock::new();

/// Insert `+S N:N` into a test-node argv when [`Vm::request_eval_plus_s`] ran first, the same
/// way `peer_eval(&["+S", "N:N"], …)` and the CLI pass scheduler counts.
pub(crate) fn apply_eval_plus_s_argv(argv: &mut Vec<String>) {
    if let Some(n) = EVAL_PLUS_S.get() {
        argv.splice(1..1, ["+S".into(), format!("{n}:{n}")]);
    }
}

impl Vm {
    /// The node `arinsal_vm::boot::erl_start` returned.
    pub(crate) fn new(node: arinsal_vm::Vm) -> Self {
        Self(node)
    }

    /// Record `+S N:N` for the test node. erts sizes schedulers in `erl_start` from `+S`; this
    /// must run before the node starts.
    pub(crate) fn request_eval_plus_s(workers: usize) {
        if workers > 0 {
            let _ = EVAL_PLUS_S.get_or_init(|| workers);
        }
    }

    /// Run an exported function in a process of the node.
    pub(crate) fn eval_scheduled(
        &mut self,
        module: &str,
        function: &str,
        args: &[Term],
        workers: usize,
    ) -> Result<ScheduledResult, EvalError> {
        self.eval_scheduled_reductions(module, function, args, workers, 4_000)
    }

    /// [`Vm::eval_scheduled`] with the reduction quantum a case names. The node runs with its
    /// own quantum.
    pub(crate) fn eval_scheduled_reductions(
        &mut self,
        module: &str,
        function: &str,
        args: &[Term],
        workers: usize,
        _reductions: u32,
    ) -> Result<ScheduledResult, EvalError> {
        // `+S N:N` when the node has not started yet (nextest: one node per OS process).
        Self::request_eval_plus_s(workers);
        let carrier = carrier()?;
        let id = carrier.request(module, function, args)?;
        decode_carrier_reply(carrier.wait(id)?)
    }
}

impl arinsal_difftest::Vm for Vm {
    fn call(
        &mut self,
        module: &str,
        function: &str,
        args: &[OwnedTerm],
    ) -> arinsal_difftest::CallResult {
        use arinsal_difftest::CallResult;
        let mut argument_heap = arinsal_term::VecHeap::new();
        let mut terms = Vec::with_capacity(args.len());
        for arg in args {
            match arinsal_term::from_owned(arg, &mut argument_heap) {
                Ok(term) => terms.push(term),
                Err(error) => return CallResult::TransportError(format!("argument: {error:?}")),
            }
        }
        match self.eval_scheduled(module, function, &terms, 1) {
            Ok(outcome) => CallResult::Ok(outcome.term),
            Err(EvalError::Raised(raised)) => CallResult::Exception {
                class: format!("{:?}", raised.class).to_lowercase(),
                reason: raised.reason,
                stack_top: Some(raised.stack),
            },
            Err(error) => CallResult::TransportError(error.to_string()),
        }
    }

    fn load(&mut self, module: &str, beam: &[u8]) -> Result<(), arinsal_difftest::Error> {
        use arinsal_difftest::{CallResult, Error};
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

/// The host ends of the carrier's pipes: requests go to the node's `{fd,R,W}` port and replies
/// come back from it, `{packet, 4}` framed external term format.
struct EvalCarrier {
    requests: Mutex<std::io::PipeWriter>,
    replies: Mutex<CarrierReplies>,
    arrived: Condvar,
    next_id: AtomicU64,
}

struct CarrierReplies {
    /// `None` while one waiter reads a frame outside the lock.
    reader: Option<std::io::PipeReader>,
    done: HashMap<u64, OwnedTerm>,
}

static EVAL_CARRIER: OnceLock<EvalCarrier> = OnceLock::new();

fn carrier() -> Result<&'static EvalCarrier, EvalError> {
    EVAL_CARRIER
        .get()
        .ok_or_else(|| EvalError::Unsupported("no eval carrier on this node".into()))
}

/// Creates the carrier's pipes and returns the boot arguments that start it:
/// `-pa <code_dir> -run arinsal_eval_carrier start R W`, `R`/`W` being the node's pipe ends and
/// `code_dir` the directory holding `arinsal_eval_carrier.beam`. Callable once per OS process.
pub(crate) fn eval_carrier_args(code_dir: &Path) -> Result<Vec<String>, EvalError> {
    let pipe_error =
        |error: std::io::Error| EvalError::Unsupported(format!("eval carrier pipe: {error}"));
    let (node_reader, host_writer) = std::io::pipe().map_err(pipe_error)?;
    let (host_reader, node_writer) = std::io::pipe().map_err(pipe_error)?;
    EVAL_CARRIER
        .set(EvalCarrier {
            requests: Mutex::new(host_writer),
            replies: Mutex::new(CarrierReplies {
                reader: Some(host_reader),
                done: HashMap::new(),
            }),
            arrived: Condvar::new(),
            next_id: AtomicU64::new(0),
        })
        .map_err(|_| EvalError::Unsupported("eval carrier already started".into()))?;
    // The node's fd port owns these ends from now on.
    let read_fd = node_reader.into_raw_fd();
    let write_fd = node_writer.into_raw_fd();
    Ok(vec![
        "-pa".into(),
        code_dir.display().to_string(),
        "-run".into(),
        "arinsal_eval_carrier".into(),
        "start".into(),
        read_fd.to_string(),
        write_fd.to_string(),
    ])
}

impl EvalCarrier {
    /// Sends `{Id, Module, Function, ArgsExt}` and returns the request's id.
    fn request(&self, module: &str, function: &str, args: &[Term]) -> Result<u64, EvalError> {
        let mut owned_args = Vec::with_capacity(args.len());
        for &arg in args {
            owned_args
                .push(arinsal_term::to_owned(arg).map_err(|error| {
                    EvalError::Unsupported(format!("eval argument: {error:?}"))
                })?);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        // The arguments travel as their own external term, decoded apart by the carrier.
        let args_ext = arinsal_etf::encode(
            &OwnedTerm::List {
                elems: owned_args,
                tail: Box::new(OwnedTerm::Nil),
            },
            arinsal_etf::EncodeOptions::default(),
        );
        let request = OwnedTerm::Tuple(vec![
            OwnedTerm::Int(id as i64),
            OwnedTerm::Atom(module.into()),
            OwnedTerm::Atom(function.into()),
            OwnedTerm::Binary(args_ext),
        ]);
        let bytes = arinsal_etf::encode(&request, arinsal_etf::EncodeOptions::default());
        let length = u32::try_from(bytes.len())
            .map_err(|_| EvalError::Unsupported("eval request too large".into()))?;
        let mut writer = self.requests.lock().unwrap();
        writer
            .write_all(&length.to_be_bytes())
            .and_then(|()| writer.write_all(&bytes))
            .map_err(|error| EvalError::Unsupported(format!("eval carrier write: {error}")))?;
        Ok(id)
    }

    /// The reply to request `id`. One waiter at a time reads frames; replies to other requests
    /// are kept for their waiters.
    fn wait(&self, id: u64) -> Result<OwnedTerm, EvalError> {
        let mut replies = self.replies.lock().unwrap();
        loop {
            if let Some(reply) = replies.done.remove(&id) {
                return Ok(reply);
            }
            let Some(mut reader) = replies.reader.take() else {
                replies = self.arrived.wait(replies).unwrap();
                continue;
            };
            drop(replies);
            let mut frame = || -> Result<OwnedTerm, EvalError> {
                let read_error = |error: std::io::Error| {
                    EvalError::Unsupported(format!("eval carrier read: {error}"))
                };
                let mut length = [0u8; 4];
                reader.read_exact(&mut length).map_err(read_error)?;
                let mut bytes = vec![0u8; u32::from_be_bytes(length) as usize];
                reader.read_exact(&mut bytes).map_err(read_error)?;
                arinsal_etf::decode(&bytes)
                    .map_err(|error| EvalError::Unsupported(format!("eval carrier reply: {error}")))
            };
            let result = frame();
            replies = self.replies.lock().unwrap();
            replies.reader = Some(reader);
            self.arrived.notify_all();
            let reply = result?;
            let OwnedTerm::Tuple(parts) = &reply else {
                return Err(EvalError::Unsupported("eval carrier reply shape".into()));
            };
            let [OwnedTerm::Int(reply_id), body] = parts.as_slice() else {
                return Err(EvalError::Unsupported("eval carrier reply shape".into()));
            };
            replies.done.insert(*reply_id as u64, body.clone());
        }
    }
}

/// `{ok, Value}` or `{Class, Reason, Stack}`.
fn decode_carrier_reply(reply: OwnedTerm) -> Result<ScheduledResult, EvalError> {
    let shape = || EvalError::Unsupported("eval carrier result shape".into());
    let OwnedTerm::Tuple(parts) = &reply else {
        return Err(shape());
    };
    let (class, reason, stack) = match parts.as_slice() {
        [OwnedTerm::Atom(tag), value] if tag == "ok" => {
            return Ok(ScheduledResult {
                term: value.clone(),
            });
        }
        [OwnedTerm::Atom(tag), reason, stack] => {
            let class = match tag.as_str() {
                "error" => Class::Error,
                "exit" => Class::Exit,
                "throw" => Class::Throw,
                _ => return Err(shape()),
            };
            (class, reason.clone(), stack.clone())
        }
        _ => return Err(shape()),
    };
    Err(EvalError::Raised(Box::new(Raised {
        class,
        reason,
        stack,
    })))
}
