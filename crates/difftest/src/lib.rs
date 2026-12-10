//! Differential tests against an isolated reference OTP node.

#![deny(unsafe_code)]

// The erts functions the unit-tested code reaches are the VM's.
#[cfg(test)]
use arinsal_vm as _;

pub use arinsal_test_child as child;
mod codec;
pub mod gens;

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod raw;
pub mod reference;
mod scratch;
pub mod suites;
pub use scratch::{ScratchDir, test_bindir};

/// OTP version read from `third_party/otp/OTP_VERSION` at build time.
pub const OTP_VERSION: &str = env!("ARINSAL_OTP_VERSION");
/// OTP major release read from `third_party/otp/OTP_VERSION` at build time.
pub const OTP_RELEASE: &str = env!("ARINSAL_OTP_RELEASE");
/// ERTS version read from `third_party/otp/erts/vsn.mk` at build time.
pub const ERTS_VERSION: &str = env!("ARINSAL_ERTS_VERSION");

use arinsal_etf::OwnedTerm;
use child::{ChildExt as _, CommandExt as _, ReapedChild};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread;

/// Multiplies every `after <ms>` hang limit (>= 1000 ms) of an Erlang fixture by
/// `timeout_scale`. Those limits only detect a lost message; they assert no timing.
pub fn scale_hang_limits(source: &str) -> String {
    let scale = timeout_scale();
    let mut out = String::with_capacity(source.len());
    let mut rest = source;
    while let Some(at) = rest.find("after ") {
        let (head, tail) = rest.split_at(at + "after ".len());
        out.push_str(head);
        let digits = tail.bytes().take_while(u8::is_ascii_digit).count();
        match tail[..digits].parse::<u64>() {
            Ok(ms) if ms >= 1000 => out.push_str(&(ms * scale).to_string()),
            _ => out.push_str(&tail[..digits]),
        }
        rest = &tail[digits..];
    }
    out.push_str(rest);
    out
}

/// Failures in the reference transport or protocol.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("ETF: {0}")]
    Codec(#[from] codec::CodecError),
    #[error("reference protocol: {0}")]
    Protocol(String),
    #[error("reference Erlang returned {0:?}")]
    Reference(OwnedTerm),
}
/// Result of one VM call.
#[derive(Debug, Clone, PartialEq)]
pub enum CallResult {
    /// Successful term.
    Ok(OwnedTerm),
    /// Caught error, exit, or throw.
    Exception {
        class: String,
        reason: OwnedTerm,
        stack_top: Option<OwnedTerm>,
    },
    /// The call exceeded its deadline.
    Timeout,
    /// The VM transport failed; this is never a matching VM result.
    TransportError(String),
}
/// Options for a reference call.
#[derive(Debug, Clone, Default)]
pub struct CallOptions {
    pub timeout_ms: Option<u64>,
    pub capture_io: bool,
    pub strip_lines: bool,
    pub reductions: bool,
    pub heap: bool,
    pub encode_opts: Option<Vec<OwnedTerm>>,
}
/// A result with requested process measurements.
#[derive(Debug, Clone)]
pub struct CallOutcome {
    pub result: CallResult,
    pub io: Option<Vec<u8>>,
    pub reductions: Option<u64>,
    pub heap: Option<u64>,
}
/// VM adapter implemented by the reference now and the interpreter later.
pub trait Vm {
    fn call(&mut self, m: &str, f: &str, args: &[OwnedTerm]) -> CallResult;
    fn load(&mut self, module: &str, beam: &[u8]) -> Result<(), Error>;
}

type Pending = Arc<Mutex<HashMap<u64, mpsc::Sender<Result<OwnedTerm, String>>>>>;
struct Process {
    child: ReapedChild,
    stdin: ChildStdin,
    pending: Pending,
}
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait_polled();
    }
}

/// Long lived Erlang reference process with concurrent request matching.
pub struct RefErl {
    process: Mutex<Process>,
    next_id: AtomicU64,
    otp_version: String,
    erl_args: Vec<String>,
}

impl RefErl {
    /// Compile and start the endpoint, checking the installed OTP release.
    pub fn start() -> Result<Self, Error> {
        Self::start_with_erl_args(&[])
    }

