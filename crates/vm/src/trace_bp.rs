//! Function call trace breakpoints and call counters.
//!
//! Port of per-function breakpoint and debugger state from erts/emulator/beam/beam_bp.c,
//! beam_debug.c, and erl_debugger.c, OTP-29.1.1.

use crate::Pid;
use crate::trace::ErtsTraceSession;
use crate::trace::raw::SessionPointer;
use arinsal_etf::OwnedTerm;
use arinsal_term::{ErtsCodeMfa, Term};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

mod raw;
pub(crate) use raw::GenericBp;

// Port of erts/emulator/beam/beam_bp.c:55-66 (ERTS_BPF_*), OTP-29.1.1.
pub(crate) const BPF_LOCAL_TRACE: u32 = 0x01;
pub(crate) const BPF_META_TRACE: u32 = 0x02;
const BPF_COUNT: u32 = 0x04;
pub(crate) const BPF_COUNT_ACTIVE: u32 = 0x08;
pub(crate) const BPF_DEBUG: u32 = 0x10;
pub(crate) const BPF_TIME_TRACE: u32 = 0x20;
pub(crate) const BPF_TIME_TRACE_ACTIVE: u32 = 0x40;
pub(crate) const BPF_GLOBAL_TRACE: u32 = 0x80;
pub(crate) const BPF_MEM_TRACE: u32 = 0x100;
pub(crate) const BPF_MEM_TRACE_ACTIVE: u32 = 0x200;
const BPF_ALL: u32 = 0x3FF;

/// Port of erts/emulator/beam/beam_bp.h:104-109 (enum erts_break_op), OTP-29.1.1.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BreakOp {
    Nop,
    Set,
    Restart,
    Pause,
}

/// Port of erts/emulator/beam/erl_bif_trace.c (struct trace_pattern_flags), OTP-29.1.1.
#[derive(Clone, Copy, Default)]
pub(crate) struct TracePatternFlags {
    /// Any of the flags below: a code breakpoint rather than export (global) tracing.
    pub(crate) breakpoint: bool,
    pub(crate) local: bool,
    pub(crate) meta: bool,
    pub(crate) call_count: bool,
    pub(crate) call_time: bool,
    pub(crate) call_memory: bool,
}

impl TracePatternFlags {
    /// `erts_trace_pattern_flags_off`.
    pub(crate) const fn off() -> Self {
        Self {
            breakpoint: false,
            local: false,
            meta: false,
            call_count: false,
            call_time: false,
            call_memory: false,
        }
    }
}

/// A function matched by a trace pattern (erts BpFunction).
#[derive(Clone)]
pub(crate) struct BpFunction {
    /// Function code info or the info in its export entry.
    code_info: usize,
    /// Current module entry. A native export can have no module entry.
    module: Option<&'static crate::module::Module>,
}

impl BpFunction {
    /// `&fs[i].mod->curr` of a matched local function.
    // Port of erts/emulator/beam/beam_bp.c:2087 (set_break), OTP-29.1.1.
    fn local_instance(&self) -> &'static crate::module::ModuleInstance {
        self.module
            .and_then(crate::module::Module::curr)
            .expect("matched local function still has current code")
    }
}

fn mfa_matches(template: &ErtsCodeMfa, specified: usize, mfa: &ErtsCodeMfa) -> bool {
    (specified < 1 || template.module == mfa.module)
        && (specified < 2 || template.function == mfa.function)
        && (specified < 3 || template.arity == mfa.arity)
}

/// Parse a breakpoint MFA whose wildcard components form a suffix.
// Port of erts/emulator/beam/erl_bif_trace.c:476-490 (trace_pattern), OTP-29.1.1.
pub(crate) fn get_bp_mfa(spec: Term) -> Option<(ErtsCodeMfa, usize)> {
    let (3, fields @ [module, function, arity]) = crate::natives::raw::tuple_prefix::<3>(spec)?
    else {
        return None;
    };
    let wildcard = crate::atom_cache::put("_");
    module.as_atom()?;
    function.as_atom()?;
    let specified = fields.iter().take_while(|&&term| term != wildcard).count();
    if fields[specified..].iter().any(|&term| term != wildcard) {
        return None;
    }
    let arity = if specified == 3 {
        arity.as_small()? as usize
    } else {
        0
    };
    Some((
        ErtsCodeMfa {
            module: crate::native_hooks::raw(module),
            function: crate::native_hooks::raw(function),
            arity,
        },
        specified,
    ))
}

/// Match current functions by MFA in the module code headers.
// Port of erts/emulator/beam/beam_bp.c:183 (erts_bp_match_functions), OTP-29.1.1.
pub(crate) fn erts_bp_match_functions(
    mfa: &ErtsCodeMfa,
    specified: usize,
    ignore_bifs: bool,
) -> Vec<BpFunction> {
    let ix = crate::code_ix::erts_active_code_ix();
    let modules = crate::module::modules(ix)
        .filter_map(|module| Some((module, code_infos(module.curr()?))))
        .collect::<Vec<_>>();
    let mut matching = Vec::with_capacity(modules.iter().map(|(_, infos)| infos.len()).sum());
    for (module, infos) in modules {
        if specified > 0 && crate::native_hooks::raw(Term::atom(module.module)) != mfa.module {
            continue;
        }
        for &code_info in infos {
            let current = &crate::natives::raw::code_info(code_info).mfa;
            if !mfa_matches(mfa, specified, current)
                || (ignore_bifs
                    && crate::export::find_export_entry(current, ix)
                        .is_some_and(|export| export.bif_number() >= 0))
            {
                continue;
            }
            matching.push(BpFunction {
                code_info,
                module: Some(module),
            });
        }
    }
    matching
}

/// Match callable entries by MFA in the active export table.
// Port of erts/emulator/beam/beam_bp.c:262 (erts_bp_match_export), OTP-29.1.1.
pub(crate) fn erts_bp_match_export(mfa: &ErtsCodeMfa, specified: usize) -> Vec<BpFunction> {
    let ix = crate::code_ix::erts_active_code_ix();
    let exports = crate::export::table().objects(ix);
    let mut matching = Vec::with_capacity(exports.size_hint().0);
    for export in exports {
        if !mfa_matches(mfa, specified, &export.info.mfa) {
            continue;
        }
        if crate::export::is_export_trampoline_active(export, ix)
            && !crate::export::has_export_breakpoint(export)
        {
            continue;
        }
        matching.push(BpFunction {
            code_info: std::ptr::from_ref(&export.info) as usize,
            module: crate::module::erts_get_module(&export.module(), ix),
        });
    }
    matching
}

fn code_infos(instance: &crate::module::ModuleInstance) -> &[usize] {
    let functions =
        crate::code_ix::raw::code_header_functions(instance.code().native().code_header());
    &functions[..functions.len() - 1]
}

/// Find the local code info of an exact MFA in the current module.
// Port of erts/emulator/beam/beam_bp.c:1885 (erts_find_local_func), OTP-29.1.1.
pub(crate) fn erts_find_local_func(mfa: &ErtsCodeMfa) -> Option<usize> {
    let module = crate::native_hooks::from_raw(mfa.module).as_atom()?;
    let module = crate::module::erts_get_module(&module, crate::code_ix::erts_active_code_ix())?;
    code_infos(module.curr()?).iter().copied().find(|&ci| {
        let current = &crate::natives::raw::code_info(ci).mfa;
        current.function == mfa.function && current.arity == mfa.arity
    })
}

