//! Function call trace breakpoints and call counters.
//!
//! Port of per-function breakpoint and debugger state from erts/emulator/beam/beam_bp.c,
//! beam_debug.c, and erl_debugger.c, OTP-29.1.1.

use crate::Process;
use arinsal_etf::OwnedTerm;
use arinsal_sched::Pid;
use arinsal_term::{ErtsCodeMfa, Term};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

mod raw;

// Port of erts/emulator/beam/beam_bp.c:55-66 (ERTS_BPF_*), OTP-29.1.1.
const BPF_LOCAL_TRACE: u32 = 0x01;
const BPF_META_TRACE: u32 = 0x02;
const BPF_COUNT: u32 = 0x04;
const BPF_COUNT_ACTIVE: u32 = 0x08;
const BPF_DEBUG: u32 = 0x10;
const BPF_TIME_TRACE: u32 = 0x20;
pub(crate) const BPF_TIME_TRACE_ACTIVE: u32 = 0x40;
const BPF_GLOBAL_TRACE: u32 = 0x80;
const BPF_MEM_TRACE: u32 = 0x100;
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
    /// The spec calls `{process_dump}`; erts captures the dump only then.
    pub(crate) uses_process_dump: bool,
    /// The spec calls `{caller}` or `{caller_line}`.
    pub(crate) uses_caller: bool,
    /// The spec calls `{current_stacktrace}`.
    pub(crate) uses_current_stacktrace: bool,
    pub(crate) program: arinsal_ets::match_spec::MatchProgram,
}

impl MatchSpec {
    pub(crate) fn new(source: OwnedTerm, program: arinsal_ets::match_spec::MatchProgram) -> Self {
        fn uses(term: &OwnedTerm, name: &str) -> bool {
            match term {
                OwnedTerm::Tuple(fields) => {
                    matches!(fields.first(), Some(OwnedTerm::Atom(atom)) if atom == name)
                        || fields.iter().any(|field| uses(field, name))
                }
                OwnedTerm::List { elems, tail } => {
                    elems.iter().any(|elem| uses(elem, name)) || uses(tail, name)
                }
                OwnedTerm::Map(pairs) => pairs
                    .iter()
                    .any(|(key, value)| uses(key, name) || uses(value, name)),
                _ => false,
            }
        }
        Self {
            uses_process_dump: uses(&source, "process_dump"),
            uses_caller: uses(&source, "caller") || uses(&source, "caller_line"),
            uses_current_stacktrace: uses(&source, "current_stacktrace"),
            source,
            program,
        }
    }
}

/// The mutable tracer held by one function's meta breakpoint data.
// Port of erts/emulator/beam/beam_bp.h (BpMetaTracer), OTP-29.1.1.
pub(crate) struct MetaTracer {
    tracer: Mutex<crate::trace::Tracer>,
}

impl MetaTracer {
    pub(crate) fn tracer(&self) -> crate::trace::Tracer {
        self.tracer.lock().unwrap().clone()
    }

    /// The tracer module asked to remove the tracer (`am_remove`), or it is gone.
    pub(crate) fn clear(&self) {
        *self.tracer.lock().unwrap() = crate::trace::Tracer::Default;
    }
}

fn new_meta_tracer(tracer: crate::trace::Tracer) -> Arc<MetaTracer> {
    Arc::new(MetaTracer {
        tracer: Mutex::new(tracer),
    })
}

/// Port of erts/emulator/beam/beam_bp.h (bp_pid_timem_bucket_t, bp_pid_timem_hash_t,
/// BpTimemTrace), OTP-29.1.1: per-process call count and accumulated time or memory for one
/// function, with one bucket hash per normal scheduler and a shared dirty-scheduler hash.
pub(crate) struct TimemTrace {
    shards: Vec<Mutex<TimemInner>>,
}

#[derive(Clone, Copy)]
struct TimemBucket {
    pid: Pid,
    count: i64,
    accumulator: i64,
}

struct TimemHash {
    buckets: Vec<Option<TimemBucket>>,
    used: usize,
}

impl TimemHash {
    fn new(capacity: usize) -> Self {
        Self {
            buckets: vec![None; capacity],
            used: 0,
        }
    }

    fn index(pid: Pid, capacity: usize) -> usize {
        // An Erlang pid term's low four bits are its tag, so `Pid::data()` is `Eterm >> 4`.
        pid.data() as usize % capacity
    }

    fn find(&self, pid: Pid) -> Option<usize> {
        let mut index = Self::index(pid, self.buckets.len());
        loop {
            match self.buckets[index] {
                Some(bucket) if bucket.pid == pid => return Some(index),
                None => return None,
                _ => index = (index + 1) % self.buckets.len(),
            }
        }
    }

    fn put(&mut self, bucket: TimemBucket) {
        if self.used as f32 / self.buckets.len() as f32 > 0.7_f32 {
            self.rehash(self.buckets.len() * 2);
        }
        let mut index = Self::index(bucket.pid, self.buckets.len());
        while self.buckets[index].is_some() {
            index = (index + 1) % self.buckets.len();
        }
        self.buckets[index] = Some(bucket);
        self.used += 1;
    }

    fn rehash(&mut self, capacity: usize) {
        let mut buckets = Self::new(capacity);
        for bucket in self.buckets.iter().flatten().copied() {
            let mut index = Self::index(bucket.pid, buckets.buckets.len());
            while buckets.buckets[index].is_some() {
                index = (index + 1) % buckets.buckets.len();
            }
            buckets.buckets[index] = Some(bucket);
            buckets.used += 1;
        }
        *self = buckets;
    }

    fn accum(&mut self, pid: Pid, count: i64, accumulator: i64) {
        if self.buckets.is_empty() {
            *self = Self::new(32);
        }
        if let Some(index) = self.find(pid) {
            let bucket = self.buckets[index].as_mut().unwrap();
            bucket.count += count;
            bucket.accumulator += accumulator;
        } else {
            self.put(TimemBucket {
                pid,
                count,
                accumulator,
            });
        }
    }

