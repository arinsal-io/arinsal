//! Beyond erts: the functions of a module, their local call graph, and the greatest fixpoint of
//! the parameter proofs that marks the map updates writing their source in place
//! (`beam_ssa_alias.erl` `aa_fixpoint`, `beam_ssa_destructive_update.erl`
//! `find_applicable_instructions`).
// Port (of the analysis rules) of lib/compiler/src/beam_ssa_alias.erl (aa_fixpoint,
// aa_alias_surviving_args, aa_alias_repeated_args) and
// lib/compiler/src/beam_ssa_destructive_update.erl (find_applicable_instructions), OTP-29.1.1.

use super::analysis::{
    REGS, Reg, Regs, State, Succs, in_place, liveness, param_id, transfer, y_only,
};
use super::effect::{Effect, effect};
use super::{MapProofImports, MapProofInstr, MapProofStream, MapRole, label, map_role};
use crate::beam_op::*;
use crate::erts_tables::*;
use crate::loader_state::LoaderState;
use std::collections::VecDeque;

/// A function of the module: `int_func_start` at `start`, its entry label op at `start + 1`,
/// `int_func_end` at `end`. Its labels are `func_label`, `entry_label`, then those of its body
/// up to `last_label` (labels are taken in increasing order only).
struct MapProofFunction {
    start: usize,
    end: usize,
    func_label: u64,
    entry_label: u64,
    last_label: u64,
    arity: u16,
    /// Called only by local calls of this module instance at its entry label.
    closed: bool,
    has_try: bool,
    /// Builds a fresh map ([`MapRole::Origin`]).
    origin: bool,
    /// Updates a map held in a register ([`MapRole::Candidate`]).
    candidate: bool,
    /// Branches to a label outside its own: [`MapProofModule::open_strays`] finds which.
    strays: bool,
}

/// What the analysis of a function under given parameter proofs yields.
#[derive(Default)]
struct Outcome {
    /// `(function, parameter)` a local call does not pass owned.
    clears: Vec<(usize, usize)>,
    /// The stream positions of the updates that may write in place.
    marks: Vec<usize>,
}

/// The parts of a function's analysis that do not depend on the parameter proofs.
struct MapProofBody {
    effects: Vec<Effect>,
    /// Successors: `Some(i)` an instruction of this function, `None` the func_info label
    /// (function_clause reads the arguments).
    succs: Vec<Succs>,
    /// Live registers before each instruction; empty when the function is not analysed.
    live: Vec<Regs>,
    /// It names only registers below `REGS` and branches only to its own labels.
    valid: bool,
}

impl MapProofBody {
    fn unanalysed() -> Self {
        Self {
            effects: Vec::new(),
            succs: Vec::new(),
            live: Vec::new(),
            valid: false,
        }
    }
}

/// A label of the module: its function and stream position (`FUNC_INFO` for a func_info
/// label), `UNREAD` when no instruction defines it.
#[derive(Clone, Copy)]
struct LabelAt {
    func: u32,
    pos: u32,
}

const UNREAD: u32 = u32::MAX;
const FUNC_INFO: u32 = u32::MAX;

/// The local calls among the functions, both ways: `edges[at[f]..at[f + 1]]`.
struct CallTable {
    at: Vec<u32>,
    edges: Vec<u32>,
}

