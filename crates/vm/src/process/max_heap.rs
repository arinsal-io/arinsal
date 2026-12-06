use super::*;

// Port of erts/emulator/beam/erl_process.h (`MAX_HEAP_SIZE_*`), OTP-29.1.1.
const MAX_HEAP_KILL: u64 = 1;
const MAX_HEAP_LOG: u64 = 1 << 1;
const MAX_HEAP_INCLUDE_SHARED_BINARIES: u64 = 1 << 2;
const MAX_HEAP_FLAG_BITS: u32 = 3;

/// Port of erts/emulator/beam/erl_gc.c (ERTS_ABANDON_HEAP_COST), OTP-29.1.1.
pub(super) const ABANDON_HEAP_COST: i32 = 10;

/// `max_heap_size` flag. Size 0 disables the check, matching `MAX_HEAP_SIZE_GET`.
///
/// g_proc_sched. Port of erts/emulator/beam/erl_gc.c:3824 (`erts_max_heap_size`), OTP-29.1.1.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MaxHeap {
    pub size: u64,
    pub kill: bool,
    pub log: bool,
    pub include_shared_binaries: bool,
}

impl Default for MaxHeap {
    fn default() -> Self {
        Self {
            size: 0,
            kill: true,
            log: true,
            include_shared_binaries: false,
        }
    }
}

impl MaxHeap {
    /// `H_MAX_FLAGS` at emulator startup.
    pub(crate) const DEFAULT_FLAGS: u64 = MAX_HEAP_KILL | MAX_HEAP_LOG;

    /// Unpack `MAX_HEAP_SIZE_GET` and `MAX_HEAP_SIZE_FLAGS_GET`.
    pub(crate) fn from_word(word: u64) -> Self {
        Self::from_size_and_flags(word >> MAX_HEAP_FLAG_BITS, word)
    }

    /// Decode flags stored separately from the size in the global defaults.
    pub(crate) fn from_size_and_flags(size: u64, flags: u64) -> Self {
        Self {
            size,
            kill: flags & MAX_HEAP_KILL != 0,
            log: flags & MAX_HEAP_LOG != 0,
            include_shared_binaries: flags & MAX_HEAP_INCLUDE_SHARED_BINARIES != 0,
        }
    }

    /// Encode the three `MAX_HEAP_SIZE_*` bits.
    pub(crate) fn flags(self) -> u64 {
        (u64::from(self.kill) * MAX_HEAP_KILL)
            | (u64::from(self.log) * MAX_HEAP_LOG)
            | (u64::from(self.include_shared_binaries) * MAX_HEAP_INCLUDE_SHARED_BINARIES)
    }

    /// Pack the size and flags into the word owned by the process.
    pub(crate) fn word(self) -> u64 {
        (self.size << MAX_HEAP_FLAG_BITS) | self.flags()
    }
}

impl Process {
    /// The process's packed `max_heap_size` settings, read under the process lock.
    pub(crate) fn max_heap(&self) -> MaxHeap {
        MaxHeap::from_word(self.heap.abi.max_heap_size)
    }

    /// Whether this process has a `max_heap_size` limit. The peak is tracked only then.
    pub(super) fn max_heap_limited(&self) -> bool {
        self.heap.abi.max_heap_size >> MAX_HEAP_FLAG_BITS != 0
    }
}

impl CP<'_> {
    /// Store the heap limit and flags together in `p->max_heap_size`.
    pub(crate) fn set_max_heap(&mut self, limit: MaxHeap) {
        self.heap_mut().abi.max_heap_size = limit.word();
    }
}