    fn merge_into(&self, merged: &mut HashMap<Pid, (i64, i64), FastHash>) {
        for bucket in self.buckets.iter().flatten() {
            let total = merged.entry(bucket.pid).or_default();
            total.0 += bucket.count;
            total.1 += bucket.accumulator;
        }
    }
}

struct TimemInner {
    buckets: TimemHash,
}

impl Default for TimemInner {
    fn default() -> Self {
        Self {
            buckets: TimemHash::new(0),
        }
    }
}

impl TimemInner {
    fn accum(&mut self, pid: Pid, count: i64, accumulator: i64) {
        self.buckets.accum(pid, count, accumulator);
    }

    fn merge_into(&self, merged: &mut HashMap<Pid, (i64, i64), FastHash>) {
        self.buckets.merge_into(merged);
    }
}

impl Default for TimemTrace {
    fn default() -> Self {
        let normal_schedulers = arinsal_erts_process::current_normal_scheduler_count()
            .unwrap_or(1)
            .max(1);
        Self {
            shards: (0..=normal_schedulers)
                .map(|_| Mutex::new(TimemInner::default()))
                .collect(),
        }
    }
}

impl TimemTrace {
    /// The bucket map of the calling scheduler; dirty schedulers share the last map.
    // Port of erts/emulator/beam/beam_bp.c (acquire_bp_sched_ix, release_bp_sched_ix), OTP-29.1.1.
    fn shard(&self) -> &Mutex<TimemInner> {
        let ix = arinsal_erts_process::current_normal_scheduler().unwrap_or(self.shards.len() - 1);
        &self.shards[ix]
    }

    // Port of erts/emulator/beam/beam_bp.c (bp_hash_get, bp_hash_put, bp_hash_accum), OTP-29.1.1.
    fn accum(&self, pid: Pid, count: i64, accumulator: i64) {
        self.shard().lock().unwrap().accum(pid, count, accumulator);
    }

    /// `(pid, count, accumulator)` of every process that called the function, the per-scheduler
    /// maps merged.
    // Port of erts/emulator/beam/beam_bp.c:2306-2378 (bp_hash_merge in the trace_info path),
    // OTP-29.1.1.
    pub(crate) fn snapshot(&self) -> Vec<(Pid, i64, i64)> {
        let mut merged: HashMap<Pid, (i64, i64), FastHash> = HashMap::default();
        for shard in &self.shards {
            shard.lock().unwrap().merge_into(&mut merged);
        }
        merged
            .into_iter()
            .map(|(pid, (count, accumulator))| (pid, count, accumulator))
            .collect()
    }

    /// Merge a stable temporary counter set into the active counter set.
    fn merge_entries(&self, entries: &[(Pid, i64, i64)]) {
        for &(pid, count, accumulator) in entries {
            self.accum(pid, count, accumulator);
        }
    }
}

/// Port of erts/emulator/beam/beam_bp.h:75-83 (GenericBpData), OTP-29.1.1.
#[derive(Clone, Default)]
struct GenericBpData {
    flags: u32,
    local_ms: Option<Arc<MatchSpec>>,
    meta_ms: Option<Arc<MatchSpec>>,
    meta_tracer: Option<Arc<MetaTracer>>,
    count: Option<Arc<AtomicU64>>,
    time: Option<Arc<TimemTrace>>,
    memory: Option<Arc<TimemTrace>>,
}

/// A small, fast hasher for the short keys of the traced call path (FNV-1a); the table is not
/// exposed to untrusted keys that could collide on purpose.
#[derive(Default)]
pub(crate) struct FnvHasher(u64);