impl CallTable {
    fn of(&self, f: usize) -> impl Iterator<Item = usize> + '_ {
        self.edges[self.at[f] as usize..self.at[f + 1] as usize]
            .iter()
            .map(|&g| g as usize)
    }

    fn is_empty(&self, f: usize) -> bool {
        self.at[f] == self.at[f + 1]
    }

    /// The table of `(from, to)` edges, given sorted by `from`, with `count` functions.
    fn from_sorted(count: usize, edges: impl Iterator<Item = (u32, u32)> + Clone) -> Self {
        let mut at = vec![0u32; count + 1];
        edges
            .clone()
            .for_each(|(from, _)| at[from as usize + 1] += 1);
        for f in 0..count {
            at[f + 1] += at[f];
        }
        Self {
            at,
            edges: edges.map(|(_, to)| to).collect(),
        }
    }

    /// The same edges reversed.
    fn reversed(&self, count: usize) -> Self {
        let mut at = vec![0u32; count + 1];
        self.edges.iter().for_each(|&f| at[f as usize + 1] += 1);
        for f in 0..count {
            at[f + 1] += at[f];
        }
        let mut edges = vec![0u32; self.edges.len()];
        let mut fill = at.clone();
        for g in 0..count {
            for f in self.of(g) {
                edges[fill[f] as usize] = g as u32;
                fill[f] += 1;
            }
        }
        Self { at, edges }
    }
}

/// The module the proof runs on.
pub(super) struct MapProofModule<'s> {
    stream: &'s MapProofStream,
    functions: Vec<MapProofFunction>,
    callees: CallTable,
    labels: Vec<LabelAt>,
}

/// The branch targets among `args`, as `(least, greatest)` other than `func_label`.
#[inline(always)]
fn branches(args: &[BeamOpArg], func_label: u64, bounds: &mut (u64, u64)) {
    for arg in args {
        if arg.ty == TAG_F && arg.val != func_label {
            bounds.0 = bounds.0.min(arg.val);
            bounds.1 = bounds.1.max(arg.val);
        }
    }
}

/// The instructions that never branch: a label operand of theirs is a value.
fn never_branches(op: i32) -> bool {
    matches!(
        op,
        GENOP_LINE_1
            | GENOP_MOVE_2
            | GENOP_TEST_HEAP_2
            | GENOP_GET_TUPLE_ELEMENT_3
            | GENOP_PUT_LIST_3
            | GENOP_PUT_TUPLE2_2
            | GENOP_GET_LIST_3
            | GENOP_GET_HD_2
            | GENOP_GET_TL_2
            | GENOP_ALLOCATE_2
            | GENOP_ALLOCATE_HEAP_3
            | GENOP_DEALLOCATE_1
            | GENOP_INIT_YREGS_1
            | GENOP_SWAP_2
            | GENOP_TRIM_2
            | GENOP_RETURN_0
            | GENOP_EXECUTABLE_LINE_2
            | GENOP_CALL_EXT_2
            | GENOP_CALL_EXT_LAST_3
            | GENOP_CALL_EXT_ONLY_2
            | GENOP_SET_TUPLE_ELEMENT_3
            | GENOP_BIF0_2
            | GENOP_REMOVE_MESSAGE_0
            | GENOP_SEND_0
            | GENOP_TIMEOUT_0
    )
}

/// What [`MapProofModule::read_functions`] collects in one walk of the stream.
struct FunctionsRead {
    functions: Vec<MapProofFunction>,
    labels: Vec<LabelAt>,
    /// `(caller, label)` of every local call, in caller order.
    calls: Vec<(u32, u64)>,
}

impl<'s> MapProofModule<'s> {
    /// The functions, labels and local call graph of `stream`; `None` when the stream is not
    /// one the proof models (labels out of order, code outside a function, an `on_load`
    /// function, NIF stubs or debugger line instructions).
    pub(super) fn new(
        st: &LoaderState,
        stream: &'s MapProofStream,
        imports: MapProofImports,
    ) -> Option<Self> {
        let read = Self::read_functions(st, stream, imports)?;
        let mut module = MapProofModule {
            stream,
            functions: read.functions,
            callees: CallTable {
                at: Vec::new(),
                edges: Vec::new(),
            },
            labels: read.labels,
        };
        // Exported functions and funs are entered from outside the module.
        for entry in st.beam.exports.entries() {
            module.open_label(entry.label as u64);
        }
        for entry in st.beam.lambdas.entries() {
            module.open_label(entry.label as u64);
        }
        module.link_calls(&read.calls)?;
        module.open_strays()?;
        Some(module)
    }