/// A trace match specification and the program compiled by `trace_pattern`.
// Port of erts/emulator/beam/beam_bp.c (MatchSetRef / erts_match_set_compile), OTP-29.1.1: erts
// compiles the match set once in `trace_pattern` and every call runs the stored Binary.
pub(crate) struct MatchSpec {
    pub(crate) source: OwnedTerm,
    pub(crate) program: crate::db::match_spec::MatchProgram,
}

impl MatchSpec {
    pub(crate) fn new(source: OwnedTerm, program: crate::db::match_spec::MatchProgram) -> Self {
        Self { source, program }
    }
}

/// The mutable tracer held by one function's meta breakpoint data.
// Port of erts/emulator/beam/beam_bp.h (BpMetaTracer), OTP-29.1.1.
pub(crate) struct MetaTracer {
    tracer: crate::trace::AtomicErtsTracer,
}

impl MetaTracer {
    /// The tracer word, valid until this thread's next thread progress.
    pub(crate) fn tracer(&self) -> arinsal_term::Term {
        self.tracer.load()
    }

    /// The tracer module asked to remove the tracer `old` (`am_remove`), or it is gone.
    pub(crate) fn clear(&self, old: arinsal_term::Term) {
        self.tracer.clear(old);
    }
}

fn new_meta_tracer(tracer: crate::trace::ErtsTracer) -> Arc<MetaTracer> {
    Arc::new(MetaTracer {
        tracer: crate::trace::AtomicErtsTracer::new(tracer),
    })
}

/// Port of erts/emulator/beam/beam_bp.h (bp_pid_timem_hash_t's owner, BpTimemTrace),
/// OTP-29.1.1: per-process call count and accumulated time or memory for one function, with
/// one bucket hash per normal scheduler and a shared dirty-scheduler hash.
pub(crate) struct TimemTrace {
    threads: raw::TimemThreads,
}

/// `bp_pid_timem_bucket_t`; `pid` is the pid term, `NIL` in an empty bucket.
// Port of erts/emulator/beam/beam_bp.h (bp_pid_timem_bucket_t), OTP-29.1.1.
#[derive(Clone, Copy)]
struct TimemBucket {
    pid: u64,
    count: i64,
    accumulator: i64,
}

/// `bp_pid_timem_hash_t`: open addressing with linear probing; `n` is `buckets.len()`.
// Port of erts/emulator/beam/beam_bp.h (bp_pid_timem_hash_t), OTP-29.1.1.
struct TimemHash {
    used: usize,
    buckets: Box<[TimemBucket]>,
}

// Port of erts/emulator/beam/beam_bp.c (bp_hash_alloc), OTP-29.1.1.
fn bp_hash_alloc(n: usize) -> TimemHash {
    let empty = TimemBucket {
        pid: Term::NIL.word(),
        count: 0,
        accumulator: 0,
    };
    TimemHash {
        used: 0,
        buckets: vec![empty; n].into_boxed_slice(),
    }
}

impl TimemHash {
    /// `(pid >> _TAG_IMMED1_SIZE) % n`.
    #[inline(always)]
    fn hval(pid: u64, n: usize) -> usize {
        (pid >> 4) as usize % n
    }

    // Port of erts/emulator/beam/beam_bp.c (bp_hash_rehash), OTP-29.1.1.
    #[cold]
    fn bp_hash_rehash(&mut self, n: usize) {
        let mut dst = bp_hash_alloc(n);
        for bucket in &self.buckets {
            if bucket.pid != Term::NIL.word() {
                let mut hval = Self::hval(bucket.pid, n);
                while dst.buckets[hval].pid != Term::NIL.word() {
                    hval = (hval + 1) % n;
                }
                dst.buckets[hval] = *bucket;
            }
        }
        dst.used = self.used;
        *self = dst;
    }

    // Port of erts/emulator/beam/beam_bp.c (bp_hash_get), OTP-29.1.1.
    #[inline(always)]
    fn bp_hash_get(&mut self, pid: u64) -> Option<&mut TimemBucket> {
        let n = self.buckets.len();
        let mut hval = Self::hval(pid, n);
        while self.buckets[hval].pid != pid {
            if self.buckets[hval].pid == Term::NIL.word() {
                return None;
            }
            hval = (hval + 1) % n;
        }
        Some(&mut self.buckets[hval])
    }

    // Port of erts/emulator/beam/beam_bp.c (bp_hash_put), OTP-29.1.1.
    fn bp_hash_put(&mut self, sitem: TimemBucket) {
        // Rehash a saturated hash.
        if self.used as f32 / self.buckets.len() as f32 > 0.7_f32 {
            self.bp_hash_rehash(self.buckets.len() * 2);
        }
        let n = self.buckets.len();
        let mut hval = Self::hval(sitem.pid, n);
        while self.buckets[hval].pid != Term::NIL.word() {
            hval = (hval + 1) % n;
        }
        self.buckets[hval] = sitem;
        self.used += 1;
    }
}

// Port of erts/emulator/beam/beam_bp.c (bp_hash_accum), OTP-29.1.1.
fn bp_hash_accum(hash: &mut Option<TimemHash>, sitem: TimemBucket) {
    let hash = hash.get_or_insert_with(|| bp_hash_alloc(32));
    match hash.bp_hash_get(sitem.pid) {
        Some(item) => {
            item.count += sitem.count;
            item.accumulator += sitem.accumulator;
        }
        None => hash.bp_hash_put(sitem),
    }
}

/// The `(pid, count, accumulator)` items of a total hash, in bucket order.
// Port of erts/emulator/beam/beam_bp.c (erts_build_timem_info: the bucket walk), OTP-29.1.1.
fn timem_items(tot: Option<TimemHash>) -> TimemSnapshot {
    tot.iter()
        .flat_map(|hash| &hash.buckets)
        .filter(|item| item.pid != Term::NIL.word())
        .map(|item| {
            let pid = Pid::from_term(arinsal_term::raw::term_from_bits(item.pid))
                .expect("a timem bucket holds a pid");
            (pid, item.count, item.accumulator)
        })
        .collect()
}

impl Default for TimemTrace {
    // Port of erts/emulator/beam/beam_bp.c (bp_calltrace_alloc), OTP-29.1.1: one hash per normal
    // scheduler plus the dirty-scheduler hash, each allocated on first use.
    fn default() -> Self {
        Self {
            threads: raw::TimemThreads::new(crate::erts_no_schedulers() + 1),
        }
    }
}

impl TimemTrace {
    /// `bp_hash_accum(&bdt->threads[six], &sitem)`: the hash of the scheduler that holds `six`.
    #[inline(always)]
    fn accum(&self, six: &raw::BpSchedIx<'_>, sitem: TimemBucket) {
        self.threads
            .with_hash(six, |hash| bp_hash_accum(hash, sitem));
    }