/// Called by the collection once the heap it would grow to (`used` words) is over the limit:
/// logs the error report (`MAX_HEAP_SIZE_LOG`), sends the `gc_max_heap_size` trace event to a
/// GC tracer, and returns whether the process is killed (`MAX_HEAP_SIZE_KILL`). As in erts,
/// every collection over the limit reports: a killed process collects no more.
// Port of erts/emulator/beam/erl_gc.c:3741-3822 (reached_max_heap_size), OTP-29.1.1.
pub(crate) fn reached_max_heap_size(
    c_p: &mut CP<'_>,
    limit: MaxHeap,
    check: arinsal_term::MaxHeapCollectionCheck,
) -> bool {
    // `ERTS_IS_P_TRACED_FL(p, F_TRACE_GC)`.
    let process = c_p.process();
    let traced = process
        .self_pid()
        .filter(|_| crate::trace::c_p_flags(process) & crate::trace::GC != 0);
    if traced.is_some() || limit.log {
        // The first erts_process_gc_info pass sizes the exact term; the second builds it in
        // ERTS_ALC_T_TMP using the proposed capacities from this collection check.
        let (_gc_info_heap, msg) = crate::natives::proc::process_gc_info(
            process,
            check.extra_heap_size,
            check.extra_old_heap_size,
        );
        if limit.log {
            report_max_heap(c_p, limit, check.total_heap_size as u64, msg);
        }
        if let Some(pid) = traced {
            // `trace_gc(p, am_gc_max_heap_size, 0, msg)` (erl_trace.c:1439): `msg` is a value,
            // so it is sent as is, without the `{wordsize, Size}` entry.
            crate::trace::emit_process(c_p, pid, crate::trace::GC, "gc_max_heap_size", &[msg]);
        }
    }
    limit.kill
}

// g_proc_sched. Port of erl_gc.c:3756 (error_logger report in `reached_max_heap_size`),
// OTP-29.1.1.
fn report_max_heap(c_p: &mut CP<'_>, limit: MaxHeap, used: u64, gc_info: Term) {
    let runtime = crate::erl_init::erts_globals();
    let Some(self_pid) = c_p.process().self_pid() else {
        return;
    };
    let Some(pid) = self_pid.to_term() else {
        return;
    };
    let node_name =
        { crate::node_tables::is_alive().then(|| crate::node_tables::this_node().0.to_owned()) };
    let mut format = String::from("     Process:            ~p ");
    if node_name.is_some() {
        format.push_str("on node ~p");
    }
    format.push_str("~n     Context:            maximum heap size reached~n     Max Heap Size:      ~p~n     Total Heap Size:    ~p~n     Kill:               ~p~n     Error Logger:       ~p~n     Message Queue Len:  ~p~n     GC Info:            ~p~n     Stacktrace:         ~p~n");
    let group_leader = c_p.heap().abi.group_leader;
    let bool_atom = |on: bool| {
        Term::atom(if on {
            arinsal_term::atoms::TRUE
        } else {
            arinsal_term::atoms::FALSE
        })
    };
    // `erts_factory_tmp_init` holds both the stacktrace and logger arguments in ERTS_ALC_T_TMP.
    let depth = crate::erl_init::erts_backtrace_depth();
    let (mut heap, stacktrace) = crate::stacktrace::build_tmp(c_p, depth);
    let mut args = vec![pid];
    if let Some(node_name) = node_name {
        let node = arinsal_term::global_atoms()
            .intern(&node_name)
            .expect("erts_this_node system name atom");
        args.push(Term::atom(node));
    }
    args.extend([
        Term::small(limit.size as i64).expect("max_heap_size fits a small integer"),
        Term::small(used as i64).expect("total heap size fits a small integer"),
        bool_atom(limit.kill),
        Term::atom(arinsal_term::atoms::TRUE),
        Term::small(MessageQueue::new(&mut c_p.heap_mut().abi.sig_qs).len() as i64)
            .expect("message queue length fits a small integer"),
        gc_info,
        stacktrace,
    ]);
    let args = TermBuilder::new(&mut heap).list_from_iter(args);
    crate::utils::send_error_term_to_logger(runtime, self_pid, group_leader, &format, args);
}