    /// One walk of the stream: the functions with their labels, roles and branch bounds, and
    /// the local calls.
    fn read_functions(
        st: &LoaderState,
        stream: &MapProofStream,
        imports: MapProofImports,
    ) -> Option<FunctionsRead> {
        let mut labels = vec![
            LabelAt {
                func: UNREAD,
                pos: 0
            };
            st.beam.code.label_count as usize
        ];
        let mut functions: Vec<MapProofFunction> = Vec::new();
        let mut open: Option<MapProofFunction> = None;
        let mut calls = Vec::new();
        let mut max_label = 0;
        let mut bounds = (u64::MAX, 0);
        let mut define = |l: u64, at: LabelAt, max_label: &mut u64| -> Option<()> {
            let slot = labels.get_mut(l as usize)?;
            if l <= *max_label {
                return None;
            }
            *max_label = l;
            *slot = at;
            Some(())
        };
        for p in 0..stream.len() {
            let o = stream.instr(p);
            let f = functions.len() as u32;
            match o.op {
                GENOP_ON_LOAD_0 | GENOP_NIF_START_0 | GENOP_DEBUG_LINE_4 => return None,
                GENOP_INT_FUNC_START_5 => {
                    if open.is_some() || p + 1 >= stream.len() {
                        return None;
                    }
                    let entry = stream.instr(p + 1);
                    if entry.op != GENOP_LABEL_1 {
                        return None;
                    }
                    let func_label = o.a(0).val;
                    let at = LabelAt {
                        func: f,
                        pos: FUNC_INFO,
                    };
                    define(func_label, at, &mut max_label)?;
                    open = Some(MapProofFunction {
                        start: p,
                        end: p,
                        func_label,
                        entry_label: entry.a(0).val,
                        last_label: func_label,
                        arity: o.a(4).val.min(u64::from(u16::MAX)) as u16,
                        closed: true,
                        has_try: false,
                        origin: false,
                        candidate: false,
                        strays: false,
                    });
                    bounds = (u64::MAX, 0);
                    continue;
                }
                GENOP_INT_FUNC_END_2 => {
                    let mut func = open.take()?;
                    func.end = p;
                    func.strays = bounds.0 <= func.entry_label || bounds.1 > func.last_label;
                    functions.push(func);
                    continue;
                }
                _ => {}
            }
            let Some(func) = open.as_mut() else {
                if o.op == GENOP_LABEL_1 {
                    return None;
                }
                continue;
            };
            match map_role(st, o.op, o.args, imports) {
                Some(MapRole::Origin) => func.origin = true,
                Some(MapRole::Candidate) => func.candidate = true,
                None => {}
            }
            match o.op {
                GENOP_LABEL_1 => {
                    let l = o.a(0).val;
                    let at = LabelAt {
                        func: f,
                        pos: p as u32,
                    };
                    define(l, at, &mut max_label)?;
                    func.last_label = l;
                }
                op if never_branches(op) => {}
                GENOP_CALL_2 | GENOP_CALL_LAST_3 | GENOP_CALL_ONLY_2 => match label(o.a(1)) {
                    Some(l) => calls.push((f, l)),
                    None => branches(o.args, func.func_label, &mut bounds),
                },
                GENOP_TRY_2 | GENOP_CATCH_2 => {
                    func.has_try = true;
                    branches(o.args, func.func_label, &mut bounds);
                }
                _ => branches(o.args, func.func_label, &mut bounds),
            }
        }
        if open.is_some() {
            return None;
        }
        Some(FunctionsRead {
            functions,
            labels,
            calls,
        })
    }