    /// The per-scheduler hashes collected into one. The caller is behind the thread progress
    /// barrier that ends every scheduler's accumulation, or the counters are paused.
    // Port of erts/emulator/beam/beam_bp.c (collect_timem_info and its callers), OTP-29.1.1.
    pub(crate) fn snapshot(&self) -> TimemSnapshot {
        let mut tot = None;
        self.threads
            .for_each_item(|item| bp_hash_accum(&mut tot, item));
        timem_items(tot)
    }
}

/// Port of erts/emulator/beam/beam_bp.h:75-83 (GenericBpData), OTP-29.1.1.
#[derive(Clone, Default)]
pub(crate) struct GenericBpData {
    pub(crate) flags: u32,
    pub(crate) local_ms: Option<Arc<MatchSpec>>,
    pub(crate) meta_ms: Option<Arc<MatchSpec>>,
    pub(crate) meta_tracer: Option<Arc<MetaTracer>>,
    pub(crate) count: Option<Arc<AtomicU64>>,
    pub(crate) time: Option<Arc<TimemTrace>>,
    pub(crate) memory: Option<Arc<TimemTrace>>,
}

// Port of erts/emulator/beam/beam_bp.c (erts_bp_init, erts_commit_staged_bp), OTP-29.1.1.
static ERTS_ACTIVE_BP_INDEX: AtomicU32 = AtomicU32::new(0);

/// Breakpoint data readers use this slot until the next code barrier.
pub(crate) fn erts_active_bp_ix() -> usize {
    ERTS_ACTIVE_BP_INDEX.load(Ordering::Acquire) as usize
}

/// The code modification holder writes to the other slot.
pub(crate) fn erts_staging_bp_ix() -> usize {
    erts_active_bp_ix() ^ 1
}

/// The `ErtsCodeInfo` of every function in `code_hdr->functions`.
fn local_code_infos(instance: &crate::module::ModuleInstance) -> Vec<usize> {
    let version = instance.code().native();
    (0..).map_while(|index| version.function(index)).collect()
}

/// The `Export.info` of every export of `module`.
fn export_code_infos(module: &str, ix: usize) -> Vec<usize> {
    let Some(atom) = arinsal_term::global_atoms().get(module) else {
        return Vec::new();
    };
    crate::export::exports_of(atom, ix)
        .map(|export| std::ptr::from_ref(&export.info) as usize)
        .collect()
}

/// The code infos of the functions and exports of `module` that this node has breakpoints on.
fn module_breakpoint_infos(
    module: &str,
) -> (
    Option<&'static crate::module::ModuleInstance>,
    Vec<usize>,
    Vec<usize>,
) {
    let ix = crate::code_ix::erts_active_code_ix();
    let instance = crate::module::erts_get_module(module, ix).and_then(crate::module::Module::curr);
    let has_bp = |ci: &usize| raw::head(*ci).is_some();
    let locals = instance
        .map(local_code_infos)
        .unwrap_or_default()
        .into_iter()
        .filter(has_bp)
        .collect();
    let exports = export_code_infos(module, ix)
        .into_iter()
        .filter(has_bp)
        .collect();
    (instance, locals, exports)
}

/// Breakpoints belong to a code instance: breakpoints set before a module was loaded,
/// upgraded or deleted never apply to the module's later code.
// Port of erts/emulator/beam/beam_bp.c:854-921 (erts_clear_module_break,
// erts_clear_all_export_break), called from erts/emulator/beam/beam_bif_load.c:470-480 and
// 714-720 and beam_load.c:283-296, OTP-29.1.1.
pub(crate) fn module_code_changed(module: &str) {
    let (instance, locals, exports) = module_breakpoint_infos(module);
    if locals.is_empty() && exports.is_empty() {
        return;
    }
    for &ci in locals.iter().chain(&exports) {
        clear_all_sessions_function_break(ci);
    }
    erts_commit_staged_bp();
    // `uninstall_breakpoint`: the code of a cleared function stops calling the breakpoint.
    let flags = locals.iter().map(|&ci| (ci, false)).collect::<Vec<_>>();
    if let Some(instance) = instance {
        crate::beamasm_integration::patch_native_breakpoints(instance.code().native(), &flags);
        for ci in locals {
            raw::consolidate(ci, Some(instance));
        }
    }
    for ci in exports {
        raw::consolidate(ci, None);
    }
    raw::erts_free_breakpoints();
}

/// Whether functions of `module` have breakpoints
/// (`modp->curr.num_breakpoints > 0 || modp->curr.num_traced_exports > 0`).
pub(crate) fn module_has_breakpoints(module: &str) -> bool {
    let (_, locals, exports) = module_breakpoint_infos(module);
    !locals.is_empty() || !exports.is_empty()
}

/// Port of erts/emulator/beam/beam_bp.c:2300-2308 (clear_all_sessions_function_break),
/// OTP-29.1.1.
fn clear_all_sessions_function_break(ci: usize) {
    for g in raw::chain(ci) {
        clear_function_break_session(g, BPF_ALL);
    }
}

/// Port of erts/emulator/beam/beam_bp.c:2145-2295 (set_function_break), OTP-29.1.1, for the
/// staging copy of one session's breakpoint of one function.
fn set_function_break(
    ci: usize,
    instance: Option<&crate::module::ModuleInstance>,
    session: &ErtsTraceSession,
    match_spec: Option<&Arc<MatchSpec>>,
    break_flags: u32,
    count_op: BreakOp,
    tracer: Option<&crate::trace::ErtsTracer>,
) {
    let ix = erts_staging_bp_ix();
    let session = SessionPointer::from_ref(session);
    let g = match raw::staging_session(ci, session) {
        Some(g) => g,
        None => {
            if matches!(count_op, BreakOp::Restart | BreakOp::Pause) {
                // Do not insert a new breakpoint.
                return;
            }
            // The first `GenericBp` of a function: its code (`instr_word[2]` of an export's
            // trampoline is stored when the trampoline is installed).
            raw::insert_session(
                ci,
                instance,
                session,
                ci + std::mem::size_of::<arinsal_term::ErtsCodeInfo>(),
            )
        }
    };
    g.with_data_mut(ix, |bp| {
        let common = break_flags & bp.flags;
        // Only one kind of breakpoint is set per call, so the chain mirrors erts' else-if.
        if common & (BPF_LOCAL_TRACE | BPF_GLOBAL_TRACE) != 0 {
            // The old match specification is replaced below.
        } else if common & BPF_META_TRACE != 0 {
            // The old match specification and tracer are replaced below.
        } else if common & BPF_COUNT != 0 {
            if count_op == BreakOp::Pause {
                bp.flags &= !BPF_COUNT_ACTIVE;
            } else {
                bp.flags |= BPF_COUNT_ACTIVE;
                if let Some(count) = &bp.count {
                    count.store(0, Ordering::Relaxed);
                }
            }
            return;
        } else if common & BPF_TIME_TRACE != 0 {
            if count_op == BreakOp::Pause {
                bp.flags &= !BPF_TIME_TRACE_ACTIVE;
            } else {
                bp.flags |= BPF_TIME_TRACE_ACTIVE;
                if bp.time.is_some() {
                    // Port of bp_hash_reset: a restart installs fresh per-scheduler hashes.
                    bp.time = Some(Arc::new(TimemTrace::default()));
                }
            }
            return;
        } else if common & BPF_MEM_TRACE != 0 {
            if count_op == BreakOp::Pause {
                bp.flags &= !BPF_MEM_TRACE_ACTIVE;
            } else {
                bp.flags |= BPF_MEM_TRACE_ACTIVE;
                if bp.memory.is_some() {
                    bp.memory = Some(Arc::new(TimemTrace::default()));
                }
            }
            return;
        }
        if break_flags & (BPF_LOCAL_TRACE | BPF_GLOBAL_TRACE) != 0 {
            bp.local_ms = match_spec.cloned();
        } else if break_flags & BPF_META_TRACE != 0 {
            bp.meta_ms = match_spec.cloned();
            bp.meta_tracer = Some(new_meta_tracer(tracer.cloned().unwrap_or_default()));
        } else if break_flags & BPF_COUNT != 0 {
            bp.count = Some(Arc::new(AtomicU64::new(0)));
        } else if break_flags & BPF_TIME_TRACE != 0 {
            bp.time = Some(Arc::new(TimemTrace::default()));
        } else if break_flags & BPF_MEM_TRACE != 0 {
            bp.memory = Some(Arc::new(TimemTrace::default()));
        }
        bp.flags |= break_flags;
    });
}