impl std::hash::Hasher for FnvHasher {
    fn write(&mut self, bytes: &[u8]) {
        let mut hash = if self.0 == 0 {
            0xcbf2_9ce4_8422_2325
        } else {
            self.0
        };
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        self.0 = hash;
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

pub(crate) type FastHash = std::hash::BuildHasherDefault<FnvHasher>;

#[derive(Clone, Copy, Default)]
struct DebuggerRegistrationState {
    pid: Option<Pid>,
    session: u32,
}

/// The breakpoint data of one node (one runtime): erts keeps the active
/// breakpoint index per node, and only the holder of that node's code modification permission
/// changes breakpoints.
// Port of erts/emulator/beam/beam_bp.c:73-80 (erts_active_bp_index, erts_staging_bp_index,
// breakpoint_free_list) and beam_bp.h:230-238 (erts_active_bp_ix, erts_staging_bp_ix),
// OTP-29.1.1.
pub(crate) struct BpNode {
    /// Serializes writers (erts: the code modification permission).
    writer: Mutex<()>,
    /// Only changed with `writer` held.
    active_ix: AtomicUsize,
    /// `breakpoint_free_list`: the `GenericBp`s unlinked by `consolidate_bp_data`, freed by
    /// `erts_free_breakpoints` after a code barrier. Only changed with `writer` held.
    breakpoint_free_list: AtomicPtr<raw::GenericBp>,
    /// erl_debugger.c's node-local debugger PID and reference, under its debugger lock.
    debugger_registration: Mutex<DebuggerRegistrationState>,
}

impl BpNode {
    pub(crate) fn new() -> Self {
        BpNode {
            writer: Mutex::new(()),
            active_ix: AtomicUsize::new(0),
            breakpoint_free_list: AtomicPtr::new(std::ptr::null_mut()),
            debugger_registration: Mutex::new(DebuggerRegistrationState::default()),
        }
    }

    pub(crate) fn active_bp_ix(&self) -> usize {
        self.active_ix.load(Ordering::Acquire)
    }

    pub(crate) fn staging_bp_ix(&self) -> usize {
        self.active_bp_ix() ^ 1
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Drop for BpNode {
    fn drop(&mut self) {
        // The chains hang off code infos that outlive this node: take this node's sessions off
        // every function, as the module purge does for one module.
        let permission = self.lock();
        let runtime = node_id(self);
        let infos = all_code_infos();
        for &(ci, _) in &infos {
            clear_all_sessions_function_break(ci, self, &permission);
        }
        self.active_ix
            .store(self.staging_bp_ix(), Ordering::Release);
        for (ci, instance) in infos {
            raw::consolidate(ci, instance, self, runtime, &permission);
        }
        raw::free_breakpoints(self, &permission);
    }
}

/// The breakpoint node of `process`'s runtime.
fn bp_node(process: &Process) -> &BpNode {
    &process.runtime.breakpoints
}

/// Identity of a breakpoint node, which tags the breakpoints of its runtime.
fn node_id(node: &BpNode) -> usize {
    std::ptr::from_ref(node) as usize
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

/// Every function and export code info of the active code, with the owner of its writable alias.
fn all_code_infos() -> Vec<(usize, Option<&'static crate::module::ModuleInstance>)> {
    let ix = crate::code_ix::erts_active_code_ix();
    let mut infos = Vec::new();
    for instance in crate::module::modules(ix).filter_map(crate::module::Module::curr) {
        infos.extend(code_infos(instance).iter().map(|&ci| (ci, Some(instance))));
    }
    infos.extend(
        crate::export::table()
            .objects(ix)
            .map(|export| (std::ptr::from_ref(&export.info) as usize, None)),
    );
    infos
}

/// The code infos of the functions and exports of `module` that this node has breakpoints on.
fn module_breakpoint_infos(
    node: &BpNode,
    module: &str,
) -> (
    Option<&'static crate::module::ModuleInstance>,
    Vec<usize>,
    Vec<usize>,
) {
    let runtime = node_id(node);
    let ix = crate::code_ix::erts_active_code_ix();
    let instance = crate::module::erts_get_module(module, ix).and_then(crate::module::Module::curr);
    let has_bp = |ci: &usize| raw::chain(*ci).any(|g| g.runtime == runtime);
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
pub(crate) fn module_code_changed(process: &Process, module: &str) {
    let node = bp_node(process);
    let permission = node.lock();
    let (instance, locals, exports) = module_breakpoint_infos(node, module);
    if locals.is_empty() && exports.is_empty() {
        return;
    }
    let runtime = node_id(node);
    for &ci in locals.iter().chain(&exports) {
        clear_all_sessions_function_break(ci, node, &permission);
    }
    commit_staged_node(node, &permission);
    // `uninstall_breakpoint`: the code of a cleared function stops calling the breakpoint.
    let flags = locals.iter().map(|&ci| (ci, false)).collect::<Vec<_>>();
    if let Some(instance) = instance {
        crate::beamasm_integration::patch_native_breakpoints(instance.code().native(), &flags);
        for ci in locals {
            raw::consolidate(ci, Some(instance), node, runtime, &permission);
        }
    }
    for ci in exports {
        raw::consolidate(ci, None, node, runtime, &permission);
    }
    raw::free_breakpoints(node, &permission);
}

/// Whether functions of `module` have breakpoints
/// (`modp->curr.num_breakpoints > 0 || modp->curr.num_traced_exports > 0`).
pub(crate) fn module_has_breakpoints(process: &Process, module: &str) -> bool {
    let node = bp_node(process);
    let _permission = node.lock();
    let (_, locals, exports) = module_breakpoint_infos(node, module);
    !locals.is_empty() || !exports.is_empty()
}

/// Port of erts/emulator/beam/beam_bp.c:2300-2308 (clear_all_sessions_function_break),
/// OTP-29.1.1.
fn clear_all_sessions_function_break(ci: usize, node: &BpNode, permission: &MutexGuard<'_, ()>) {
    let runtime = node_id(node);
    for g in raw::chain(ci).filter(|g| g.runtime == runtime) {
        clear_function_break_session(node, permission, g, BPF_ALL);
    }
}

/// Port of erts/emulator/beam/beam_bp.c:2145-2295 (set_function_break), OTP-29.1.1, for the
/// staging copy of one session's breakpoint of one function.
#[allow(clippy::too_many_arguments)] // The arguments of set_function_break.
fn set_function_break(
    ci: usize,
    instance: Option<&crate::module::ModuleInstance>,
    node: &BpNode,
    permission: &MutexGuard<'_, ()>,
    session: u64,
    match_spec: Option<&Arc<MatchSpec>>,
    break_flags: u32,
    count_op: BreakOp,
    tracer: Option<&crate::trace::Tracer>,
) {
    let runtime = node_id(node);
    let ix = node.staging_bp_ix();
    let g = match raw::staging_session(ci, runtime, session) {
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
                runtime,
                session,
                ci + std::mem::size_of::<arinsal_term::ErtsCodeInfo>(),
            )
        }
    };
    g.with_data_mut(ix, permission, |bp| {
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
fn clear_function_break(
    ci: usize,
    node: &BpNode,
    permission: &MutexGuard<'_, ()>,
    session: u64,
    break_flags: u32,
) {
    if let Some(g) = raw::staging_session(ci, node_id(node), session) {
        clear_function_break_session(node, permission, g, break_flags);
    }
}

/// Port of erts/emulator/beam/beam_bp.c:2332-2362 (clear_function_break_session), OTP-29.1.1.
fn clear_function_break_session(
    node: &BpNode,
    permission: &MutexGuard<'_, ()>,
    g: &raw::GenericBp,
    break_flags: u32,
) {
    g.with_data_mut(node.staging_bp_ix(), permission, |bp| {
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
pub(crate) fn commit_staged_runtime(runtime: &crate::process::Runtime) {
    commit_staged_runtime_node(&runtime.breakpoints);
}

fn commit_staged_runtime_node(node: &BpNode) {
    let permission = node.lock();
    commit_staged_node(node, &permission);
}

fn commit_staged_node(node: &BpNode, _permission: &MutexGuard<'_, ()>) {
    node.active_ix
        .store(node.staging_bp_ix(), Ordering::Release);
}

/// Copy the active data to the staging slot, unlinking disabled breakpoints.
// Port of erts/emulator/beam/beam_bp.c (erts_consolidate_all_bp_data), OTP-29.1.1.
pub(crate) fn consolidate_staged_runtime(
    runtime: &crate::process::Runtime,
    functions: &[BpFunction],
    exports: &[BpFunction],
) {
    consolidate_staged_node(&runtime.breakpoints, functions, exports);
}

/// Free the detached breakpoint chains after the last code barrier.
// Port of erts/emulator/beam/beam_bp.c (erts_free_breakpoints), OTP-29.1.1.
pub(crate) fn free_breakpoints_runtime(runtime: &crate::process::Runtime) {
    free_breakpoints_node(&runtime.breakpoints);
}

fn free_breakpoints_node(node: &BpNode) {
    let permission = node.lock();
    raw::free_breakpoints(node, &permission);
}

/// Clear the staging slots of the session's matched exports and local functions.
// Port of erts/emulator/beam/erl_bif_trace.c:2740 (prepare_clear_all_trace_pattern), OTP-29.1.1.
pub(crate) fn stage_clear_session_runtime(
    runtime: &crate::process::Runtime,
    session: u64,
    exports: &[BpFunction],
    functions: &[BpFunction],
) {
    let node = &runtime.breakpoints;
    let permission = node.lock();
    for ci in exports.iter().map(|m| m.code_info) {
        clear_function_break(ci, node, &permission, session, BPF_GLOBAL_TRACE);
    }
    for ci in functions.iter().map(|m| m.code_info) {
        clear_function_break(ci, node, &permission, session, BPF_ALL);
    }
}

fn consolidate_staged_node(node: &BpNode, functions: &[BpFunction], exports: &[BpFunction]) {
    let permission = node.lock();
    let runtime = node_id(node);
    for ci in exports.iter().map(|m| m.code_info) {
        crate::export::clean_export_entry(crate::natives::raw::export_of_info(ci));
    }
    for function in functions {
        raw::consolidate(
            function.code_info,
            Some(function.local_instance()),
            node,
            runtime,
            &permission,
        );
    }
    for ci in exports.iter().map(|m| m.code_info) {
        raw::consolidate(ci, None, node, runtime, &permission);
        let export = crate::natives::raw::export_of_info(ci);
        export.set_bif_traced(erts_export_is_bif_traced(export, runtime));
    }
}

// Port of erts/emulator/beam/beam_bp.c:321-330 (erts_export_is_bif_traced), OTP-29.1.1.
fn erts_export_is_bif_traced(export: &arinsal_term::ExportEntry, runtime: usize) -> bool {
    if export.bif_number() < 0 {
        return false;
    }
    let ci = std::ptr::from_ref(&export.info) as usize;
    if raw::chain(ci).any(|bp| bp.runtime == runtime) {
        return true;
    }
    erts_find_local_func(&export.info.mfa)
        .is_some_and(|ci| raw::chain(ci).any(|bp| bp.runtime == runtime))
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
pub(crate) fn erts_uninstall_breakpoints(node: &BpNode, functions: &[BpFunction]) {
    for function in functions {
        if sum_all_session_flags(node, function.code_info) == 0 {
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
pub(crate) fn uninstall_exp_breakpoints(node: &BpNode, exports: &[BpFunction]) {
    for function in exports {
        crate::export::uninstall_exp_breakpoint(
            crate::natives::raw::export_of_info(function.code_info),
            sum_all_session_flags(node, function.code_info) != 0,
        );
    }
}

/// Stage the breakpoints of one session in the matched functions; nothing is active until
/// `commit_staged`.
#[allow(clippy::too_many_arguments)] // The arguments of erts_set_trace_pattern.
pub(crate) fn stage_trace_pattern(
    process: &Process,
    session: u64,
    functions: &[BpFunction],
    exports: &[BpFunction],
    match_spec: Option<&Arc<MatchSpec>>,
    meta_match_spec: Option<&Arc<MatchSpec>>,
    on: BreakOp,
    flags: TracePatternFlags,
    meta_tracer: &crate::trace::Tracer,
) {
    let node = bp_node(process);
    let permission = node.lock();
    // First the code breakpoints ("local" tracing), each in the staging slot of the matched
    // function's own chain.
    for function in functions {
        let ci = function.code_info;
        let set = |break_flags, match_spec, count_op, tracer| {
            set_function_break(
                ci,
                Some(function.local_instance()),
                node,
                &permission,
                session,
                match_spec,
                break_flags,
                count_op,
                tracer,
            );
        };
        let clear = |break_flags| clear_function_break(ci, node, &permission, session, break_flags);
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
    let runtime = node_id(node);
    for function in exports {
        let ci = function.code_info;
        let export = crate::natives::raw::export_of_info(ci);
        if on != BreakOp::Nop && !flags.breakpoint {
            crate::export::set_export_trace_breakpoint(export);
            set_function_break(
                ci,
                None,
                node,
                &permission,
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
            clear_function_break(ci, node, &permission, session, BPF_GLOBAL_TRACE);
        }
        export.set_bif_traced(erts_export_is_bif_traced(export, runtime));
    }
}

/// Add or remove `ERTS_BPF_DEBUG` in each matched function's staging breakpoint data.
// Port of erts/emulator/beam/beam_bp.c:780-781, 824-827 (erts_set_debug_break / clear_break),
// OTP-29.1.1.
pub(crate) fn stage_debug_breakpoints(process: &Process, functions: &[BpFunction], enabled: bool) {
    let node = bp_node(process);
    let permission = node.lock();
    for function in functions {
        if enabled {
            set_function_break(
                function.code_info,
                Some(function.local_instance()),
                node,
                &permission,
                0,
                None,
                BPF_DEBUG,
                BreakOp::Nop,
                None,
            );
        } else {
            clear_function_break(function.code_info, node, &permission, 0, BPF_DEBUG);
        }
    }
}

/// The active breakpoint data of one session in a function that is called.
pub(crate) struct Hit {
    pub(crate) session: u64,
    pub(crate) flags: u32,
    pub(crate) count: Option<Arc<AtomicU64>>,
    pub(crate) local_ms: Option<Arc<MatchSpec>>,
    pub(crate) meta_ms: Option<Arc<MatchSpec>>,
    pub(crate) meta_tracer: Option<Arc<MetaTracer>>,
    pub(crate) time: Option<Arc<TimemTrace>>,
    pub(crate) memory: Option<Arc<TimemTrace>>,
}

/// The sessions with a breakpoint in a function.
// Port of erts/emulator/beam/beam_bp.c:994-1015 (erts_generic_breakpoint, the GenericBp loop),
// OTP-29.1.1.
pub(crate) fn hits(process: &Process, ci: usize) -> Vec<Hit> {
    let ix = bp_node(process).active_bp_ix();
    let runtime = runtime_id(process);
    raw::chain(ci)
        .filter(|g| g.runtime == runtime && g.data(ix).flags != 0)
        .map(|g| {
            let data = g.data(ix);
            Hit {
                session: g.session,
                flags: data.flags,
                count: if data.flags & BPF_COUNT_ACTIVE != 0 {
                    data.count.clone()
                } else {
                    None
                },
                local_ms: data.local_ms.clone(),
                meta_ms: data.meta_ms.clone(),
                meta_tracer: data.meta_tracer.clone(),
                time: data.time.clone(),
                memory: data.memory.clone(),
            }
        })
        .collect()
}

/// `Hit::flags` bits: global call trace of the export entry.
pub(crate) const HIT_GLOBAL: u32 = BPF_GLOBAL_TRACE;
/// `Hit::flags` bits: local call trace of the code breakpoint.
pub(crate) const HIT_LOCAL: u32 = BPF_LOCAL_TRACE;
/// `Hit::flags` bits: meta trace.
pub(crate) const HIT_META: u32 = BPF_META_TRACE;
/// `Hit::flags` bits: an active call counter.
pub(crate) const HIT_COUNT_ACTIVE: u32 = BPF_COUNT_ACTIVE;

/// `erts_generic_breakpoint` after the code info is resolved: runs every session breakpoint
/// of the call (events, counters, call time and memory), pushes the return frames below the
/// caller's return address and tells whether a debug breakpoint takes the call.
/// `function_pc` is the traced function's code, which the return frames name.
// Port of erts/emulator/beam/beam_bp.c:994-1014 (erts_generic_breakpoint) and :1016-1157
// (do_session_breakpoint), OTP-29.1.1.
#[allow(clippy::too_many_arguments)] // `info`, the registers and what `info` names.
pub(crate) fn generic_breakpoint(
    vm: &mut crate::Vm,
    process: &mut Process,
    ctx: &mut arinsal_sched::RunCtx<'_, crate::Process>,
    ci: usize,
    module: &str,
    function: &str,
    reg: &mut [arinsal_term::Term],
    function_pc: usize,
) -> Result<bool, crate::VmError> {
    let actions =
        crate::trace::generic_breakpoint_actions(vm, process, ctx, ci, module, function, reg)?;
    crate::trace::push_native_trace_frame(process, function_pc, &actions, reg)?;
    // Port of beam_bp.c:1002: sensitive processes skip all session and debugger breakpoints.
    let sensitive = process
        .self_pid()
        .is_some_and(|pid| crate::trace::is_sensitive(process, pid));
    Ok(!sensitive && debug_breakpoint_enabled(process, ci))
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
    let function_pc = raw::head(ci)
        .expect("a breakpoint fragment is entered only for a function with a GenericBp")
        .orig_instr();
    let Some((process, registers)) = crate::native_hooks::enter_runtime_reg(c_p, reg) else {
        return function_pc;
    };
    let mfa = &crate::natives::raw::code_info(ci).mfa;
    let atoms = arinsal_term::global_atoms();
    let name = |word: u64| {
        crate::native_hooks::from_raw(word)
            .as_atom()
            .and_then(|atom| atoms.text(atom))
            .unwrap_or("")
    };
    let (module, function) = (name(mfa.module), name(mfa.function));
    let arity = mfa.arity.min(registers.x_reg_array.len());
    let debug = arinsal_sched::erts_proc_sched_data(process, |process, esdp| {
        arinsal_sched::RunCtx::with_current(esdp, |ctx| {
            let debug = generic_breakpoint(
                &mut crate::Vm {},
                process,
                ctx,
                ci,
                module,
                function,
                &mut registers.x_reg_array[..arity],
                function_pc,
            );
            debug.unwrap_or_else(|_| {
                crate::native_hooks::set_error(process, "system_limit");
                false
            })
        })
    })
    .flatten()
    .expect("native code runs inside an executor slice, which publishes its scheduler data");
    if debug {
        arinsal_term::OP_I_DEBUG_BREAKPOINT
    } else {
        function_pc
    }
}

/// What `trace_info` reports about one function of one session.
pub(crate) struct FunctionInfo {
    /// Breakpoint flags of the session restricted to the ones the key asks for.
    pub(crate) got: u32,
    pub(crate) local_ms: Option<OwnedTerm>,
    pub(crate) meta_ms: Option<OwnedTerm>,
    pub(crate) meta: crate::trace::Tracer,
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
// Port of erts/emulator/beam/beam_bp.c:1486-1561 (erts_prepare_timem_trace_info), OTP-29.1.1.
pub(crate) fn prepare_timem_info(process: &Process, session: u64, ci: usize, want: u32) {
    let node = bp_node(process);
    let permission = node.lock();
    let Some(g) = raw::staging_session(ci, runtime_id(process), session) else {
        return;
    };
    g.with_data_mut(node.staging_bp_ix(), &permission, |data| {
        if want & WANT_TIME != 0 && data.flags & BPF_TIME_TRACE_ACTIVE != 0 {
            data.time = Some(Arc::new(TimemTrace::default()));
        }
        if want & WANT_MEMORY != 0 && data.flags & BPF_MEM_TRACE_ACTIVE != 0 {
            data.memory = Some(Arc::new(TimemTrace::default()));
        }
    });
}

/// [`collect_timem_info`] from `smp_bp_finisher`.
pub(crate) fn collect_timem_info_runtime(
    runtime: &crate::process::Runtime,
    session: u64,
    ci: usize,
) -> TimemInfoSnapshot {
    collect_timem_info_on(&runtime.breakpoints, session, ci)
}

fn collect_timem_info_on(node: &BpNode, session: u64, ci: usize) -> TimemInfoSnapshot {
    let staging = node.staging_bp_ix();
    let Some(g) = raw::staging_session(ci, node_id(node), session) else {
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

// Port of erts/emulator/beam/beam_bp.c:1621-1645 (erts_timem_info_consolidate), OTP-29.1.1.
fn merge_timem_snapshots(base: TimemSnapshot, temporary: TimemSnapshot) -> TimemSnapshot {
    let mut merged: HashMap<Pid, (i64, i64), FastHash> = HashMap::default();
    for (pid, count, accumulator) in base.into_iter().chain(temporary) {
        let total = merged.entry(pid).or_default();
        total.0 += count;
        total.1 += accumulator;
    }
    merged
        .into_iter()
        .map(|(pid, (count, accumulator))| (pid, count, accumulator))
        .collect()
}

/// [`consolidate_timem_info`] from `smp_bp_finisher`.
pub(crate) fn consolidate_timem_info_runtime(
    runtime: &crate::process::Runtime,
    session: u64,
    ci: usize,
    time_base: Option<TimemSnapshot>,
    memory_base: Option<TimemSnapshot>,
) -> TimemInfoSnapshot {
    consolidate_timem_info_on(&runtime.breakpoints, session, ci, time_base, memory_base)
}

fn consolidate_timem_info_on(
    node: &BpNode,
    session: u64,
    ci: usize,
    time_base: Option<TimemSnapshot>,
    memory_base: Option<TimemSnapshot>,
) -> TimemInfoSnapshot {
    let permission = node.lock();
    let (active, staging) = (node.active_bp_ix(), node.staging_bp_ix());
    let Some(g) = raw::staging_session(ci, node_id(node), session) else {
        return (time_base, memory_base);
    };
    let (active_data, staging_data) = (g.data(active).clone(), g.data(staging));
    let mut time_result = None;
    let mut memory_result = None;
    let mut restored_time = None;
    let mut restored_memory = None;
    if active_data.flags & BPF_TIME_TRACE_ACTIVE != 0
        && let (Some(real), Some(temporary)) = (&active_data.time, &staging_data.time)
        && !Arc::ptr_eq(real, temporary)
    {
        let temporary_snapshot = temporary.snapshot();
        real.merge_entries(&temporary_snapshot);
        time_result = Some(merge_timem_snapshots(
            time_base.unwrap_or_default(),
            temporary_snapshot,
        ));
        restored_time = Some(Arc::clone(real));
    }
    if active_data.flags & BPF_MEM_TRACE_ACTIVE != 0
        && let (Some(real), Some(temporary)) = (&active_data.memory, &staging_data.memory)
        && !Arc::ptr_eq(real, temporary)
    {
        let temporary_snapshot = temporary.snapshot();
        real.merge_entries(&temporary_snapshot);
        memory_result = Some(merge_timem_snapshots(
            memory_base.unwrap_or_default(),
            temporary_snapshot,
        ));
        restored_memory = Some(Arc::clone(real));
    }
    g.with_data_mut(staging, &permission, |data| {
        if restored_time.is_some() {
            data.time = restored_time;
        }
        if restored_memory.is_some() {
            data.memory = restored_memory;
        }
    });
    (time_result, memory_result)
}

// Port of erts/emulator/beam/erl_bif_trace.c:1793-1850 (function_is_traced) and
// erts/emulator/beam/beam_bp.c:1418-1486 (erts_is_trace_break, erts_is_mtrace_break,
// erts_is_count_break, erts_is_time_break, erts_is_memory_break), OTP-29.1.1.
pub(crate) fn function_info(
    process: &Process,
    session: u64,
    local_ci: Option<usize>,
    export_ci: Option<usize>,
    want: u32,
) -> FunctionInfo {
    let ix = bp_node(process).active_bp_ix();
    let runtime = runtime_id(process);
    let data_of = |ci: Option<usize>| {
        ci.and_then(|ci| {
            raw::chain(ci)
                .find(|g| g.runtime == runtime && g.session == session)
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
            .map(|meta| meta.tracer())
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
pub(crate) fn sessions_for_function(
    process: &Process,
    local_ci: usize,
    export_ci: Option<usize>,
) -> Vec<u64> {
    let ix = bp_node(process).active_bp_ix();
    let runtime = runtime_id(process);
    let mut sessions = export_ci
        .into_iter()
        .chain([local_ci])
        .flat_map(|ci| {
            raw::chain(ci)
                .filter(|g| g.runtime == runtime && g.data(ix).flags != 0)
                .map(|g| g.session)
        })
        .collect::<Vec<_>>();
    sessions.sort_unstable();
    sessions.dedup();
    sessions
}

// Port of erts/emulator/beam/beam_bp.c (erts_sum_all_session_flags), OTP-29.1.1.
fn sum_all_session_flags(node: &BpNode, code_info: usize) -> u32 {
    let runtime = node_id(node);
    let ix = node.active_bp_ix();
    raw::chain(code_info)
        .filter(|bp| bp.runtime == runtime)
        .fold(0, |flags, bp| flags | bp.data(ix).flags)
}

pub(crate) fn runtime_id(process: &Process) -> usize {
    node_id(bp_node(process))
}

// Port of erts/emulator/beam/erl_debugger.c (the node-local debugger registration), OTP-29.1.1.
impl Drop for crate::process::Runtime {
    fn drop(&mut self) {
        crate::trace::clear_runtime(self);
        *self.breakpoints.debugger_registration.lock().unwrap() =
            DebuggerRegistrationState::default();
    }
}

/// Session state of `trace_pattern(on_load, ...)`: the pattern applied to every module when it
/// is loaded.
// Port of erts/emulator/beam/erl_bif_trace.c:2523-2603 (change_on_load_trace_pattern) and
// erts/emulator/beam/erl_trace.h (ErtsTraceSession on_load_* fields), OTP-29.1.1.
#[derive(Clone, Default)]
pub(crate) struct OnLoadPattern {
    pub is_on: bool,
    pub flags: TracePatternFlags,
    pub match_spec: Option<Arc<MatchSpec>>,
    pub meta_match_spec: Option<Arc<MatchSpec>>,
    pub meta_tracer: crate::trace::Tracer,
}

/// Apply `trace_pattern(on_load, ...)` to a session.
pub(crate) fn change_on_load(
    session: &crate::trace::raw::SessionRef,
    on: BreakOp,
    mut flags: TracePatternFlags,
    match_spec: Option<Arc<MatchSpec>>,
    meta_tracer: &crate::trace::Tracer,
) {
    let mut s = session.get().on_load.write().unwrap();
    if flags.local || !flags.breakpoint {
        s.match_spec = match_spec.clone();
    }
    if flags.meta {
        s.meta_match_spec = match_spec;
        s.meta_tracer = meta_tracer.clone();
    } else if !flags.breakpoint {
        s.meta_match_spec = None;
        s.meta_tracer = crate::trace::Tracer::Default;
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
}

pub(crate) fn on_load_pattern(process: &Process, session: u64) -> Option<OnLoadPattern> {
    let session = crate::trace::session_object_for_process(process, session)?;
    let pattern = session.get().on_load.read().unwrap().clone();
    pattern.is_on.then_some(pattern)
}

/// The on_load patterns of all sessions of this runtime.
pub(crate) fn on_load_patterns_of(process: &Process) -> Vec<(u64, OnLoadPattern)> {
    let mut patterns = Vec::new();
    let runtime = process.runtime;
    crate::trace::walk_sessions(runtime, |session| {
        let pattern = session.on_load.read().unwrap().clone();
        if pattern.is_on {
            patterns.push((session.key(), pattern));
        }
        true
    });
    patterns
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

pub(crate) fn debug_breakpoint_enabled(process: &Process, ci: usize) -> bool {
    let ix = bp_node(process).active_bp_ix();
    let runtime = runtime_id(process);
    raw::chain(ci).any(|g| g.runtime == runtime && g.data(ix).flags & BPF_DEBUG != 0)
}

#[derive(Clone, Copy)]
pub(crate) struct DebuggerRegistration {
    pub(crate) pid: Pid,
    pub(crate) session: u64,
}

pub(crate) fn debugger_registration(process: &Process) -> Option<DebuggerRegistration> {
    let state = *bp_node(process).debugger_registration.lock().unwrap();
    let registration = DebuggerRegistration {
        pid: state.pid?,
        session: u64::from(state.session),
    };
    let runtime_ref = process.runtime;
    runtime_ref
        .scheduler()
        .ok()?
        .lookup(registration.pid)
        .then_some(registration)
}

pub(crate) fn register_debugger(process: &Process, pid: Pid) -> Result<u64, ()> {
    let mut registration = bp_node(process).debugger_registration.lock().unwrap();
    if registration.pid.is_some_and(|old_pid| {
        process
            .runtime
            .scheduler()
            .is_ok_and(|scheduler| scheduler.lookup(old_pid))
    }) {
        return Err(());
    }
    registration.session = arinsal_sched::erts_sched_local_random(u64::from(registration.session));
    registration.pid = Some(pid);
    Ok(u64::from(registration.session))
}

pub(crate) fn unregister_debugger(process: &Process, pid: Pid, session: u64) -> Result<(), bool> {
    let mut registration = bp_node(process).debugger_registration.lock().unwrap();
    if registration.pid == Some(pid) {
        if u64::from(registration.session) != session {
            return Err(false);
        }
        registration.pid = None;
    }
    Ok(())
}

/// Per-process call time or call memory state of one session.
// Port of erts/emulator/beam/beam_bp.h:75-83 (process_breakpoint_trace_t), OTP-29.1.1. `ci` is
// the `ErtsCodeInfo` of the function that currently accumulates.
#[derive(Clone)]
pub(crate) struct ProcBpTrace {
    pub(crate) session: u64,
    pub(crate) ci: Option<usize>,
    pub(crate) accumulator: i64,
    /// Adjustment for GC and messages on the heap (call_memory only).
    pub(crate) allocated: i64,
}

// Port of erts/emulator/beam/beam_bp.c:2410-2442 (get_time_break, get_memory_break,
// check_break), OTP-29.1.1.
fn timem_break(node: &BpNode, session: u64, ci: usize, memory: bool) -> Option<Arc<TimemTrace>> {
    let ix = node.active_bp_ix();
    let runtime = node_id(node);
    let g = raw::chain(ci).find(|g| g.runtime == runtime && g.session == session)?;
    let bp = g.data(ix);
    if memory {
        (bp.flags & BPF_MEM_TRACE != 0).then(|| bp.memory.clone())?
    } else {
        (bp.flags & BPF_TIME_TRACE != 0).then(|| bp.time.clone())?
    }
}

fn pbt_list(process: &mut Process, memory: bool) -> Option<&mut Vec<ProcBpTrace>> {
    let slot = if memory {
        crate::proc_create::raw::ERTS_PSD_CALL_MEMORY_BP
    } else {
        crate::proc_create::raw::ERTS_PSD_CALL_TIME_BP
    };
    crate::proc_create::raw::erts_psd_get_mut(&mut process.psd, slot)
}

fn pbt_list_or_default(process: &mut Process, memory: bool) -> &mut Vec<ProcBpTrace> {
    let slot = if memory {
        crate::proc_create::raw::ERTS_PSD_CALL_MEMORY_BP
    } else {
        crate::proc_create::raw::ERTS_PSD_CALL_TIME_BP
    };
    if pbt_list(process, memory).is_none() {
        crate::proc_create::raw::erts_psd_set(
            &mut process.psd,
            slot,
            Some(Box::new(Vec::<ProcBpTrace>::new())),
        );
    }
    crate::proc_create::raw::erts_psd_get_mut(&mut process.psd, slot)
        .expect("call breakpoint slot initialized")
}

/// The adjustment the session's `call_memory` state holds, `None` before its first call.
pub(crate) fn call_memory_adjustment(process: &mut Process, session: u64) -> Option<i64> {
    pbt_list(process, true)?
        .iter()
        .find(|pbt| pbt.session == session)
        .map(|pbt| pbt.allocated)
}

/// Account a call of `ci` and the time or memory used since the previous call; returns the
/// function the process was accounted to before.
// Port of erts/emulator/beam/beam_bp.c:1277-1334 (erts_trace_call_acc), OTP-29.1.1.
pub(crate) fn trace_call_acc(
    process: &mut Process,
    pid: Pid,
    session: u64,
    memory: bool,
    ci: usize,
    accum: i64,
    bdt: &TimemTrace,
) -> Option<usize> {
    let pbt_index = if let Some(index) = pbt_list(process, memory)
        .and_then(|entries| entries.iter().position(|pbt| pbt.session == session))
    {
        index
    } else {
        pbt_list_or_default(process, memory).push(ProcBpTrace {
            session,
            ci: None,
            accumulator: 0,
            allocated: 0,
        });
        pbt_list(process, memory)
            .expect("call breakpoint slot initialized")
            .len()
            - 1
    };
    let (previous, accumulator) = {
        let pbt = &pbt_list(process, memory).expect("call breakpoint slot initialized")[pbt_index];
        (pbt.ci, pbt.accumulator)
    };
    let mut counted = false;
    if let Some(previous) = previous {
        // Add time/allocation to the previous code; none if its breakpoint was removed.
        if let Some(previous_bdt) = timem_break(bp_node(process), session, previous, memory) {
            if std::ptr::eq(&*previous_bdt, bdt) {
                // Recursion: one bucket update takes the call and the time.
                previous_bdt.accum(pid, 1, accum - accumulator);
                counted = true;
            } else {
                previous_bdt.accum(pid, 0, accum - accumulator);
            }
        }
    }
    if !counted {
        bdt.accum(pid, 1, 0);
    }
    let pbt = &mut pbt_list(process, memory).expect("call breakpoint slot initialized")[pbt_index];
    let prev = pbt.ci.replace(ci);
    pbt.accumulator = accum;
    prev
}

/// The frame of a traced call returns: account the time or memory to the function entered
/// from.
// Port of erts/emulator/beam/beam_bp.c:1352-1415 (erts_call_trace_return), OTP-29.1.1.
pub(crate) fn call_trace_return(
    process: &mut Process,
    pid: Pid,
    session: u64,
    bp_flags: u32,
    prev: Option<usize>,
) {
    if bp_flags & BPF_TIME_TRACE_ACTIVE != 0 {
        let pbt_index = pbt_list(process, false)
            .and_then(|entries| entries.iter().position(|pbt| pbt.session == session));
        if let Some(pbt_index) = pbt_index {
            let (ci, accumulator) = {
                let pbt = &pbt_list(process, false).expect("call time slot initialized")[pbt_index];
                (pbt.ci, pbt.accumulator)
            };
            let time = arinsal_erts_process::erl_time_sup::monotonic_time_raw_nanos();
            // Might have been removed by trace_pattern(false).
            if let Some(bdt) = ci.and_then(|ci| timem_break(bp_node(process), session, ci, false)) {
                bdt.accum(pid, 0, time - accumulator);
            }
            let pbt = &mut pbt_list(process, false).expect("call time slot initialized")[pbt_index];
            pbt.ci = prev;
            pbt.accumulator = time;
        }
    }
    if bp_flags & BPF_MEM_TRACE_ACTIVE != 0 {
        let pbt_index = pbt_list(process, true)
            .and_then(|entries| entries.iter().position(|pbt| pbt.session == session));
        if let Some(pbt_index) = pbt_index {
            let (ci, accumulator, allocated) = {
                let pbt =
                    &pbt_list(process, true).expect("call memory slot initialized")[pbt_index];
                (pbt.ci, pbt.accumulator, pbt.allocated)
            };
            let words = process.allocated_words(allocated);
            if let Some(bdt) = ci.and_then(|ci| timem_break(bp_node(process), session, ci, true)) {
                bdt.accum(pid, 0, words - accumulator);
            }
            let pbt =
                &mut pbt_list(process, true).expect("call memory slot initialized")[pbt_index];
            pbt.ci = prev;
            pbt.accumulator = words;
        }
    }
}

/// A process is scheduled in or out: restart or close the running time slice of its call_time
/// accounting.
// Port of erts/emulator/beam/beam_bp.c:2017-2073 (erts_schedule_time_break), OTP-29.1.1.
pub(crate) fn schedule_time_break(
    psd: &mut std::sync::atomic::AtomicPtr<crate::proc_create::raw::ErtsPSD>,
    node: &BpNode,
    pid: Pid,
    out: bool,
) {
    let Some(entries) = crate::proc_create::raw::erts_psd_get_mut::<Vec<ProcBpTrace>>(
        psd,
        crate::proc_create::raw::ERTS_PSD_CALL_TIME_BP,
    ) else {
        return;
    };
    if out {
        // When a process is scheduled out, add its delta to the previous breakpoint.
        for pbt in entries {
            if let Some(ci) = pbt.ci
                && let Some(bdt) = timem_break(node, pbt.session, ci, false)
            {
                let now = arinsal_erts_process::erl_time_sup::monotonic_time_raw_nanos();
                bdt.accum(pid, 0, now - pbt.accumulator);
            }
        }
    } else {
        // When a process is scheduled in, remove the previous timestamp.
        if !entries.is_empty() {
            let now = arinsal_erts_process::erl_time_sup::monotonic_time_raw_nanos();
            for pbt in entries {
                pbt.accumulator = now;
            }
        }
    }
}

/// `erts_adjust_message_break(p, message)`: a received message whose term is on the heap
/// already counts its size toward each call_memory session of the process.
// Port of erts/emulator/beam/beam_bp.h:249 (erts_adjust_message_break), OTP-29.1.1.
#[inline]
pub(crate) fn erts_adjust_message_break(process: &mut Process, message: arinsal_term::Term) {
    if let Some(entries) = pbt_list(process, true)
        && !entries.is_empty()
    {
        let words = arinsal_term::size_object(message) as i64;
        for pbt in entries {
            pbt.allocated += words;
        }
    }
}

/// Adjust the memory accounting of a process (heap words freed by GC or received).
// Port of erts/emulator/beam/beam_bp.h:240-254 (erts_adjust_memory_break), OTP-29.1.1.
pub(crate) fn adjust_memory_break(
    psd: &mut std::sync::atomic::AtomicPtr<crate::proc_create::raw::ErtsPSD>,
    adjustment: i64,
) {
    if let Some(entries) = crate::proc_create::raw::erts_psd_get_mut::<Vec<ProcBpTrace>>(
        psd,
        crate::proc_create::raw::ERTS_PSD_CALL_MEMORY_BP,
    ) {
        for pbt in entries {
            pbt.allocated += adjustment;
        }
    }
}