    /// The call table of the local calls; a call of a label other than an entry label opens
    /// its function.
    fn link_calls(&mut self, calls: &[(u32, u64)]) -> Option<()> {
        let mut edges = Vec::with_capacity(calls.len());
        for &(g, l) in calls {
            let at = *self.labels.get(l as usize)?;
            if at.func == UNREAD {
                return None;
            }
            if l != self.functions[at.func as usize].entry_label {
                self.functions[at.func as usize].closed = false;
            }
            edges.push((g, at.func));
        }
        self.callees = CallTable::from_sorted(self.functions.len(), edges.into_iter());
        Some(())
    }

    /// A branch to a label of another function, or to its own entry label, opens that
    /// function.
    fn open_strays(&mut self) -> Option<()> {
        for g in 0..self.functions.len() {
            if !self.functions[g].strays {
                continue;
            }
            let func = &self.functions[g];
            let (from, to, func_label) = (func.start + 1, func.end, func.func_label);
            for p in from..to {
                let o = self.stream.instr(p);
                let call = matches!(o.op, GENOP_CALL_2 | GENOP_CALL_LAST_3 | GENOP_CALL_ONLY_2);
                for (i, &arg) in o.args.iter().enumerate() {
                    if arg.ty != TAG_F || arg.val == func_label || (call && i == 1) {
                        continue;
                    }
                    let at = *self.labels.get(arg.val as usize)?;
                    if at.func == UNREAD {
                        return None;
                    }
                    let f = at.func as usize;
                    if f != g || arg.val == self.functions[f].entry_label {
                        self.functions[f].closed = false;
                    }
                }
            }
        }
        Some(())
    }

    fn open_label(&mut self, l: u64) {
        if let Some(at) = self.labels.get(l as usize)
            && at.func != UNREAD
        {
            self.functions[at.func as usize].closed = false;
        }
    }

    /// The function and stream position of label `l` (`usize::MAX` for a func_info label).
    fn at(&self, l: u64) -> Option<(usize, usize)> {
        match *self.labels.get(l as usize)? {
            LabelAt { func: UNREAD, .. } => None,
            LabelAt {
                func,
                pos: FUNC_INFO,
            } => Some((func as usize, usize::MAX)),
            LabelAt { func, pos } => Some((func as usize, pos as usize)),
        }
    }

    /// The marked stream positions, sorted: the greatest fixpoint of the parameter proofs
    /// (`aa_fixpoint`) over the functions worth analysing.
    pub(super) fn solve(&self, st: &LoaderState) -> Vec<usize> {
        let callers = self.callees.reversed(self.functions.len());
        let reached = self.reached();
        let viable = self.viable(&callers);
        let analysed = self.analysed(&callers, &reached, &viable);
        if !(0..self.functions.len()).any(|f| analysed[f] && self.looping(f)) {
            return Vec::new();
        }
        let mut proofs = ParamProofs::new(self, &callers, &analysed);
        let outcomes = self.fixpoint(st, &analysed, &mut proofs);
        let mut marks = Vec::new();
        for (g, outcome) in outcomes.iter().enumerate() {
            if proofs.holds(self, &analysed, g)
                && let Some((entry, outcome)) = outcome
            {
                debug_assert_eq!(entry[..], *proofs.of(g));
                marks.extend_from_slice(&outcome.marks);
            }
        }
        marks.sort_unstable();
        marks
    }

    /// The functions that can hold an owned value: those that build a fresh map and those
    /// their local calls reach.
    fn reached(&self) -> Vec<bool> {
        let mut reached: Vec<bool> = self.functions.iter().map(|f| f.origin).collect();
        let mut work: Vec<usize> = (0..self.functions.len()).filter(|&f| reached[f]).collect();
        while let Some(g) = work.pop() {
            for f in self.callees.of(g) {
                if !reached[f] {
                    reached[f] = true;
                    work.push(f);
                }
            }
        }
        reached
    }