/// Port of erts/emulator/beam/beam_bp.c:2310-2332 (clear_function_break), OTP-29.1.1.
fn clear_function_break(ci: usize, session: &ErtsTraceSession, break_flags: u32) {
    if let Some(g) = raw::staging_session(ci, SessionPointer::from_ref(session)) {
        clear_function_break_session(g, break_flags);
    }
}

/// Port of erts/emulator/beam/beam_bp.c:2332-2362 (clear_function_break_session), OTP-29.1.1.
fn clear_function_break_session(g: &raw::GenericBp, break_flags: u32) {
    g.with_data_mut(erts_staging_bp_ix(), |bp| {
        let common = bp.flags & break_flags;
        if common == 0 {
            return;
        }
        bp.flags &= !break_flags;
        if common & (BPF_LOCAL_TRACE | BPF_GLOBAL_TRACE) != 0 {
            bp.local_ms = None;
        }
        if common & BPF_META_TRACE != 0 {
            bp.meta_ms = None;
            bp.meta_tracer = None;
        }
        if common & BPF_COUNT != 0 {
            bp.count = None;
        }
        if common & BPF_TIME_TRACE != 0 {
            bp.time = None;
        }
        if common & BPF_MEM_TRACE != 0 {
            bp.memory = None;
        }
    });
}

/// Make the staged breakpoint data active by advancing the node's breakpoint index.
// Port of erts/emulator/beam/beam_bp.c (erts_commit_staged_bp), OTP-29.1.1.
pub(crate) fn erts_commit_staged_bp() {
    ERTS_ACTIVE_BP_INDEX.store(erts_staging_bp_ix() as u32, Ordering::Release);
}

/// Copy the active data to the staging slot, unlinking disabled breakpoints.
// Port of erts/emulator/beam/beam_bp.c (erts_consolidate_all_bp_data), OTP-29.1.1.
pub(crate) fn erts_consolidate_all_bp_data(functions: &[BpFunction], exports: &[BpFunction]) {
    for ci in exports.iter().map(|m| m.code_info) {
        crate::export::clean_export_entry(crate::natives::raw::export_of_info(ci));
    }
    for function in functions {
        raw::consolidate(function.code_info, Some(function.local_instance()));
    }
    for ci in exports.iter().map(|m| m.code_info) {
        raw::consolidate(ci, None);
        let export = crate::natives::raw::export_of_info(ci);
        export.set_bif_traced(erts_export_is_bif_traced(export));
    }
}

pub(crate) use raw::erts_free_breakpoints;

/// Clear the staging slots of the session's matched exports and local functions.
// Port of erts/emulator/beam/erl_bif_trace.c:2740 (prepare_clear_all_trace_pattern), OTP-29.1.1.
pub(crate) fn stage_clear_session(
    session: &ErtsTraceSession,
    exports: &[BpFunction],
    functions: &[BpFunction],
) {
    for ci in exports.iter().map(|m| m.code_info) {
        clear_function_break(ci, session, BPF_GLOBAL_TRACE);
    }
    for ci in functions.iter().map(|m| m.code_info) {
        clear_function_break(ci, session, BPF_ALL);
    }
}

// Port of erts/emulator/beam/beam_bp.c:321-330 (erts_export_is_bif_traced), OTP-29.1.1.
fn erts_export_is_bif_traced(export: &arinsal_term::ExportEntry) -> bool {
    if export.bif_number() < 0 {
        return false;
    }
    let ci = std::ptr::from_ref(&export.info) as usize;
    if raw::head(ci).is_some() {
        return true;
    }
    erts_find_local_func(&export.info.mfa)
        .and_then(raw::head)
        .is_some()
}

/// Install the breakpoint instruction and link the staged session for each local function.
// Port of erts/emulator/beam/beam_bp.c (erts_install_breakpoints), OTP-29.1.1.
pub(crate) fn erts_install_breakpoints(functions: &[BpFunction]) {
    for function in functions {
        if raw::head(function.code_info).is_none() {
            continue;
        }
        let instance = function.local_instance();
        crate::beamasm_integration::patch_native_breakpoints(
            instance.code().native(),
            &[(function.code_info, true)],
        );
        raw::install_additional_session(function.code_info, Some(instance), None);
    }
}

/// Remove the breakpoint instruction wherever every active session has disabled it.
// Port of erts/emulator/beam/beam_bp.c (erts_uninstall_breakpoints), OTP-29.1.1.
pub(crate) fn erts_uninstall_breakpoints(functions: &[BpFunction]) {
    for function in functions {
        if sum_all_session_flags(function.code_info) == 0 {
            let code = function.local_instance().code();
            crate::beamasm_integration::patch_native_breakpoints(
                code.native(),
                &[(function.code_info, false)],
            );
        }
    }
}

/// Activate each export trampoline and link its staged breakpoint session.
// Port of erts/emulator/beam/erl_bif_trace.c:2942 (install_exp_breakpoints), OTP-29.1.1.
pub(crate) fn install_exp_breakpoints(exports: &[BpFunction]) {
    for function in exports {
        let export = crate::natives::raw::export_of_info(function.code_info);
        crate::export::install_exp_breakpoint(export);
        raw::install_additional_session(
            function.code_info,
            None,
            Some(export.trampoline_address()),
        );
    }
}

/// Restore the dispatch address wherever every active session disabled export tracing.
// Port of erts/emulator/beam/erl_bif_trace.c:2961 (uninstall_exp_breakpoints), OTP-29.1.1.
pub(crate) fn uninstall_exp_breakpoints(exports: &[BpFunction]) {
    for function in exports {
        crate::export::uninstall_exp_breakpoint(
            crate::natives::raw::export_of_info(function.code_info),
            sum_all_session_flags(function.code_info) != 0,
        );
    }
}