    /// Start the endpoint with emulator arguments such as `+D`.
    pub fn start_with_erl_args(args: &[&str]) -> Result<Self, Error> {
        let erl_args = args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        // OTP_VERSION from the install tree, as `erlang:system_info(otp_release)` reads it.
        let (release, exact) = otp_release_and_version()?;
        if release != OTP_RELEASE {
            return Err(Error::Protocol(format!(
                "OTP {OTP_RELEASE} required, found {exact}"
            )));
        }
        static COMPILE_LOCK: Mutex<()> = Mutex::new(());
        let _compile_guard = COMPILE_LOCK.lock().unwrap();
        let source = server_source();
        let ebin = source.parent().unwrap().join("ebin");
        std::fs::create_dir_all(&ebin)?;
        ensure_server_beam(&source, &ebin)?;
        Ok(Self {
            process: Mutex::new(spawn(&ebin, &erl_args)?),
            next_id: AtomicU64::new(1),
            otp_version: exact.to_owned(),
            erl_args,
        })
    }
    /// Shared reference for tests. Calls themselves are pipelined internally.
    pub fn shared() -> Result<&'static Self, Error> {
        static SHARED: OnceLock<RefErl> = OnceLock::new();
        if let Some(value) = SHARED.get() {
            return Ok(value);
        }
        let reference = Self::start()?;
        let _ = SHARED.set(reference);
        Ok(SHARED.get().expect("initialized above"))
    }
    /// Exact installed OTP patch version.
    pub fn otp_version(&self) -> &str {
        &self.otp_version
    }
    fn send(
        &self,
        kind: &str,
        args: Vec<OwnedTerm>,
    ) -> Result<mpsc::Receiver<Result<OwnedTerm, String>>, Error> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut xs = vec![atom(kind), OwnedTerm::Int(id as i64)];
        xs.extend(args);
        let bytes = codec::encode(&OwnedTerm::Tuple(xs))?;
        let (tx, rx) = mpsc::channel();
        let mut process = self.process.lock().unwrap();
        if process.child.try_wait()?.is_some() {
            *process = spawn(&server_ebin(), &self.erl_args)?;
        }
        process.pending.lock().unwrap().insert(id, tx);
        let result = process
            .stdin
            .write_all(&(bytes.len() as u32).to_be_bytes())
            .and_then(|()| process.stdin.write_all(&bytes))
            .and_then(|()| process.stdin.flush());
        if result.is_err() {
            process.pending.lock().unwrap().remove(&id);
            *process = spawn(&server_ebin(), &self.erl_args)?;
            return Err(Error::Protocol("reference process died; restarted".into()));
        }
        Ok(rx)
    }
    fn request(&self, kind: &str, args: Vec<OwnedTerm>) -> Result<OwnedTerm, Error> {
        for attempt in 0..2 {
            match self.send(kind, args.clone()) {
                Ok(rx) => match rx.recv() {
                    Ok(Ok(term)) => return Ok(term),
                    Ok(Err(message)) if attempt == 0 => {
                        let mut p = self.process.lock().unwrap();
                        *p = spawn(&server_ebin(), &self.erl_args)?;
                        let _ = message;
                    }
                    Ok(Err(message)) => return Err(Error::Protocol(message)),
                    Err(_) => return Err(Error::Protocol("reference reader stopped".into())),
                },
                Err(_) if attempt == 0 => continue,
                Err(e) => return Err(e),
            }
        }
        Err(Error::Protocol("reference retry exhausted".into()))
    }
    /// Call a module function in a fresh reference process.
    pub fn call(&self, m: &str, f: &str, args: &[OwnedTerm]) -> CallResult {
        self.call_opts(m, f, args, &CallOptions::default()).result
    }
    /// Call with timeout, output capture, metrics, or ETF encoding options.
    pub fn call_opts(
        &self,
        m: &str,
        f: &str,
        args: &[OwnedTerm],
        opts: &CallOptions,
    ) -> CallOutcome {
        let mut options = Vec::new();
        if let Some(n) = opts.timeout_ms {
            options.push(pair("timeout", OwnedTerm::Int(n as i64)));
        }
        if opts.capture_io {
            options.push(pair("capture_io", atom("true")));
        }
        if opts.strip_lines {
            options.push(pair("strip_lines", atom("true")));
        }
        if opts.reductions {
            options.push(pair("reductions", atom("true")));
        }
        if opts.heap {
            options.push(pair("heap", atom("true")));
        }
        if let Some(xs) = &opts.encode_opts {
            options.push(pair("encode_opts", list(xs.clone())));
        }
        let name = if options.is_empty() {
            "call"
        } else {
            "call_opts"
        };
        let mut req = vec![atom(m), atom(f), list(args.to_vec())];
        if !options.is_empty() {
            req.push(list(options));
        }
        match self.request(name, req) {
            Ok(t) => parse_call(t),
            Err(e) => CallOutcome {
                result: CallResult::TransportError(e.to_string()),
                io: None,
                reductions: None,
                heap: None,
            },
        }
    }
    /// Compile Erlang forms from a source string and return a BEAM image.
    pub fn compile(&self, src: &str) -> Result<Vec<u8>, Error> {
        self.compile_named("difftest_inline", src, &[])
    }
    /// Compile forms under an explicit module name and compiler options.
    pub fn compile_named(
        &self,
        module: &str,
        src: &str,
        opts: &[OwnedTerm],
    ) -> Result<Vec<u8>, Error> {
        let reply = self.request(
            "compile",
            vec![atom(module), string_term(src), list(opts.to_vec())],
        )?;
        match &reply {
            OwnedTerm::Tuple(xs) if xs.len() == 2 && is_atom(&xs[0], "ok") => match &xs[1] {
                OwnedTerm::Binary(b) => Ok(b.clone()),
                _ => Err(Error::Protocol(format!("compile reply: {xs:?}"))),
            },
            _ => Err(Error::Reference(reply)),
        }
    }
    /// Load a BEAM image on the reference node.
    pub fn load(&self, module: &str, beam: &[u8]) -> Result<(), Error> {
        let reply = self.request("load", vec![atom(module), OwnedTerm::Binary(beam.to_vec())])?;
        match &reply {
            OwnedTerm::Tuple(xs) if xs.len() == 2 && is_atom(&xs[0], "module") => Ok(()),
            _ => Err(Error::Reference(reply)),
        }
    }
    /// Evaluate an Erlang expression and return its term.
    pub fn eval(&self, expr: &str) -> Result<OwnedTerm, Error> {
        let term = self.request("eval", vec![string_term(expr)])?;
        match parse_call(term).result {
            CallResult::Ok(value) => Ok(value),
            other => Err(Error::Protocol(format!("eval: {other:?}"))),
        }
    }
    /// Apply one function to many argument lists in a single reference round trip: the server
    /// runs them in order in one worker and returns one result per list, as `call` would.
    pub fn call_chunk(&self, m: &str, f: &str, calls: &[Vec<OwnedTerm>]) -> Vec<CallResult> {
        let lists = calls.iter().map(|args| list(args.clone())).collect();
        let reply = self
            .request("call_chunk", vec![atom(m), atom(f), list(lists)])
            .map(parse_call)
            .map(|outcome| outcome.result);
        let items = match reply {
            // OwnedTerm has a Drop impl, so the elements are taken out rather than moved.
            Ok(CallResult::Ok(mut term)) => match &mut term {
                OwnedTerm::List { elems, .. } => std::mem::take(elems),
                OwnedTerm::Nil => Vec::new(),
                _ => return vec![CallResult::Ok(term); calls.len()],
            },
            Ok(other) => return vec![other; calls.len()],
            Err(error) => return vec![CallResult::TransportError(error.to_string()); calls.len()],
        };
        if items.len() != calls.len() {
            let message = format!(
                "chunk of {} calls answered {} results",
                calls.len(),
                items.len()
            );
            return vec![CallResult::TransportError(message); calls.len()];
        }
        items
            .into_iter()
            .map(|item| parse_call(item).result)
            .collect()
    }
    /// Send all calls before waiting for responses; used for throughput measurement.
    pub fn call_batch(&self, calls: &[(&str, &str, Vec<OwnedTerm>)]) -> Vec<CallResult> {
        let pending: Vec<_> = calls
            .iter()
            .map(|(m, f, args)| self.send("call", vec![atom(m), atom(f), list(args.clone())]))
            .collect();
        pending
            .into_iter()
            .map(|item| match item {
                Ok(rx) => match rx.recv() {
                    Ok(Ok(t)) => parse_call(t).result,
                    Ok(Err(e)) => CallResult::TransportError(e),
                    Err(e) => CallResult::TransportError(e.to_string()),
                },
                Err(e) => CallResult::TransportError(e.to_string()),
            })
            .collect()
    }
}
impl Vm for RefErl {
    fn call(&mut self, m: &str, f: &str, args: &[OwnedTerm]) -> CallResult {
        RefErl::call(self, m, f, args)
    }
    fn load(&mut self, module: &str, beam: &[u8]) -> Result<(), Error> {
        RefErl::load(self, module, beam)
    }
}
fn server_source() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tools/difftest/difftest_server.erl")
}
fn server_ebin() -> std::path::PathBuf {
    server_source().parent().unwrap().join("ebin")
}
fn ensure_server_beam(source: &Path, ebin: &Path) -> Result<(), Error> {
    let build_lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(ebin.join(".difftest_server.lock"))?;
    build_lock.lock()?;

    let beam = ebin.join("difftest_server.beam");
    let stale = beam
        .metadata()
        .and_then(|m| m.modified())
        .ok()
        .zip(source.metadata().and_then(|m| m.modified()).ok())
        .is_none_or(|(built, src)| built < src);
    if !stale {
        return Ok(());
    }

    // Each compiler writes a private result; rename publishes only a complete BEAM.
    let build_dir = BuildDir::create(ebin)?;
    let mut compile = Command::new("erlc")
        .arg("-o")
        .arg(&build_dir.0)
        .arg(source)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn_reaped()?;
    match compile.wait_polled() {
        Ok(status) if status.success() => {}
        Ok(status) => {
            let mut stderr = Vec::new();
            if let Some(mut pipe) = compile.stderr.take() {
                let _ = pipe.read_to_end(&mut stderr);
            }
            return Err(Error::Protocol(format!(
                "erlc exited {:?}: {}",
                status.code(),
                String::from_utf8_lossy(&stderr)
            )));
        }
        Err(error) => return Err(error.into()),
    }

    let compiled_beam = build_dir.0.join("difftest_server.beam");
    if !compiled_beam.is_file() {
        return Err(Error::Protocol(
            "erlc did not write difftest_server.beam".into(),
        ));
    }
    let compiled = std::fs::read(&compiled_beam)?;
    match std::fs::read(&beam) {
        Ok(existing) if existing == compiled => {}
        Ok(_) => std::fs::rename(compiled_beam, beam)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::rename(compiled_beam, beam)?;
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

struct BuildDir(std::path::PathBuf);

impl BuildDir {
    fn create(parent: &Path) -> Result<Self, Error> {
        static NEXT_BUILD_ID: AtomicU64 = AtomicU64::new(0);
        loop {
            let id = NEXT_BUILD_ID.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!(
                ".difftest-server-build-{}-{id}",
                std::process::id()
            ));
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }
}

impl Drop for BuildDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// OTP release and patch from `{root}/releases/{rel}/OTP_VERSION`, not from a waited `erl` child.
fn otp_release_and_version() -> Result<(String, String), Error> {
    static CACHED: OnceLock<Result<(String, String), String>> = OnceLock::new();
    match CACHED.get_or_init(|| read_otp_version().map_err(|error| error.to_string())) {
        Ok(value) => Ok(value.clone()),
        Err(error) => Err(Error::Protocol(error.clone())),
    }
}

fn read_otp_version() -> Result<(String, String), Error> {
    let root = crate::reference::otp_root()
        .ok_or_else(|| Error::Protocol("OTP root (erl on PATH) is required".into()))?;
    let start = std::fs::read_to_string(root.join("releases/start_erl.data"))?;
    let release = start
        .split_whitespace()
        .nth(1)
        .unwrap_or(OTP_RELEASE)
        .trim()
        .to_owned();
    let exact = std::fs::read_to_string(root.join(format!("releases/{release}/OTP_VERSION")))?
        .trim()
        .to_owned();
    Ok((release, exact))
}

/// Factor by which every hang limit of a differential test is stretched.
///
/// `DIFFTEST_TIMEOUT_SCALE` wins. An aarch64 test process on a host that registers qemu-user for
/// aarch64 runs emulated, and so does the aarch64 reference `erl` it starts: 10-20x slower than
/// the native limits assume (the Arinsal side is a debug build on top of that).
pub fn timeout_scale() -> u64 {
    if let Some(scale) = std::env::var("DIFFTEST_TIMEOUT_SCALE")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|&scale| scale >= 1)
    {
        return scale;
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    if std::path::Path::new("/proc/sys/fs/binfmt_misc/qemu-aarch64").exists() {
        return 20;
    }
    1
}

fn spawn(ebin: &std::path::Path, erl_args: &[String]) -> Result<Process, Error> {
    let mut command =
        crate::reference::erl().ok_or_else(|| Error::Protocol("OTP erlexec unavailable".into()))?;
    command
        .args(erl_args)
        .args(["-noshell", "-pa"])
        .arg(ebin)
        .args([
            "-kernel",
            "logger_level",
            "emergency",
            "-s",
            "difftest_server",
            "main",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(target_os = "linux")]
    raw::set_parent_death_signal(&mut command);
    // The server stretches its call deadlines by the same factor as the tests' own hang limits.
    let scale = timeout_scale();
    if scale != 1 {
        command.env("DIFFTEST_TIMEOUT_SCALE", scale.to_string());
    }
    let mut child = command.spawn_reaped()?;
    let stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
    let routing = pending.clone();
    thread::spawn(move || {
        loop {
            let mut header = [0; 4];
            if stdout.read_exact(&mut header).is_err() {
                break;
            }
            let len = u32::from_be_bytes(header) as usize;
            if len > 64 * 1024 * 1024 {
                break;
            }
            let mut bytes = vec![0; len];
            if stdout.read_exact(&mut bytes).is_err() {
                break;
            }
            match codec::decode(&bytes) {
                Ok(mut reply) if matches!(&reply, OwnedTerm::Tuple(xs) if xs.len() == 2) => {
                    let OwnedTerm::Tuple(xs) = &mut reply else {
                        unreachable!()
                    };
                    if matches!(xs.first(), Some(OwnedTerm::Atom(name)) if name == "protocol_error")
                    {
                        break;
                    }
                    if let OwnedTerm::Int(id) = xs.remove(0)
                        && let Some(tx) = routing.lock().unwrap().remove(&(id as u64))
                    {
                        let _ = tx.send(Ok(xs.remove(0)));
                    }
                }
                _ => break,
            }
        }
        for (_, tx) in routing.lock().unwrap().drain() {
            let _ = tx.send(Err("reference process exited".into()));
        }
    });
    Ok(Process {
        child,
        stdin,
        pending,
    })
}
fn atom(s: &str) -> OwnedTerm {
    OwnedTerm::Atom(s.to_owned())
}
fn list(xs: Vec<OwnedTerm>) -> OwnedTerm {
    if xs.is_empty() {
        OwnedTerm::Nil
    } else {
        OwnedTerm::List {
            elems: xs,
            tail: Box::new(OwnedTerm::Nil),
        }
    }
}
fn string_term(s: &str) -> OwnedTerm {
    list(s.chars().map(|x| OwnedTerm::Int(x as i64)).collect())
}
fn pair(k: &str, v: OwnedTerm) -> OwnedTerm {
    OwnedTerm::Tuple(vec![atom(k), v])
}
fn is_atom(t: &OwnedTerm, s: &str) -> bool {
    matches!(t, OwnedTerm::Atom(x) if x == s)
}
fn parse_call(t: OwnedTerm) -> CallOutcome {
    let mut outcome = CallOutcome {
        result: CallResult::TransportError(format!("invalid reply {t:?}")),
        io: None,
        reductions: None,
        heap: None,
    };
    if is_atom(&t, "timeout") {
        outcome.result = CallResult::Timeout;
        return outcome;
    }
    if let OwnedTerm::Tuple(xs) = &t {
        if xs.len() >= 2 && is_atom(&xs[0], "ok") {
            outcome.result = CallResult::Ok(xs[1].clone());
        }
        if xs.len() >= 4 && is_atom(&xs[0], "exception") {
            outcome.result = CallResult::Exception {
                class: match &xs[1] {
                    OwnedTerm::Atom(s) => s.clone(),
                    _ => format!("{:?}", xs[1]),
                },
                reason: xs[2].clone(),
                stack_top: if is_atom(&xs[3], "undefined") {
                    None
                } else {
                    Some(xs[3].clone())
                },
            };
        }
        if let Some(OwnedTerm::List { elems, .. }) =
            xs.last().filter(|_| xs.len() == 3 || xs.len() == 5)
        {
            for item in elems {
                if let OwnedTerm::Tuple(kv) = item
                    && kv.len() == 2
                {
                    match (&kv[0], &kv[1]) {
                        (OwnedTerm::Atom(k), OwnedTerm::Binary(b)) if k == "io" => {
                            outcome.io = Some(b.clone())
                        }
                        (OwnedTerm::Atom(k), OwnedTerm::Int(n)) if k == "reductions" => {
                            outcome.reductions = Some(*n as u64)
                        }
                        (OwnedTerm::Atom(k), OwnedTerm::Int(n)) if k == "heap" => {
                            outcome.heap = Some(*n as u64)
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    outcome
}

/// Compare rules for Erlang strict and numeric equality.
#[derive(Debug, Clone, Copy)]
pub enum CompareMode {
    Exact,
    Equal,
}
/// A difference with the smallest known path into the result.
#[derive(Debug, Clone)]
pub struct Mismatch {
    pub path: String,
    pub left: String,
    pub right: String,
}
impl std::fmt::Display for Mismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {} != {}", self.path, self.left, self.right)
    }
}
impl std::error::Error for Mismatch {}
/// Compare two results, including exception class and reason. Stack frames are optional.
pub fn compare(a: &CallResult, b: &CallResult, mode: CompareMode) -> Result<(), Mismatch> {
    compare_with_stack(a, b, mode, false)
}
/// Compare two results and optionally require matching normalized stack tops.
pub fn compare_with_stack(
    a: &CallResult,
    b: &CallResult,
    mode: CompareMode,
    stack: bool,
) -> Result<(), Mismatch> {
    match (a, b) {
        (CallResult::Ok(x), CallResult::Ok(y)) => compare_term(x, y, mode, "result"),
        (
            CallResult::Exception {
                class: ac,
                reason: ar,
                stack_top: ast,
            },
            CallResult::Exception {
                class: bc,
                reason: br,
                stack_top: bst,
            },
        ) => {
            if ac != bc {
                return mismatch("exception class", ac, bc);
            }
            compare_term(ar, br, CompareMode::Exact, "exception reason")?;
            if stack {
                match (ast, bst) {
                    (Some(x), Some(y)) => compare_term(x, y, CompareMode::Exact, "stack top"),
                    (None, None) => Ok(()),
                    _ => mismatch("stack top", ast, bst),
                }
            } else {
                Ok(())
            }
        }
        (CallResult::Timeout, CallResult::Timeout) => Ok(()),
        _ => Err(Mismatch {
            path: "result".into(),
            left: pretty_result(a),
            right: pretty_result(b),
        }),
    }
}
/// Render a term in compact Erlang-like notation for mismatch reports.
pub fn pretty(term: &OwnedTerm) -> String {
    match term {
        OwnedTerm::Int(n) => n.to_string(),
        OwnedTerm::BigInt(n) => n.to_string(),
        OwnedTerm::Float(f) => format!("{f:?}"),
        OwnedTerm::Atom(a)
            if a.starts_with(|c: char| c.is_ascii_lowercase())
                && a.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '@') =>
        {
            a.clone()
        }
        OwnedTerm::Atom(a) => format!("'{}'", a.replace('\'', "\\'")),
        OwnedTerm::Nil => "[]".into(),
        OwnedTerm::List { elems, tail } => {
            let mut text = elems.iter().map(pretty).collect::<Vec<_>>().join(",");
            if !matches!(**tail, OwnedTerm::Nil) {
                text.push('|');
                text.push_str(&pretty(tail));
            }
            format!("[{text}]")
        }
        OwnedTerm::Tuple(xs) => format!(
            "{{{}}}",
            xs.iter().map(pretty).collect::<Vec<_>>().join(",")
        ),
        OwnedTerm::Map(xs) => format!(
            "#{{{}}}",
            xs.iter()
                .map(|(k, v)| format!("{} => {}", pretty(k), pretty(v)))
                .collect::<Vec<_>>()
                .join(",")
        ),
        OwnedTerm::Binary(xs) => format!(
            "<<{}>>",
            xs.iter().map(u8::to_string).collect::<Vec<_>>().join(",")
        ),
        OwnedTerm::BitString { bytes, bits } => format!(
            "<<{}:{}>>",
            bytes
                .iter()
                .map(u8::to_string)
                .collect::<Vec<_>>()
                .join(","),
            bits
        ),
        OwnedTerm::Pid {
            node, id, serial, ..
        } => format!("<{}.{id}.{serial}>", node),
        OwnedTerm::Port { node, id, .. } => format!("#Port<{}.{id}>", node),
        OwnedTerm::Ref { node, ids, .. } => format!(
            "#Ref<{}.{}>",
            node,
            ids.iter().map(u32::to_string).collect::<Vec<_>>().join(".")
        ),
        OwnedTerm::Export {
            module,
            function,
            arity,
        } => format!("fun {module}:{function}/{arity}"),
        other => format!("{other:?}"),
    }
}
fn pretty_result(result: &CallResult) -> String {
    match result {
        CallResult::Ok(term) => format!("ok {}", pretty(term)),
        CallResult::Exception { class, reason, .. } => format!("{class}:{}", pretty(reason)),
        CallResult::Timeout => "timeout".into(),
        CallResult::TransportError(error) => format!("transport error: {error}"),
    }
}
fn term_mismatch(path: Option<&str>, a: &OwnedTerm, b: &OwnedTerm) -> Result<(), Option<Mismatch>> {
    Err(path.map(|path| Mismatch {
        path: path.into(),
        left: pretty(a),
        right: pretty(b),
    }))
}
fn mismatch(path: &str, a: impl std::fmt::Debug, b: impl std::fmt::Debug) -> Result<(), Mismatch> {
    Err(Mismatch {
        path: path.into(),
        left: format!("{a:?}"),
        right: format!("{b:?}"),
    })
}

fn compare_term(
    a: &OwnedTerm,
    b: &OwnedTerm,
    mode: CompareMode,
    path: &str,
) -> Result<(), Mismatch> {
    cmp_term(a, b, mode, Some(path))
        .map_err(|detail| detail.expect("comparison requested a report"))
}

fn exact_keys_match(a: &OwnedTerm, b: &OwnedTerm) -> bool {
    cmp_term(a, b, CompareMode::Exact, None).is_ok()
}

// Match the terms in both cases. A key probe has no report destination because unequal keys
// are expected during the search.
fn cmp_term(
    a: &OwnedTerm,
    b: &OwnedTerm,
    mode: CompareMode,
    path: Option<&str>,
) -> Result<(), Option<Mismatch>> {
    match (a, b) {
        (OwnedTerm::Int(x), OwnedTerm::Int(y)) if x == y => Ok(()),
        (OwnedTerm::BigInt(x), OwnedTerm::BigInt(y)) if x == y => Ok(()),
        (OwnedTerm::Int(x), OwnedTerm::BigInt(y)) | (OwnedTerm::BigInt(y), OwnedTerm::Int(x))
            if arinsal_etf::BigInt::from(*x) == *y =>
        {
            Ok(())
        }
        (OwnedTerm::Float(x), OwnedTerm::Float(y))
            if x.to_bits() == y.to_bits() || (matches!(mode, CompareMode::Equal) && x == y) =>
        {
            Ok(())
        }
        (OwnedTerm::Int(x), OwnedTerm::Float(y)) | (OwnedTerm::Float(y), OwnedTerm::Int(x))
            if matches!(mode, CompareMode::Equal)
                && float_integer(*y).as_ref() == Some(&arinsal_etf::BigInt::from(*x)) =>
        {
            Ok(())
        }
        (OwnedTerm::BigInt(x), OwnedTerm::Float(y))
        | (OwnedTerm::Float(y), OwnedTerm::BigInt(x))
            if matches!(mode, CompareMode::Equal)
                && float_integer(*y).is_some_and(|integer| &integer == x) =>
        {
            Ok(())
        }
        (OwnedTerm::Atom(x), OwnedTerm::Atom(y)) if x == y => Ok(()),
        (OwnedTerm::Nil, OwnedTerm::Nil) => Ok(()),
        (OwnedTerm::Binary(x), OwnedTerm::Binary(y)) if x == y => Ok(()),
        (
            OwnedTerm::BitString {
                bytes: xb,
                bits: xn,
            },
            OwnedTerm::BitString {
                bytes: yb,
                bits: yn,
            },
        ) if xb == yb && xn == yn => Ok(()),
        (OwnedTerm::Tuple(xs), OwnedTerm::Tuple(ys)) => cmp_seq(xs, ys, mode, path, "element"),
        (
            OwnedTerm::List {
                elems: xs,
                tail: xt,
            },
            OwnedTerm::List {
                elems: ys,
                tail: yt,
            },
        ) => {
            cmp_seq(xs, ys, mode, path, "element")?;
            cmp_term(xt, yt, mode, path)
                .map_err(|m| rebase(m, path, |path| format!("{path} → tail")))
        }
        (OwnedTerm::Map(xs), OwnedTerm::Map(ys)) if xs.len() == ys.len() => {
            for (position, (k, v)) in xs.iter().enumerate() {
                // Keys normally arrive in the same order. A reordered map needs a key search.
                let key_matches = |key: &OwnedTerm| exact_keys_match(k, key);
                let Some((_, other)) = ys
                    .get(position)
                    .filter(|(key, _)| key_matches(key))
                    .or_else(|| ys.iter().find(|(key, _)| key_matches(key)))
                else {
                    return Err(path.map(|path| Mismatch {
                        path: format!("{path} → key {}", pretty(k)),
                        left: pretty(v),
                        right: "missing".into(),
                    }));
                };
                cmp_term(v, other, mode, path)
                    .map_err(|m| rebase(m, path, |path| format!("{path} → key {}", pretty(k))))?;
            }
            Ok(())
        }
        (OwnedTerm::Float(_), OwnedTerm::Float(_)) => term_mismatch(path, a, b),
        _ if a == b => Ok(()),
        _ => term_mismatch(path, a, b),
    }
}
// Port of erts/emulator/beam/big.c (double_to_big), OTP-29.1.1.
fn float_integer(value: f64) -> Option<arinsal_etf::BigInt> {
    if !value.is_finite() || value.fract() != 0.0 {
        return None;
    }
    let mut heap = arinsal_term::VecHeap::new();
    let integer = arinsal_arith::big::from_double(value, &mut heap).ok()?;
    if let Some(small) = integer.as_small() {
        return Some(arinsal_etf::BigInt::from(small));
    }
    arinsal_term::raw::with_bignum_digits(integer, |digits, negative| {
        arinsal_etf::BigInt::from_digits(digits.to_vec(), negative)
    })
}
/// Move a mismatch found under `path` below `child`, which is formatted only for a report: a
/// success must not build a path string per element.
fn rebase(
    mismatch: Option<Mismatch>,
    path: Option<&str>,
    child: impl FnOnce(&str) -> String,
) -> Option<Mismatch> {
    let (mut mismatch, path) = mismatch.zip(path)?;
    let suffix = mismatch
        .path
        .strip_prefix(path)
        .expect("a mismatch path starts with the path it was compared under");
    mismatch.path = format!("{}{suffix}", child(path));
    Some(mismatch)
}

fn cmp_seq(
    xs: &[OwnedTerm],
    ys: &[OwnedTerm],
    mode: CompareMode,
    path: Option<&str>,
    name: &str,
) -> Result<(), Option<Mismatch>> {
    if xs.len() != ys.len() {
        return Err(path.map(|path| Mismatch {
            path: format!("{path} → arity/length"),
            left: xs.len().to_string(),
            right: ys.len().to_string(),
        }));
    }
    for (i, (x, y)) in xs.iter().zip(ys).enumerate() {
        cmp_term(x, y, mode, path)
            .map_err(|m| rebase(m, path, |path| format!("{path} → {name} {}", i + 1)))?;
    }
    Ok(())
}

/// Run a fixed case against two VMs and assert equivalent results.
#[macro_export]
macro_rules! difftest {
    ($name:ident, $m:expr, $f:expr, [$($arg:expr),* $(,)?]) => {
        #[test]
        fn $name() {
            let left = $crate::RefErl::start().expect("reference VM");
            let right = $crate::RefErl::start().expect("second reference VM");
            let args = vec![$($arg),*];
            let a = left.call($m, $f, &args);
            let b = right.call($m, $f, &args);
            $crate::compare(&a, &b, $crate::CompareMode::Exact).expect("differential mismatch");
        }
    };
    ($left:expr, $right:expr, $m:expr, $f:expr, [$($arg:expr),* $(,)?]) => {{
        let args = vec![$($arg),*];
        let a = $crate::Vm::call($left, $m, $f, &args);
        let b = $crate::Vm::call($right, $m, $f, &args);
        $crate::compare(&a, &b, $crate::CompareMode::Exact)
    }};
}

#[cfg(test)]
mod internal_tests {
    use super::*;

    #[test]
    fn integral_floats_use_erts_digit_magnitudes() {
        for value in [1.0, -1.0, (1_u64 << 52) as f64, 2_f64.powi(100), f64::MAX] {
            let integer = float_integer(value).unwrap();
            assert_eq!(integer.to_string(), format!("{value:.0}"));
        }
        assert_eq!(float_integer(-0.0), Some(arinsal_etf::BigInt::from(0_i64)));
        assert_eq!(float_integer(0.5), None);
    }

    #[test]
    fn restarts_after_reference_process_exits() {
        let erl = RefErl::start().unwrap();
        {
            let mut p = erl.process.lock().unwrap();
            p.child.kill().unwrap();
            p.child.wait_polled().unwrap();
        }
        assert_eq!(
            erl.call("erlang", "abs", &[OwnedTerm::Int(-5)]),
            CallResult::Ok(OwnedTerm::Int(5))
        );
    }

    #[test]
    fn hang_limits_scale_only_long_after_clauses() {
        let scale = timeout_scale();
        let got = scale_hang_limits(
            "receive a -> ok after 20000 -> t end, receive b after 5 -> x end, after",
        );
        let want = format!(
            "receive a -> ok after {} -> t end, receive b after 5 -> x end, after",
            20000 * scale
        );
        assert_eq!(got, want);
    }
}