    /// A function holds an owned value only when it builds one, or when it is closed and
    /// every caller may pass it one: the fixpoint keeps no other function holding (a caller
    /// that does not hold clears every parameter it passes).
    fn viable(&self, callers: &CallTable) -> Vec<bool> {
        let mut viable: Vec<bool> = self
            .functions
            .iter()
            .enumerate()
            .map(|(f, func)| {
                !func.has_try
                    && (func.origin || (func.closed && func.arity > 0 && !callers.is_empty(f)))
            })
            .collect();
        let mut work: Vec<usize> = (0..self.functions.len()).collect();
        while let Some(f) = work.pop() {
            if viable[f] && !self.functions[f].origin && callers.of(f).any(|g| !viable[g]) {
                viable[f] = false;
                work.extend(self.callees.of(f));
            }
        }
        viable
    }

    /// A self-recursive loop that updates a register map: where a proof pays.
    fn looping(&self, f: usize) -> bool {
        self.functions[f].candidate && self.callees.of(f).any(|g| g == f)
    }

    /// The functions analysed: reached and viable loops and the viable functions that call
    /// them; any other update keeps the stock instruction.
    fn analysed(&self, callers: &CallTable, reached: &[bool], viable: &[bool]) -> Vec<bool> {
        let count = self.functions.len();
        let mut needs: Vec<bool> = (0..count).map(|f| viable[f] && self.looping(f)).collect();
        let mut work: Vec<usize> = (0..count).filter(|&f| needs[f]).collect();
        while let Some(f) = work.pop() {
            for g in callers.of(f) {
                if !needs[g] && viable[g] {
                    needs[g] = true;
                    work.push(g);
                }
            }
        }
        (0..count)
            .map(|g| reached[g] && needs[g] && viable[g])
            .collect()
    }

    /// The worklist fixpoint. A function's outcome depends only on its own parameter proofs,
    /// and a proof once cleared stays cleared: a worklist reaches the same greatest fixpoint
    /// as rounds over every function. A function is analysed again only when its proofs
    /// change, and its body is built only while it holds an owned value; callers, read first,
    /// usually clear a callee's proofs before it is reached. Returns each function's last
    /// outcome with the proofs it was computed under.
    fn fixpoint(
        &self,
        st: &LoaderState,
        analysed: &[bool],
        proofs: &mut ParamProofs,
    ) -> Vec<Option<(Vec<bool>, Outcome)>> {
        let count = self.functions.len();
        let mut bodies: Vec<Option<MapProofBody>> = (0..count).map(|_| None).collect();
        let mut memo: Vec<Option<(Vec<bool>, Outcome)>> = (0..count).map(|_| None).collect();
        let mut work = Worklist::new(analysed);
        while let Some(g) = work.pop() {
            if !proofs.holds(self, analysed, g) {
                for f in self.callees.of(g) {
                    let arity = usize::from(self.functions[f].arity);
                    if proofs.clear(f, 0..arity) && analysed[f] {
                        work.push(f);
                    }
                }
                continue;
            }
            let own = proofs.of(g);
            if memo[g].as_ref().is_none_or(|(e, _)| e[..] != *own) {
                let body = bodies[g].get_or_insert_with(|| self.body(st, g));
                memo[g] = Some((own.to_vec(), self.function(g, body, own)));
            }
            let (_, outcome) = memo[g].as_ref().expect("computed above");
            for &(f, param) in &outcome.clears {
                if proofs.clear(f, param..param + 1) && analysed[f] {
                    work.push(f);
                }
            }
        }
        memo
    }