/// Stage the breakpoints of one session in the matched functions; nothing is active until
/// `commit_staged`.
#[allow(clippy::too_many_arguments)] // The arguments of erts_set_trace_pattern.
pub(crate) fn stage_trace_pattern(
    session: &ErtsTraceSession,
    functions: &[BpFunction],
    exports: &[BpFunction],
    match_spec: Option<&Arc<MatchSpec>>,
    meta_match_spec: Option<&Arc<MatchSpec>>,
    on: BreakOp,
    flags: TracePatternFlags,
    meta_tracer: &crate::trace::ErtsTracer,
) {
    // First the code breakpoints ("local" tracing), each in the staging slot of the matched
    // function's own chain.
    for function in functions {
        let ci = function.code_info;
        let set = |break_flags, match_spec, count_op, tracer| {
            set_function_break(
                ci,
                Some(function.local_instance()),
                session,
                match_spec,
                break_flags,
                count_op,
                tracer,
            );
        };
        let clear = |break_flags| clear_function_break(ci, session, break_flags);
        if on != BreakOp::Nop {
            if !flags.breakpoint {
                clear(BPF_ALL);
            } else {
                if flags.local {
                    set(BPF_LOCAL_TRACE, match_spec, BreakOp::Nop, None);
                }
                if flags.meta {
                    set(
                        BPF_META_TRACE,
                        meta_match_spec,
                        BreakOp::Nop,
                        Some(meta_tracer),
                    );
                }
                if flags.call_count {
                    set(BPF_COUNT | BPF_COUNT_ACTIVE, None, on, None);
                }
                if flags.call_time {
                    set(BPF_TIME_TRACE | BPF_TIME_TRACE_ACTIVE, None, on, None);
                }
                if flags.call_memory {
                    set(BPF_MEM_TRACE | BPF_MEM_TRACE_ACTIVE, None, on, None);
                }
            }
        } else {
            if flags.local {
                clear(BPF_LOCAL_TRACE);
            }
            if flags.meta {
                clear(BPF_META_TRACE);
            }
            if flags.call_count {
                clear(BPF_COUNT | BPF_COUNT_ACTIVE);
            }
            if flags.call_time {
                clear(BPF_TIME_TRACE | BPF_TIME_TRACE_ACTIVE);
            }
            if flags.call_memory {
                clear(BPF_MEM_TRACE | BPF_MEM_TRACE_ACTIVE);
            }
        }
    }
    // Then the export entries, once the code breakpoints are set and `Export.is_bif_traced`
    // can be updated.
    for function in exports {
        let ci = function.code_info;
        let export = crate::natives::raw::export_of_info(ci);
        if on != BreakOp::Nop && !flags.breakpoint {
            crate::export::set_export_trace_breakpoint(export);
            set_function_break(
                ci,
                None,
                session,
                match_spec,
                BPF_GLOBAL_TRACE,
                BreakOp::Nop,
                None,
            );
        } else if on == BreakOp::Nop && flags.breakpoint {
            // Turning off breakpoint tracing leaves global tracing alone.
        } else {
            // Turn off global tracing, explicitly or before turning on breakpoint tracing.
            clear_function_break(ci, session, BPF_GLOBAL_TRACE);
        }
        export.set_bif_traced(erts_export_is_bif_traced(export));
    }
}

/// Add or remove `ERTS_BPF_DEBUG` in each matched function's staging breakpoint data.
// Port of erts/emulator/beam/beam_bp.c:780-781, 824-827 (erts_set_debug_break / clear_break),
// OTP-29.1.1.
pub(crate) fn stage_debug_breakpoints(functions: &[BpFunction], enabled: bool) {
    let session = crate::natives::erl_bif_trace::erts_trace_session_0();
    for function in functions {
        if enabled {
            set_function_break(
                function.code_info,
                Some(function.local_instance()),
                session,
                None,
                BPF_DEBUG,
                BreakOp::Nop,
                None,
            );
        } else {
            clear_function_break(function.code_info, session, BPF_DEBUG);
        }
    }
}

/// `BeamInstr erts_generic_breakpoint(Process *c_p, ErtsCodeInfo *info, Eterm *reg)`, called
/// by the breakpoint fragments of both targets with the code info of the traced function or
/// of its export entry: `op_i_debug_breakpoint` when a debug breakpoint takes the call, else
/// `gen_bp->orig_instr` (for an export entry the code the global breakpoint continues to,
/// `trampoline.breakpoint.address`).
// Port of erts/emulator/beam/beam_bp.c:994-1014 (erts_generic_breakpoint), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_generic_breakpoint(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    info: *mut arinsal_term::ErtsCodeInfo,
    reg: *mut u64,
) -> usize {
    let ci = info as usize;
    let p = &mut crate::CP::bif_p(c_p);
    // Sensitive processes skip all session and debugger breakpoints.
    if crate::trace::c_p_trace_flags(p.process()) & crate::trace::F_SENSITIVE == 0 {
        let mfa = &crate::natives::raw::code_info(ci).mfa;
        let registers = crate::proc_create::raw::registers_at(reg);
        let arity = mfa.arity.min(registers.x_reg_array.len());
        let reg = &mut registers.x_reg_array[..arity];
        let mut bp_flags = 0;
        for g in raw::chain(ci) {
            match crate::trace::do_session_breakpoint(p, ci, mfa, reg, g) {
                Ok(flags) => bp_flags |= flags,
                Err(_) => {
                    p.heap_mut().abi.exc.freason = arinsal_beamasm::exc::EXC_SYSTEM_LIMIT;
                    bp_flags = 0;
                    break;
                }
            }
        }
        if bp_flags & BPF_DEBUG != 0 {
            return arinsal_term::OP_I_DEBUG_BREAKPOINT;
        }
    }
    raw::head(ci)
        .expect("a breakpoint fragment is entered only for a function with a GenericBp")
        .orig_instr()
}

/// What `trace_info` reports about one function of one session.
pub(crate) struct FunctionInfo {
    /// Breakpoint flags of the session restricted to the ones the key asks for.
    pub(crate) got: u32,
    pub(crate) local_ms: Option<OwnedTerm>,
    pub(crate) meta_ms: Option<OwnedTerm>,
    pub(crate) meta: crate::trace::ErtsTracer,
    pub(crate) count: u64,
    /// `(pid, count, nanoseconds)` per process, when call_time is set.
    pub(crate) time: Option<Vec<(Pid, i64, i64)>>,
    /// `(pid, count, words)` per process, when call_memory is set.
    pub(crate) memory: Option<Vec<(Pid, i64, i64)>>,
    /// An active call_time or call_memory counter was asked for: erts traps the caller until
    /// the schedulers have stopped touching the counters.
    pub(crate) counters_active: bool,
}

/// `want` bits of `function_info`.
pub(crate) const WANT_TRACE: u32 = BPF_LOCAL_TRACE | BPF_GLOBAL_TRACE;
pub(crate) const WANT_META: u32 = BPF_META_TRACE;
pub(crate) const WANT_COUNT: u32 = BPF_COUNT;
pub(crate) const WANT_TIME: u32 = BPF_TIME_TRACE;
pub(crate) const WANT_MEMORY: u32 = BPF_MEM_TRACE;
pub(crate) const GOT_GLOBAL: u32 = BPF_GLOBAL_TRACE;
pub(crate) const GOT_LOCAL: u32 = BPF_LOCAL_TRACE;
pub(crate) const GOT_META: u32 = BPF_META_TRACE;
pub(crate) const GOT_COUNT: u32 = BPF_COUNT;
pub(crate) const GOT_TIME: u32 = BPF_TIME_TRACE;
pub(crate) const GOT_MEMORY: u32 = BPF_MEM_TRACE;

