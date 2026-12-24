//! Differential runner for tier2_fuzz: compiles generated modules with `erlc`, evaluates them on
//! a persistent reference `erl` 29.1.1 node and a persistent Arinsal node, and compares results,
//! exceptions (class, reason, stack trace), and reductions for every call.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaseOutcome {
    pub reds: u64,
    pub canon: Vec<u8>,
    pub pretty: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EvalResponse {
    /// The outcome of each case, and how many functions of the module had a tier-2 region
    /// when they ran (0 on erl).
    Ok(Vec<CaseOutcome>, u32),
    LoadError(String),
    Timeout(String),
    WorkerCrash(String),
    NodeDied(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum MismatchKind {
    ValueDiff,
    ExceptionDiff,
    ReductionsDiff,
    LoadError,
    Timeout,
    ArinsalCrash,
    Other,
}

impl MismatchKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::ValueDiff => "value_diff",
            Self::ExceptionDiff => "exception_diff",
            Self::ReductionsDiff => "reductions_diff",
            Self::LoadError => "load_error",
            Self::Timeout => "timeout",
            Self::ArinsalCrash => "arinsal_crash",
            Self::Other => "other",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Mismatch {
    pub kind: MismatchKind,
    pub case_index: Option<usize>,
    pub summary: String,
    pub erl_resp: EvalResponse,
    pub arinsal_resp: EvalResponse,
}

/// The stages of a function's life in which `fuzz_worker` runs every case, in the order of the
/// outcomes (`run_phases`).
const STAGES: [&str; 8] = [
    "cold",
    "installing",
    "installed",
    "worn",
    "traced",
    "untraced",
    "old",
    "reloaded",
];

/// The stage and the case of outcome `i` of a module with `n_cases` cases.
pub fn stage_of(i: usize, n_cases: usize) -> String {
    let stage = STAGES.get(i / n_cases.max(1)).unwrap_or(&"?");
    format!("{stage} case {}", i % n_cases.max(1))
}

pub struct WorkerNode {
    label: String,
    program: PathBuf,
    ebin_dir: PathBuf,
    env: Vec<(String, String)>,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
}

impl WorkerNode {
    pub fn spawn(
        label: impl Into<String>,
        program: PathBuf,
        ebin_dir: PathBuf,
        env: Vec<(String, String)>,
    ) -> io::Result<Self> {
        let label = label.into();
        let (child, stdin, stdout) = spawn_child(&program, &ebin_dir, &env)?;
        let mut node = Self {
            label,
            program,
            ebin_dir,
            env,
            child,
            stdin: Some(stdin),
            stdout,
        };
        node.ping()?;
        Ok(node)
    }

    pub fn restart(&mut self) -> io::Result<()> {
        self.kill_and_wait();
        let (child, stdin, stdout) = spawn_child(&self.program, &self.ebin_dir, &self.env)?;
        self.child = child;
        self.stdin = Some(stdin);
        self.stdout = stdout;
        self.ping()
    }

    fn ping(&mut self) -> io::Result<()> {
        self.send_frame(&[0])?;
        let resp = self.recv_frame()?;
        if resp == b"\x00pong" {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "{} unexpected ping reply: {:?}",
                self.label,
                String::from_utf8_lossy(&resp)
            )))
        }
    }

    pub fn send_run(
        &mut self,
        mod_name: &str,
        beam: &[u8],
        timeout_ms: u32,
        pretty: bool,
    ) -> io::Result<()> {
        let mod_bytes = mod_name.as_bytes();
        let flags: u8 = if pretty { 1 } else { 0 };
        let mut buf = Vec::with_capacity(8 + mod_bytes.len() + beam.len());
        buf.push(1);
        buf.push(flags);
        buf.extend_from_slice(&timeout_ms.to_be_bytes());
        buf.extend_from_slice(&(mod_bytes.len() as u16).to_be_bytes());
        buf.extend_from_slice(mod_bytes);
        buf.extend_from_slice(beam);
        self.send_frame(&buf)
    }

    pub fn recv_run(&mut self) -> EvalResponse {
        match self.recv_frame() {
            Ok(data) => decode_response(&data),
            Err(e) => {
                let status = self.child.try_wait().ok().flatten();
                EvalResponse::NodeDied(format!("{} io error ({e}); status={status:?}", self.label))
            }
        }
    }

    pub fn compile_file_fast(&mut self, erl_path: &Path) -> Result<Vec<u8>, String> {
        let pbytes = erl_path.to_string_lossy();
        let pb = pbytes.as_bytes();
        let mut buf = Vec::with_capacity(3 + pb.len());
        buf.push(3);
        buf.extend_from_slice(&(pb.len() as u16).to_be_bytes());
        buf.extend_from_slice(pb);
        self.send_frame(&buf)
            .map_err(|e| format!("send compile: {e}"))?;
        let resp = self
            .recv_frame()
            .map_err(|e| format!("recv compile: {e}"))?;
        if resp.is_empty() {
            return Err("empty compile reply".into());
        }
        if resp[0] == 0 {
            Ok(resp[1..].to_vec())
        } else {
            Err(String::from_utf8_lossy(&resp[1..]).into_owned())
        }
    }

    pub fn stop(mut self) {
        if self.send_frame(&[2]).is_ok() {
            let _ = self.recv_frame();
        }
        self.kill_and_wait();
    }

    fn send_frame(&mut self, payload: &[u8]) -> io::Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "stdin closed"))?;
        let len = (payload.len() as u32).to_be_bytes();
        stdin.write_all(&len)?;
        stdin.write_all(payload)?;
        stdin.flush()
    }

    fn recv_frame(&mut self) -> io::Result<Vec<u8>> {
        let mut len_buf = [0u8; 4];
        self.stdout.read_exact(&mut len_buf)?;
        let len = u32::from_be_bytes(len_buf) as usize;
        let mut data = vec![0u8; len];
        self.stdout.read_exact(&mut data)?;
        Ok(data)
    }

    fn kill_and_wait(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for WorkerNode {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

fn spawn_child(
    program: &Path,
    ebin_dir: &Path,
    env: &[(String, String)],
) -> io::Result<(Child, ChildStdin, ChildStdout)> {
    let mut cmd = Command::new(program);
    cmd.args(["-noshell", "-pa"])
        .arg(ebin_dir)
        .args(["-s", "fuzz_worker", "main"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn()?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("missing stdin"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("missing stdout"))?;
    Ok((child, stdin, stdout))
}

fn decode_response(data: &[u8]) -> EvalResponse {
    if data.is_empty() {
        return EvalResponse::WorkerCrash("empty reply".into());
    }
    let tag = data[0];
    let rest = &data[1..];
    match tag {
        0 => {
            if rest.len() < 6 {
                return EvalResponse::WorkerCrash("truncated ok header".into());
            }
            let installed = u32::from_be_bytes(rest[0..4].try_into().unwrap());
            let num = u16::from_be_bytes([rest[4], rest[5]]) as usize;
            let mut off = 6;
            let mut cases = Vec::with_capacity(num);
            for _ in 0..num {
                if off + 12 > rest.len() {
                    return EvalResponse::WorkerCrash("truncated case".into());
                }
                let reds = u64::from_be_bytes(rest[off..off + 8].try_into().unwrap());
                off += 8;
                let clen = u32::from_be_bytes(rest[off..off + 4].try_into().unwrap()) as usize;
                off += 4;
                if off + clen + 4 > rest.len() {
                    return EvalResponse::WorkerCrash("truncated canon".into());
                }
                let canon = rest[off..off + clen].to_vec();
                off += clen;
                let plen = u32::from_be_bytes(rest[off..off + 4].try_into().unwrap()) as usize;
                off += 4;
                if off + plen > rest.len() {
                    return EvalResponse::WorkerCrash("truncated pretty".into());
                }
                let pretty = String::from_utf8_lossy(&rest[off..off + plen]).into_owned();
                off += plen;
                cases.push(CaseOutcome {
                    reds,
                    canon,
                    pretty,
                });
            }
            EvalResponse::Ok(cases, installed)
        }
        1 => EvalResponse::LoadError(String::from_utf8_lossy(rest).into_owned()),
        3 => EvalResponse::Timeout(String::from_utf8_lossy(rest).into_owned()),
        4 => EvalResponse::WorkerCrash(String::from_utf8_lossy(rest).into_owned()),
        other => EvalResponse::WorkerCrash(format!("unknown reply tag {other}")),
    }
}

pub struct DiffPair {
    pub erl: WorkerNode,
    pub arinsal: WorkerNode,
    pub timeout_ms: u32,
}

impl DiffPair {
    pub fn eval_both(
        &mut self,
        mod_name: &str,
        beam: &[u8],
        pretty: bool,
    ) -> (EvalResponse, EvalResponse) {
        let erl_send = self.erl.send_run(mod_name, beam, self.timeout_ms, pretty);
        let arinsal_send = self
            .arinsal
            .send_run(mod_name, beam, self.timeout_ms, pretty);

        let erl_resp = match erl_send {
            Ok(()) => self.erl.recv_run(),
            Err(e) => EvalResponse::NodeDied(format!("erl send error: {e}")),
        };
        let arinsal_resp = match arinsal_send {
            Ok(()) => self.arinsal.recv_run(),
            Err(e) => EvalResponse::NodeDied(format!("arinsal send error: {e}")),
        };

        if matches!(erl_resp, EvalResponse::NodeDied(_)) {
            let _ = self.erl.restart();
        }
        if matches!(arinsal_resp, EvalResponse::NodeDied(_)) {
            let _ = self.arinsal.restart();
        }
        (erl_resp, arinsal_resp)
    }

    /// Runs `mod_name` on both nodes: how many of its functions ran in a tier-2 region on
    /// Arinsal, or the first difference.
    pub fn check_module(&mut self, mod_name: &str, beam: &[u8]) -> Result<u32, Mismatch> {
        let (erl_resp, arinsal_resp) = self.eval_both(mod_name, beam, false);
        let Some(mut mismatch) = compare_responses(&erl_resp, &arinsal_resp) else {
            let EvalResponse::Ok(_, installed) = arinsal_resp else {
                unreachable!("equal responses are both Ok");
            };
            return Ok(installed);
        };
        // Re-run with pretty formatting on both nodes so reports and diffs are human-readable.
        if mismatch.kind != MismatchKind::ArinsalCrash {
            let (ep, ap) = self.eval_both(mod_name, beam, true);
            if let Some(pretty_mm) = compare_responses(&ep, &ap) {
                mismatch = pretty_mm;
            }
        }
        Err(mismatch)
    }
}

pub fn compare_responses(erl: &EvalResponse, arinsal: &EvalResponse) -> Option<Mismatch> {
    match (erl, arinsal) {
        (EvalResponse::Ok(ec, _), EvalResponse::Ok(ac, _)) => {
            if ec.len() != ac.len() {
                return Some(Mismatch {
                    kind: MismatchKind::Other,
                    case_index: None,
                    summary: format!("case count differs: erl={} arinsal={}", ec.len(), ac.len()),
                    erl_resp: erl.clone(),
                    arinsal_resp: arinsal.clone(),
                });
            }
            for (i, (e, a)) in ec.iter().zip(ac.iter()).enumerate() {
                if e.canon != a.canon {
                    let is_exc = looks_like_exc(&e.canon) || looks_like_exc(&a.canon);
                    let kind = if is_exc {
                        MismatchKind::ExceptionDiff
                    } else {
                        MismatchKind::ValueDiff
                    };
                    let summary = if !e.pretty.is_empty() || !a.pretty.is_empty() {
                        format!(
                            "case #{i} {}: erl={} (reds={}) vs arinsal={} (reds={})",
                            kind.label(),
                            truncate(&e.pretty, 200),
                            e.reds,
                            truncate(&a.pretty, 200),
                            a.reds
                        )
                    } else {
                        format!(
                            "case #{i} {}: erl reds={} len={} vs arinsal reds={} len={}",
                            kind.label(),
                            e.reds,
                            e.canon.len(),
                            a.reds,
                            a.canon.len()
                        )
                    };
                    return Some(Mismatch {
                        kind,
                        case_index: Some(i),
                        summary,
                        erl_resp: erl.clone(),
                        arinsal_resp: arinsal.clone(),
                    });
                }
                // A region may charge fewer reductions than erl (it removes work), never more.
                if a.reds > e.reds {
                    return Some(Mismatch {
                        kind: MismatchKind::ReductionsDiff,
                        case_index: Some(i),
                        summary: format!(
                            "case #{i} reductions_diff: erl={} vs arinsal={} (delta={:+})",
                            e.reds,
                            a.reds,
                            a.reds as i128 - e.reds as i128
                        ),
                        erl_resp: erl.clone(),
                        arinsal_resp: arinsal.clone(),
                    });
                }
            }
            None
        }
        (_, EvalResponse::NodeDied(msg)) => Some(Mismatch {
            kind: MismatchKind::ArinsalCrash,
            case_index: None,
            summary: format!("arinsal_crash: {msg}"),
            erl_resp: erl.clone(),
            arinsal_resp: arinsal.clone(),
        }),
        (EvalResponse::Ok(..), EvalResponse::Timeout(msg)) => Some(Mismatch {
            kind: MismatchKind::Timeout,
            case_index: None,
            summary: format!("arinsal timeout: {msg}"),
            erl_resp: erl.clone(),
            arinsal_resp: arinsal.clone(),
        }),
        (EvalResponse::Timeout(e), EvalResponse::Timeout(a)) => {
            // Both timed out — flag it so we notice if generator produced a slow module.
            Some(Mismatch {
                kind: MismatchKind::Timeout,
                case_index: None,
                summary: format!("both timed out: erl={e} arinsal={a}"),
                erl_resp: erl.clone(),
                arinsal_resp: arinsal.clone(),
            })
        }
        (_, EvalResponse::LoadError(msg)) => Some(Mismatch {
            kind: MismatchKind::LoadError,
            case_index: None,
            summary: format!("arinsal load_error: {msg}"),
            erl_resp: erl.clone(),
            arinsal_resp: arinsal.clone(),
        }),
        _ => Some(Mismatch {
            kind: MismatchKind::Other,
            case_index: None,
            summary: format!("response mismatch: erl={erl:?} vs arinsal={arinsal:?}"),
            erl_resp: erl.clone(),
            arinsal_resp: arinsal.clone(),
        }),
    }
}

/// ETF of `{exc, ...}` starts with 131 (version), 104 (SMALL_TUPLE_EXT), 4 (arity), 119 (SMALL_ATOM_UTF8_EXT), 3, b"exc".
fn looks_like_exc(etf: &[u8]) -> bool {
    etf.len() >= 8
        && etf[0] == 131
        && etf[1] == 104
        && etf[2] == 4
        && etf[3] == 119
        && etf[4] == 3
        && &etf[5..8] == b"exc"
}

fn truncate(s: &str, max: usize) -> &str {
    if s.len() <= max {
        s
    } else {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        &s[..end]
    }
}

/// Format an `EvalResponse` into readable multi-line text for `erl_out.txt` / `arinsal_out.txt`.
pub fn format_response(resp: &EvalResponse) -> String {
    match resp {
        EvalResponse::Ok(cases, installed) => {
            let mut out = format!("{installed} functions in tier-2 regions\n");
            for (i, c) in cases.iter().enumerate() {
                let text = if c.pretty.is_empty() {
                    format!("<etf {} bytes>", c.canon.len())
                } else {
                    c.pretty.clone()
                };
                out.push_str(&format!("case #{i} (reds={}): {text}\n", c.reds));
            }
            out
        }
        other => format!("{other:?}\n"),
    }
}

/// Compile a single Erlang source string with `erlc -W0` and return the BEAM bytes.
pub fn compile_single_erlc(
    scratch_dir: &Path,
    mod_name: &str,
    source: &str,
) -> Result<Vec<u8>, String> {
    let erl_path = scratch_dir.join(format!("{mod_name}.erl"));
    let beam_path = scratch_dir.join(format!("{mod_name}.beam"));
    let _ = std::fs::remove_file(&beam_path);
    std::fs::write(&erl_path, source).map_err(|e| format!("write {mod_name}.erl: {e}"))?;
    let out = Command::new("erlc")
        .arg("-W0")
        .arg("-o")
        .arg(scratch_dir)
        .arg(&erl_path)
        .output()
        .map_err(|e| format!("spawn erlc: {e}"))?;
    let _ = std::fs::remove_file(&erl_path);
    if !out.status.success() {
        return Err(format!(
            "erlc failed ({:?}): {}{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let beam = std::fs::read(&beam_path).map_err(|e| format!("read {mod_name}.beam: {e}"))?;
    let _ = std::fs::remove_file(&beam_path);
    Ok(beam)
}

/// Compile a batch of `(mod_name, source)` files in a single `erlc -W0` invocation, falling back
/// to individual compiles if the batch fails.
pub fn compile_batch_erlc(
    scratch_dir: &Path,
    items: &[(String, String)],
) -> Vec<Result<Vec<u8>, String>> {
    if items.is_empty() {
        return Vec::new();
    }
    if std::fs::create_dir_all(scratch_dir).is_err() {
        return items
            .iter()
            .map(|_| Err("failed to create batch scratch dir".into()))
            .collect();
    }
    let mut paths = Vec::with_capacity(items.len());
    for (name, src) in items {
        let p = scratch_dir.join(format!("{name}.erl"));
        if let Err(e) = std::fs::write(&p, src) {
            return items
                .iter()
                .map(|_| Err(format!("write {name}.erl: {e}")))
                .collect();
        }
        paths.push(p);
    }

    let mut cmd = Command::new("erlc");
    cmd.arg("-W0").arg("-o").arg(scratch_dir);
    for p in &paths {
        cmd.arg(p);
    }
    let out = cmd.output();
    let results = match out {
        Ok(o) if o.status.success() => items
            .iter()
            .map(|(name, _)| {
                let bp = scratch_dir.join(format!("{name}.beam"));
                std::fs::read(&bp).map_err(|e| format!("read {name}.beam: {e}"))
            })
            .collect(),
        _ => {
            // Fall back to per-file compile so one bad module doesn't poison the batch.
            items
                .iter()
                .map(|(name, src)| compile_single_erlc(scratch_dir, name, src))
                .collect()
        }
    };
    let _ = std::fs::remove_dir_all(scratch_dir);
    results
}

/// Discover OTP root by asking `erl` once.
pub fn discover_otp_root() -> io::Result<PathBuf> {
    if let Ok(v) = std::env::var("ARINSAL_OTP_ROOT") {
        let p = PathBuf::from(v);
        if p.is_dir() {
            return Ok(p);
        }
    }
    let out = Command::new("erl")
        .args([
            "-noshell",
            "-eval",
            "io:format(\"~s\", [code:root_dir()]), halt().",
        ])
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other("erl failed to report code:root_dir()"));
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok(PathBuf::from(s))
}

/// Build the environment variables needed to spawn `arinsal`.
pub fn arinsal_env(arinsal_bin: &Path, otp_root: &Path) -> Vec<(String, String)> {
    let mut env = vec![("ERL_ROOTDIR".into(), otp_root.display().to_string())];
    if let Some(dir) = arinsal_bin.parent()
        && dir.join("erl_child_setup").is_file()
    {
        env.push(("BINDIR".into(), dir.display().to_string()));
    }
    env
}