    /// The effects, control flow and liveness of function `g`.
    fn body(&self, st: &LoaderState, g: usize) -> MapProofBody {
        let func = &self.functions[g];
        let base = func.start + 1;
        let small = |arg: &BeamOpArg| match arg.ty {
            TAG_X | TAG_Y => (arg.reg_index() as u64) < REGS,
            _ => true,
        };
        let frame = |o: MapProofInstr<'_>| match o.op {
            GENOP_ALLOCATE_2 | GENOP_ALLOCATE_HEAP_3 | GENOP_TRIM_2 => o.a(0).val < REGS,
            _ => true,
        };
        if u64::from(func.arity) >= REGS
            || (base..func.end)
                .map(|p| self.stream.instr(p))
                .any(|o| !frame(o) || !o.args.iter().all(small))
        {
            return MapProofBody::unanalysed();
        }
        if func.has_try || !(func.origin || (func.closed && func.arity > 0)) {
            return MapProofBody::unanalysed();
        }
        let effects: Vec<Effect> = (base..func.end)
            .map(|p| {
                let o = self.stream.instr(p);
                effect(st, o.op, o.args)
            })
            .collect();
        let n = effects.len();
        let mut succs: Vec<Succs> = Vec::with_capacity(n);
        for (i, e) in effects.iter().enumerate() {
            let mut s = Succs::new();
            if e.falls_through() && i + 1 < n {
                s.push(Some(i + 1));
            }
            for &l in e.targets() {
                match self.at(l) {
                    Some((f, usize::MAX)) if f == g => s.push(None),
                    Some((f, p)) if f == g => s.push(Some(p - base)),
                    _ => return MapProofBody::unanalysed(),
                }
            }
            succs.push(s);
        }
        let live = liveness(&effects, &succs, func.arity);
        MapProofBody {
            effects,
            succs,
            live,
            valid: true,
        }
    }

    /// Analyses function `g` under the parameter proofs `entry`: the parameters a call of `g`
    /// does not pass owned, and the stream positions of updates that may write in place.
    fn function(&self, g: usize, body: &MapProofBody, entry: &[bool]) -> Outcome {
        let func = &self.functions[g];
        let base = func.start + 1;
        let mut outcome = Outcome::default();
        if !body.valid {
            // Unanalysed: none of its calls passes a proof.
            for f in self.callees.of(g) {
                (0..self.functions[f].arity).for_each(|p| outcome.clears.push((f, p.into())));
            }
            return outcome;
        }
        let states = self.states(body, entry, base);
        let live = &body.live;
        let after = |i: usize| live.get(i + 1).copied().unwrap_or(Regs::EMPTY);
        for (i, e) in body.effects.iter().enumerate() {
            let Some(state) = &states[i] else { continue };
            match e {
                Effect::Call {
                    arity,
                    local: Some(l),
                    tail,
                    ..
                } => {
                    let Some((f, _)) = self.at(*l) else {
                        continue;
                    };
                    let live_after = if *tail { Regs::EMPTY } else { y_only(after(i)) };
                    for param in 0..usize::from(self.functions[f].arity) {
                        let owned = param < usize::from(*arity)
                            && state.get(param as Reg).is_some_and(|id| {
                                state.holders(id).all(|r| {
                                    r == param as Reg || (r >= *arity && !live_after.has(r))
                                })
                            });
                        if !owned {
                            outcome.clears.push((f, param));
                        }
                    }
                }
                Effect::PutMap { .. } if in_place(e, state, &after(i)) => {
                    outcome.marks.push(base + i);
                }
                _ => {}
            }
        }
        outcome
    }

    /// The forward dataflow of the owned registers through the body, from the parameter
    /// proofs `entry`: the state before each instruction, `None` where none reaches.
    fn states(&self, body: &MapProofBody, entry: &[bool], base: usize) -> Vec<Option<State>> {
        let (effects, succs, live) = (&body.effects, &body.succs, &body.live);
        let n = effects.len();
        let mut states: Vec<Option<State>> = vec![None; n];
        let mut start = State::default();
        for (i, &owned) in entry.iter().enumerate() {
            if owned {
                start.set(i as Reg, Some(param_id(i as u16)));
            }
        }
        states[0] = Some(start);
        let mut queue: VecDeque<usize> = VecDeque::from([0]);
        let mut queued = vec![false; n];
        queued[0] = true;
        while let Some(i) = queue.pop_front() {
            queued[i] = false;
            let state = states[i].clone().expect("a queued instruction has a state");
            let (fall, branch) = transfer(&effects[i], state, base + i, live, i);
            for (k, s) in succs[i].iter().enumerate() {
                let Some(t) = *s else { continue };
                let mut out = if k == 0 && effects[i].falls_through() && t == i + 1 {
                    fall.clone()
                } else {
                    branch.clone()
                };
                // A register dead at `t` is never read again: it neither aliases nor keeps
                // the value (SSA has no dead variables to merge, aa_merge_ss).
                out.retain(|r| live[t].has(r));
                let merged = match &states[t] {
                    Some(old) => old.meet(&out),
                    None => out,
                };
                if states[t].as_ref() != Some(&merged) {
                    states[t] = Some(merged);
                    if !queued[t] {
                        queued[t] = true;
                        queue.push_back(t);
                    }
                }
            }
        }
        states
    }
}