pub(crate) type TimemSnapshot = Vec<(Pid, i64, i64)>;
type TimemInfoSnapshot = (Option<TimemSnapshot>, Option<TimemSnapshot>);

/// Install empty staging hashes before the first active-counter trace-info barrier.
// Port of erts/emulator/beam/beam_bp.c (erts_prepare_timem_trace_info), OTP-29.1.1.
pub(crate) fn prepare_timem_info(session: &ErtsTraceSession, ci: usize, want: u32) {
    let Some(g) = raw::staging_session(ci, SessionPointer::from_ref(session)) else {
        return;
    };
    g.with_data_mut(erts_staging_bp_ix(), |data| {
        if want & WANT_TIME != 0 && data.flags & BPF_TIME_TRACE_ACTIVE != 0 {
            data.time = Some(Arc::new(TimemTrace::default()));
        }
        if want & WANT_MEMORY != 0 && data.flags & BPF_MEM_TRACE_ACTIVE != 0 {
            data.memory = Some(Arc::new(TimemTrace::default()));
        }
    });
}

/// Collect the breakpoint's old counters after the active-slot barrier.
// Port of erts/emulator/beam/beam_bp.c (erts_timem_info_collect), OTP-29.1.1.
pub(crate) fn collect_timem_info(session: &ErtsTraceSession, ci: usize) -> TimemInfoSnapshot {
    let staging = erts_staging_bp_ix();
    let Some(g) = raw::staging_session(ci, SessionPointer::from_ref(session)) else {
        return (None, None);
    };
    let data = g.data(staging);
    let time = (data.flags & BPF_TIME_TRACE_ACTIVE != 0)
        .then(|| data.time.as_ref().map(|bdt| bdt.snapshot()))
        .flatten();
    let memory = (data.flags & BPF_MEM_TRACE_ACTIVE != 0)
        .then(|| data.memory.as_ref().map(|bdt| bdt.snapshot()))
        .flatten();
    (time, memory)
}

/// Move the counts of the temporary hashes into the active dirty hash and make both halves of
/// the breakpoint use the active hashes again. The `trace:info` result does not include them.
// Port of erts/emulator/beam/beam_bp.c (erts_timem_info_consolidate), OTP-29.1.1.
pub(crate) fn consolidate_timem_info(session: &ErtsTraceSession, ci: usize) {
    let (active, staging) = (erts_active_bp_ix(), erts_staging_bp_ix());
    let Some(g) = raw::staging_session(ci, SessionPointer::from_ref(session)) else {
        return;
    };
    let active_data = g.data(active);
    let dirty = raw::acquire_dirty_bp_ix();
    g.with_data_mut(staging, |data| {
        let consolidate = |temporary: &mut Option<Arc<TimemTrace>>,
                           real: &Option<Arc<TimemTrace>>| {
            if let (Some(temporary), Some(real)) = (temporary.as_mut(), real)
                && !Arc::ptr_eq(temporary, real)
            {
                temporary
                    .threads
                    .for_each_item(|item| real.accum(&dirty, item));
                *temporary = Arc::clone(real);
            }
        };
        if active_data.flags & BPF_TIME_TRACE_ACTIVE != 0 {
            consolidate(&mut data.time, &active_data.time);
        }
        if active_data.flags & BPF_MEM_TRACE_ACTIVE != 0 {
            consolidate(&mut data.memory, &active_data.memory);
        }
    });
}

// Port of erts/emulator/beam/erl_bif_trace.c:1793-1850 (function_is_traced) and
// erts/emulator/beam/beam_bp.c:1418-1486 (erts_is_trace_break, erts_is_mtrace_break,
// erts_is_count_break, erts_is_time_break, erts_is_memory_break), OTP-29.1.1.
pub(crate) fn function_info(
    session: &ErtsTraceSession,
    local_ci: Option<usize>,
    export_ci: Option<usize>,
    want: u32,
) -> FunctionInfo {
    let ix = erts_active_bp_ix();
    let session = SessionPointer::from_ref(session);
    let data_of = |ci: Option<usize>| {
        ci.and_then(|ci| {
            raw::chain(ci)
                .find(|g| g.session == session)
                .map(|g| g.data(ix).clone())
        })
        .unwrap_or_default()
    };
    // The code's breakpoint data, with the global call trace of the export entry on top.
    let mut bp = data_of(local_ci);
    let global = data_of(export_ci);
    if global.flags & BPF_GLOBAL_TRACE != 0 {
        bp.flags |= global.flags;
        bp.local_ms = global.local_ms;
    }
    let mut got = bp.flags & want;
    if got & BPF_GLOBAL_TRACE != 0 {
        got = BPF_GLOBAL_TRACE;
    }
    let source = |spec: &Option<Arc<MatchSpec>>| spec.as_deref().map(|spec| spec.source.clone());
    let time = (got & BPF_TIME_TRACE != 0 && bp.flags & BPF_TIME_TRACE_ACTIVE == 0)
        .then(|| bp.time.as_ref().map(|bdt| bdt.snapshot()))
        .flatten();
    let memory = (got & BPF_MEM_TRACE != 0 && bp.flags & BPF_MEM_TRACE_ACTIVE == 0)
        .then(|| bp.memory.as_ref().map(|bdt| bdt.snapshot()))
        .flatten();
    FunctionInfo {
        got,
        counters_active: bp.flags
            & ((BPF_TIME_TRACE_ACTIVE | BPF_MEM_TRACE_ACTIVE)
                & ((want & BPF_TIME_TRACE) << 1 | (want & BPF_MEM_TRACE) << 1))
            != 0,
        local_ms: source(&bp.local_ms),
        meta_ms: source(&bp.meta_ms),
        meta: bp
            .meta_tracer
            .as_ref()
            .map(|meta| crate::trace::ErtsTracer::new(meta.tracer()))
            .unwrap_or_default(),
        count: bp
            .count
            .as_ref()
            .map_or(0, |count| count.load(Ordering::Relaxed)),
        time,
        memory,
    }
}

/// Trace sessions with an active pattern on the specified function.
// Port of erts/emulator/beam/erl_bif_trace.c:2427-2468 (trace_info_sessions), OTP-29.1.1.
pub(crate) fn sessions_for_function(local_ci: usize, export_ci: Option<usize>) -> Vec<u64> {
    let ix = erts_active_bp_ix();
    let mut sessions = export_ci
        .into_iter()
        .chain([local_ci])
        .flat_map(|ci| {
            raw::chain(ci)
                .filter(|g| g.data(ix).flags != 0)
                .map(|g| g.session.key())
        })
        .collect::<Vec<_>>();
    sessions.sort_unstable();
    sessions.dedup();
    sessions
}

// Port of erts/emulator/beam/beam_bp.c (erts_sum_all_session_flags), OTP-29.1.1.
fn sum_all_session_flags(code_info: usize) -> u32 {
    let ix = erts_active_bp_ix();
    raw::chain(code_info).fold(0, |flags, bp| flags | bp.data(ix).flags)
}

/// Session state of `trace_pattern(on_load, ...)`: the pattern applied to every module when it
/// is loaded.
// Port of erts/emulator/beam/erl_bif_trace.c:2523-2603 (change_on_load_trace_pattern) and
// erts/emulator/beam/erl_trace.h (ErtsTraceSession on_load_* fields), OTP-29.1.1.
pub(crate) struct OnLoadPattern {
    pub is_on: bool,
    pub flags: TracePatternFlags,
    pub match_spec: Option<Arc<MatchSpec>>,
    pub meta_match_spec: Option<Arc<MatchSpec>>,
    pub meta_tracer: crate::trace::ErtsTracer,
}

impl OnLoadPattern {
    /// The fields of a session without an `on_load` pattern.
    pub(crate) const fn off() -> Self {
        Self {
            is_on: false,
            flags: TracePatternFlags::off(),
            match_spec: None,
            meta_match_spec: None,
            meta_tracer: crate::trace::ErtsTracer::nil(),
        }
    }
}

/// Apply `trace_pattern(on_load, ...)` to a session.
pub(crate) fn change_on_load(
    session: &crate::trace::raw::SessionRef,
    on: BreakOp,
    mut flags: TracePatternFlags,
    match_spec: Option<Arc<MatchSpec>>,
    meta_tracer: &crate::trace::ErtsTracer,
) {
    session.get().on_load.with_mut(|s| {
        if flags.local || !flags.breakpoint {
            s.match_spec = match_spec.clone();
        }
        if flags.meta {
            s.meta_match_spec = match_spec;
            s.meta_tracer = meta_tracer.clone();
        } else if !flags.breakpoint {
            s.meta_match_spec = None;
            s.meta_tracer = crate::trace::ErtsTracer::nil();
        }
        let on_set = on == BreakOp::Set;
        let on_any = on != BreakOp::Nop;
        if s.flags.breakpoint && flags.breakpoint {
            // Breakpoint trace -> breakpoint trace.
            if on_any {
                s.flags.local |= flags.local;
                s.flags.meta |= flags.meta;
                s.flags.call_count |= on_set && flags.call_count;
                s.flags.call_time |= on_set && flags.call_time;
                s.flags.call_memory |= on_set && flags.call_memory;
            } else {
                s.flags.local &= !flags.local;
                s.flags.meta &= !flags.meta;
                s.flags.call_count &= !flags.call_count;
                s.flags.call_time &= !flags.call_time;
                s.flags.call_memory &= !flags.call_memory;
                s.flags.breakpoint = s.flags.local
                    | s.flags.meta
                    | s.flags.call_count
                    | s.flags.call_time
                    | s.flags.call_memory;
                if !s.flags.breakpoint {
                    s.is_on = on_any;
                }
            }
        } else if !s.flags.breakpoint && !flags.breakpoint {
            // Global call trace -> global call trace.
            s.is_on = on_any;
        } else if s.flags.breakpoint && !flags.breakpoint {
            // Breakpoint trace -> global call trace.
            if on_any {
                s.flags = flags;
                s.is_on = on_any;
            }
        } else if on_any {
            // Global call trace -> breakpoint trace.
            if !on_set {
                flags.call_count = false;
                flags.call_time = false;
                flags.call_memory = false;
            }
            flags.breakpoint =
                flags.local | flags.meta | flags.call_count | flags.call_time | flags.call_memory;
            s.flags = flags;
            s.is_on = flags.breakpoint;
        }
    });
}

static DEBUGGER_SUPPORT: AtomicBool = AtomicBool::new(false);
static LINE_BREAKPOINT_INSTRUMENTATION: AtomicBool = AtomicBool::new(true);

/// Apply the emulator's initial `+D` and `+Dibpl` flags before loading OTP code.
pub(crate) fn configure_debugger(supported: bool, line_breakpoints: bool) {
    DEBUGGER_SUPPORT.store(supported, Ordering::Release);
    LINE_BREAKPOINT_INSTRUMENTATION.store(line_breakpoints, Ordering::Release);
}

pub(crate) fn debugger_supported() -> bool {
    DEBUGGER_SUPPORT.load(Ordering::Acquire)
}

/// Enable debugger BIFs after the emulator's internal debugger flag is set.
///
/// Port of erts/emulator/beam/erl_bif_info.c:5470-5475, OTP-29.1.1.
pub(crate) fn enable_debugger_support() {
    DEBUGGER_SUPPORT.store(true, Ordering::Release);
}

pub(crate) fn line_breakpoints_instrumented() -> bool {
    debugger_supported() && LINE_BREAKPOINT_INSTRUMENTATION.load(Ordering::Acquire)
}

pub(crate) fn set_line_breakpoint_instrumentation(enabled: bool) {
    LINE_BREAKPOINT_INSTRUMENTATION.store(enabled, Ordering::Release);
}

/// Per-process call time or call memory state of one session; the nodes of a process hang off
/// `ERTS_PSD_CALL_TIME_BP` and `ERTS_PSD_CALL_MEMORY_BP`.
// Port of erts/emulator/beam/beam_bp.h (process_breakpoint_trace_t), OTP-29.1.1. `ci` is the
// `ErtsCodeInfo` of the function that currently accumulates.
pub(crate) struct ProcessBreakpointTrace {
    next: Option<Box<ProcessBreakpointTrace>>,
    session: SessionPointer,
    ci: Option<usize>,
    accumulator: i64,
    /// Adjustment for GC and messages on the heap (call_memory only).
    allocated: i64,
}

type Psd = std::sync::atomic::AtomicPtr<crate::proc_create::raw::ErtsPSD>;

/// `for (pbt = ERTS_PROC_GET_CALL_*(p); pbt; pbt = pbt->next)
///      if (pbt->session == session) break;`
#[inline(always)]
fn find_pbt(
    psd: &mut Psd,
    psd_ix: usize,
    session: SessionPointer,
) -> Option<&mut ProcessBreakpointTrace> {
    let mut pbt = crate::proc_create::raw::erts_psd_get_mut::<ProcessBreakpointTrace>(psd, psd_ix)?;
    loop {
        if pbt.session == session {
            return Some(pbt);
        }
        pbt = pbt.next.as_deref_mut()?;
    }
}

// Port of erts/emulator/beam/beam_bp.c (get_mtime), OTP-29.1.1.
#[inline(always)]
pub(crate) fn get_mtime() -> i64 {
    arinsal_erts_process::erl_time_sup::erts_get_monotonic_time_opt(None)
}

// Port of erts/emulator/beam/beam_bp.c (get_time_break, get_memory_break, check_break),
// OTP-29.1.1.
fn get_timem_break(
    session: SessionPointer,
    ci: usize,
    psd_ix: usize,
) -> Option<&'static TimemTrace> {
    let g = raw::chain(ci).find(|g| g.session == session)?;
    let bp = g.data(erts_active_bp_ix());
    if psd_ix == crate::proc_create::raw::ERTS_PSD_CALL_TIME_BP {
        (bp.flags & BPF_TIME_TRACE != 0).then_some(bp.time.as_deref())?
    } else {
        (bp.flags & BPF_MEM_TRACE != 0).then_some(bp.memory.as_deref())?
    }
}