/// A FIFO of functions, each queued at most once at a time.
struct Worklist {
    queue: VecDeque<usize>,
    queued: Vec<bool>,
}

impl Worklist {
    /// The functions `start` selects, in order.
    fn new(start: &[bool]) -> Self {
        Self {
            queue: (0..start.len()).filter(|&f| start[f]).collect(),
            queued: start.to_vec(),
        }
    }

    fn push(&mut self, f: usize) {
        if !self.queued[f] {
            self.queued[f] = true;
            self.queue.push_back(f);
        }
    }

    fn pop(&mut self) -> Option<usize> {
        let f = self.queue.pop_front()?;
        self.queued[f] = false;
        Some(f)
    }
}

/// The parameter proofs of every function: `entry[param_at[f]..param_at[f + 1]]`. A
/// parameter starts owned when its function is closed and every caller is analysed.
struct ParamProofs {
    param_at: Vec<usize>,
    entry: Vec<bool>,
}

impl ParamProofs {
    fn new(module: &MapProofModule<'_>, callers: &CallTable, analysed: &[bool]) -> Self {
        let count = module.functions.len();
        let mut param_at = vec![0usize; count + 1];
        for f in 0..count {
            param_at[f + 1] = param_at[f] + usize::from(module.functions[f].arity);
        }
        let mut entry = vec![false; param_at[count]];
        for f in 0..count {
            let owned = module.functions[f].closed
                && !callers.is_empty(f)
                && callers.of(f).all(|g| analysed[g]);
            entry[param_at[f]..param_at[f + 1]].fill(owned);
        }
        Self { param_at, entry }
    }

    fn of(&self, f: usize) -> &[bool] {
        &self.entry[self.param_at[f]..self.param_at[f + 1]]
    }

    /// Clears `params` of function `f`; whether one was set.
    fn clear(&mut self, f: usize, params: std::ops::Range<usize>) -> bool {
        let at = self.param_at[f];
        let span = &mut self.entry[at + params.start..at + params.end];
        let changed = span.contains(&true);
        span.fill(false);
        changed
    }

    /// Function `g` is analysed and holds an owned value: it builds one or has an owned
    /// parameter.
    fn holds(&self, module: &MapProofModule<'_>, analysed: &[bool], g: usize) -> bool {
        analysed[g] && (module.functions[g].origin || self.of(g).contains(&true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smallvec::SmallVec;

    #[test]
    fn call_tables_reverse_their_edges() {
        let calls = CallTable::from_sorted(3, [(0, 1), (0, 2), (2, 2)].into_iter());
        assert_eq!(calls.of(0).collect::<SmallVec<[usize; 2]>>()[..], [1, 2]);
        let callers = calls.reversed(3);
        assert_eq!(callers.of(2).collect::<SmallVec<[usize; 2]>>()[..], [0, 2]);
        assert!(callers.is_empty(0));
    }
}