/// Account a call of `info` and the time or memory used since the previous call; returns the
/// function the process was accounted to before. `accum` is given `pbt->allocated`, or `None`
/// on the first call of the process for the session.
// Port of erts/emulator/beam/beam_bp.c (erts_trace_call_acc and, for the `pbt` it takes, its
// call sites in do_session_breakpoint), OTP-29.1.1.
pub(crate) fn erts_trace_call_acc(
    p: &mut crate::CP<'_>,
    session: SessionPointer,
    info: usize,
    accum: impl FnOnce(Option<i64>) -> i64,
    psd_ix: usize,
    bdt: &TimemTrace,
) -> Option<usize> {
    let pid = p.heap().abi.self_pid;
    let six = raw::acquire_bp_sched_ix();
    let count = TimemBucket {
        pid,
        count: 1,
        accumulator: 0,
    };
    if let Some(pbt) = find_pbt(p.psd_mut(), psd_ix, session) {
        let accum = accum(Some(pbt.allocated));
        if let Some(prev) = pbt.ci {
            // Add time/allocation to the previous code; none if its breakpoint was removed.
            if let Some(pbdt) = get_timem_break(session, prev, psd_ix) {
                pbdt.accum(
                    &six,
                    TimemBucket {
                        pid,
                        count: 0,
                        accumulator: accum - pbt.accumulator,
                    },
                );
            }
        }
        bdt.accum(&six, count);
        let prev_info = pbt.ci.replace(info);
        pbt.accumulator = accum;
        prev_info
    } else {
        // First call of the process to an instrumented function.
        let accum = accum(None);
        let next = crate::proc_create::raw::erts_psd_set::<ProcessBreakpointTrace>(
            p.psd_mut(),
            psd_ix,
            None,
        );
        let pbt = Box::new(ProcessBreakpointTrace {
            next,
            session,
            ci: Some(info),
            accumulator: accum,
            allocated: 0,
        });
        crate::proc_create::raw::erts_psd_set(p.psd_mut(), psd_ix, Some(pbt));
        bdt.accum(&six, count);
        None
    }
}

/// `call_trace_add` and the update of `pbt` in `erts_call_trace_return`.
// Port of erts/emulator/beam/beam_bp.c (call_trace_add, erts_call_trace_return), OTP-29.1.1.
#[inline(always)]
fn call_trace_add(
    pid: u64,
    pbt: &mut ProcessBreakpointTrace,
    six: &raw::BpSchedIx<'_>,
    accum: i64,
    prev_info: Option<usize>,
    psd_ix: usize,
) {
    // The trace_pattern might have been removed.
    if let Some(pbdt) = pbt
        .ci
        .and_then(|ci| get_timem_break(pbt.session, ci, psd_ix))
    {
        pbdt.accum(
            six,
            TimemBucket {
                pid,
                count: 0,
                accumulator: accum - pbt.accumulator,
            },
        );
    }
    pbt.ci = prev_info;
    pbt.accumulator = accum;
}

/// The frame of a traced call returns: account the time or memory to the function entered
/// from. `session` is the one of the tracee's ref for the frame's weak id.
// Port of erts/emulator/beam/beam_bp.c (erts_call_trace_return, after the ref lookup),
// OTP-29.1.1.
pub(crate) fn call_trace_return(
    p: &mut crate::CP<'_>,
    session: SessionPointer,
    bp_flags: u32,
    prev_info: Option<usize>,
) {
    use crate::proc_create::raw::{ERTS_PSD_CALL_MEMORY_BP, ERTS_PSD_CALL_TIME_BP};
    let pid = p.heap().abi.self_pid;
    let six = raw::acquire_bp_sched_ix();
    if bp_flags & BPF_TIME_TRACE_ACTIVE != 0
        && let Some(pbt) = find_pbt(p.psd_mut(), ERTS_PSD_CALL_TIME_BP, session)
    {
        let time = get_mtime();
        call_trace_add(pid, pbt, &six, time, prev_info, ERTS_PSD_CALL_TIME_BP);
    }
    if bp_flags & BPF_MEM_TRACE_ACTIVE != 0 {
        let words = p.process().allocated_words(0);
        if let Some(pbt) = find_pbt(p.psd_mut(), ERTS_PSD_CALL_MEMORY_BP, session) {
            let allocated = words + pbt.allocated;
            call_trace_add(
                pid,
                pbt,
                &six,
                allocated,
                prev_info,
                ERTS_PSD_CALL_MEMORY_BP,
            );
        }
    }
}

/// A process is scheduled in or out: restart or close the running time slice of its call_time
/// accounting.
// Port of erts/emulator/beam/beam_bp.c (erts_schedule_time_break), OTP-29.1.1.
pub(crate) fn schedule_time_break(psd: &mut Psd, pid: Pid, out: bool) {
    let psd_ix = crate::proc_create::raw::ERTS_PSD_CALL_TIME_BP;
    let Some(head) =
        crate::proc_create::raw::erts_psd_get_mut::<ProcessBreakpointTrace>(psd, psd_ix)
    else {
        return;
    };
    let six = raw::acquire_bp_sched_ix();
    let mut pbt = Some(head);
    if out {
        // When a process is scheduled out, add its delta to the previous breakpoint.
        let pid = Term::from(pid).word();
        while let Some(entry) = pbt {
            if let Some(ci) = entry.ci
                && let Some(pbdt) = get_timem_break(entry.session, ci, psd_ix)
            {
                pbdt.accum(
                    &six,
                    TimemBucket {
                        pid,
                        count: 0,
                        accumulator: get_mtime() - entry.accumulator,
                    },
                );
            }
            pbt = entry.next.as_deref_mut();
        }
    } else {
        // When a process is scheduled in, remove the previous timestamp.
        let time = get_mtime();
        while let Some(entry) = pbt {
            entry.accumulator = time;
            pbt = entry.next.as_deref_mut();
        }
    }
}

/// `erts_adjust_message_break(p, message)`: a received message whose term is on the heap
/// already counts its size toward each call_memory session of the process.
// Port of erts/emulator/beam/beam_bp.h (erts_adjust_message_break), OTP-29.1.1.
#[inline]
pub(crate) fn erts_adjust_message_break(p: &mut crate::CP<'_>, message: arinsal_term::Term) {
    if crate::proc_create::raw::erts_psd_get::<ProcessBreakpointTrace>(
        p.process().psd(),
        crate::proc_create::raw::ERTS_PSD_CALL_MEMORY_BP,
    )
    .is_some()
    {
        adjust_memory_break(p.psd_mut(), arinsal_term::size_object(message) as i64);
    }
}

/// Adjust the memory accounting of a process (heap words freed by GC or received).
// Port of erts/emulator/beam/beam_bp.h (erts_adjust_memory_break), OTP-29.1.1.
pub(crate) fn adjust_memory_break(psd: &mut Psd, adjustment: i64) {
    let mut pbt = crate::proc_create::raw::erts_psd_get_mut::<ProcessBreakpointTrace>(
        psd,
        crate::proc_create::raw::ERTS_PSD_CALL_MEMORY_BP,
    );
    while let Some(entry) = pbt {
        entry.allocated += adjustment;
        pbt = entry.next.as_deref_mut();
    }
}
