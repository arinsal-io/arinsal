//! Beyond erts (docs/runtime/maps-in-place-update.md): the function-level linearity analysis
//! behind the per-process map token.
//!
//! One parameter is followed through one function, whatever map it holds at entry. It may
//! flow only through updates of itself, borrowing reads, moves, and:
//! - in a self-recursive function (a linear loop), to the same parameter of a tail self-call,
//!   to `return`, or as the last argument of a non-tail fun call whose fun is an unchanged
//!   parameter also held in a Y slot (a threading site), whose result takes its place (the
//!   token is cleared before the sites of a loop that may have made it itself, or whose
//!   sites call different funs);
//! - in a lambda (a linear fun, the parameter being the last user argument), to `return`.
//!
//! The result of a fun call is followed too, in a function that is no loop, when only moves
//! lead from the call to a tail call of another function of the module that passes it once
//! (an entry site, as `lists:foldl/3` calling the fun before `lists:foldl_1/3`): the call is a
//! threading site when that function turns out to be a linear loop in the parameter it is
//! passed, iterating the same fun ([`LinearModule::entry_site`]).
//!
//! It must never be held twice where it is read again, never be stored, passed elsewhere or
//! used by an instruction the analysis does not model. Then its updates are marked: at run
//! time they write in place only when their source is the process's token block
//! (`uniq_map`), else they run the stock update and make its fresh result the token. A loop's
//! `return` that may carry the block clears the token. A fun that returns it checks its
//! caller where an update makes the token: the copy is the token only when the fun returns to
//! a site whose fun slot holds this very lambda, and its return is the stock one. Nothing is
//! assumed about callers, so no fact crosses a function boundary.
// Port (of the analysis rules) of lib/compiler/src/beam_ssa_alias.erl (aa_is) and the register
// model of lib/compiler/src/beam_validator.erl (vi), OTP-29.1.1, as the module proof.

use super::MapProofCall;
use super::analysis::{REGS, Reg, Regs, Y0, in_place, liveness, step};
use super::effect::{Effect, effect};
use crate::beam_op::*;
use crate::erts_tables::*;
use crate::loader_state::LoaderState;

/// The generic operations of one function, as the reader put them in the chain.
#[derive(Default)]
pub(crate) struct FunctionOps {
    /// `(operation, opcode)`.
    ops: Vec<(OpId, i32)>,
}

impl FunctionOps {
    /// The operations of the chain from `first` to its end.
    pub(crate) fn read(&mut self, st: &LoaderState, first: OpId) {
        self.ops.clear();
        let mut cursor = Some(first);
        while let Some(id) = cursor {
            let o = st.ops.op(id);
            self.ops.push((id, o.op));
            cursor = o.next;
        }
    }

    /// The operation at `p`.
    pub(crate) fn id(&self, p: usize) -> OpId {
        self.ops[p].0
    }
}

/// The operations of one function with the chain they are in.
struct Func<'a> {
    st: &'a LoaderState,
    ops: &'a [(OpId, i32)],
}

impl Func<'_> {
    fn len(&self) -> usize {
        self.ops.len()
    }

    fn op(&self, p: usize) -> i32 {
        self.ops[p].1
    }

    fn args(&self, p: usize) -> &[BeamOpArg] {
        self.st.ops.op(self.ops[p].0).args()
    }
}

/// What the loader does with an operation of a linear function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mark {
    /// A token-checked update (the `inplace` hint).
    Update(usize),
    /// A token-checked update of a linear fun that returns the value, rewritten into its
    /// linear form with two more operands: the number of Y slots there (the return address of
    /// the fun is above them) and the lambda.
    FunUpdate(usize, u16, u32),
    /// A linear fun's `return` of the value: its updates check the fun's caller
    /// ([`Mark::FunUpdate`]); the return itself is the stock one, so nothing is written.
    ReturnLinear(usize),
    /// A threading site: `i_call_fun2_linear Tag Arity Func Slot`.
    Site(usize, u16),
    /// An entry site: `i_call_fun2_entry Tag Arity Func Slot Entry`, the fun call of a
    /// function that hands the fun's result on to a linear loop of the module. `.2`: its
    /// number among the entry sites of the function.
    Entry(usize, u16, u32),
    /// An instruction through which the value escapes (stored in a term, passed to a call or
    /// a BIF that may keep it, sent): `clear_uniq_map` is put before it, and the value is not
    /// followed after it.
    Clear(usize),
}

impl Mark {
    fn at(self) -> usize {
        match self {
            Mark::Update(p)
            | Mark::FunUpdate(p, ..)
            | Mark::ReturnLinear(p)
            | Mark::Site(p, _)
            | Mark::Entry(p, ..)
            | Mark::Clear(p) => p,
        }
    }
}

/// What a function is to the other functions of its module: a hand-off of an entry site is
/// good only when the function it calls is a linear loop in the argument it is passed, which
/// the loader knows once it has analysed that function (it may come later in the module, as a
/// label a branch refers to before it is defined). Nothing here crosses a module.
#[derive(Default)]
pub(crate) struct FunctionRole {
    /// A linear loop: its entry label, the parameter it is linear in, and the parameter its
    /// threading sites call when the token crosses them (`None`: it has no site, or the token
    /// is cleared before each).
    pub(crate) linear_loop: Option<(u64, u16, Option<u16>)>,
    /// The hand-offs of its entry sites: the number of the site among the function's, the
    /// label called, the argument that is the site's result, the arguments that hold its fun.
    pub(crate) handoffs: Vec<(u32, u64, u16, u32)>,
    /// The number of its entry sites.
    pub(crate) entries: u32,
}

/// The linear loops and the entry sites of a module, as its functions are analysed.
#[derive(Default)]
pub struct LinearModule {
    loops: Vec<(u64, u16, Option<u16>)>,
    handoffs: Vec<(u32, u64, u16, u32)>,
    entries: u32,
}

impl LinearModule {
    /// Adds the role of the function just analysed; its entry sites are numbered from the
    /// module's count before it.
    pub(crate) fn add(&mut self, role: &FunctionRole) {
        self.loops.extend(role.linear_loop);
        let base = self.entries;
        self.handoffs.extend(
            role.handoffs
                .iter()
                .map(|&(site, label, arg, funs)| (base + site, label, arg, funs)),
        );
        self.entries += role.entries;
    }

    /// The number the next entry site of the module gets.
    pub(crate) fn entries(&self) -> u32 {
        self.entries
    }

    /// Whether entry site `site` is a threading site, once every function of the module is
    /// analysed: each local call its result reaches calls a linear loop of the module, passes
    /// the result as the parameter that loop is linear in, and passes the site's fun as the
    /// parameter the loop's sites call.
    pub fn entry_site(&self, site: u32) -> bool {
        let mut handed = false;
        for &(_, label, arg, funs) in self.handoffs.iter().filter(|h| h.0 == site) {
            let Some(&(_, param, fun)) = self.loops.iter().find(|l| l.0 == label) else {
                return false;
            };
            if param != arg || fun.is_some_and(|p| funs & (1 << p) == 0) {
                return false;
            }
            handed = true;
        }
        handed
    }
}

/// Operations of `f` before the body: `int_func_start`.
const BASE: usize = 1;

/// A label number no label of the function has.
const NO_LABEL: u32 = u32::MAX;

/// A branch to the function's own label (`int_func_start`): the arguments are live there.
const ENTRY: u32 = u32::MAX;

/// The frame of an instruction no path reaches.
const NO_DEPTH: u16 = u16::MAX;

/// What [`Analysis::body`] found besides the instructions.
struct Shape {
    entry_label: u64,
    arity: u16,
    self_tail: bool,
    /// Some branch goes to an earlier instruction (a receive loop).
    back: bool,
}

/// A value followed through the function: one column of the states.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Col {
    /// Parameter `.0`, followed only to find the fun of a threading site. Where paths join
    /// holding it in different registers it is shared (`aa_merge_ss`): no register holds it.
    Param(u16),
    /// Parameter `.0` of a self-recursive function, the value of a linear loop.
    Loop(u16),
    /// The accumulator `.0` of a lambda, the value of a linear fun.
    Fun(u16),
    /// The map built from the empty map by the update at body position `.0`.
    Origin(u32),
    /// The result of the fun call at body position `.0` of a function that is no loop: the
    /// value of an entry site, followed to the local calls that hand it on (the hand-offs).
    Entry(u32),
}

/// How an instruction uses an analysed value, when its role allows it.
enum Use {
    /// Not at all, or as the rules allow without a mark of its own.
    Plain,
    /// A threading site whose fun is parameter `.1`, also in Y slot `.0`.
    Site(u16, u16),
    /// An escape: the token is cleared before it.
    Clear,
    /// A tail self-call passing an origin in the registers `.0`: plain when they are exactly
    /// the parameter the function is a linear loop in, else an escape.
    Tail(Regs),
    /// A hand-off: a tail call of the function at label `.0` that passes the result of an
    /// entry site once, as argument `.1`.
    Handoff(u64, u16),
    /// The value is used where the analysis cannot follow it: not linear.
    Fail,
}

/// The analysis of one function at a time, its buffers reused for every function of a module.
///
/// Every followed value has its own column of register sets, one per instruction: the
/// registers that hold it there. The transfer of one value through an instruction depends
/// only on its own holders (`analysis::step`), so one fixpoint over all columns gives each
/// value the states its own analysis would; the parameters of a loop are the candidates of
/// one fixpoint, and a column that fails stops being followed while the others go on.
pub(crate) struct Analysis {
    /// What the proof knows of each import of the module.
    imports: Vec<Option<MapProofCall>>,
    /// The lambdas of the module by their label: `(label, index)`, sorted.
    lambdas: Vec<(u64, u32)>,
    /// The body position of each label of the function, by its number from the function's
    /// first label (`int_func_start`'s), [`NO_LABEL`] for a number no label of it has.
    labels: Vec<u32>,
    /// The instructions of the body but those that do nothing to the registers or the
    /// control flow (`label`, `line`, `test_heap`): a branch to a label goes to the
    /// instruction after it. `pos[i]`: the position of instruction `i` in the function.
    effects: Vec<Effect>,
    pos: Vec<u32>,
    /// The labels each instruction may branch to, `raw[at[i]..at[i + 1]]`.
    raw: Vec<u64>,
    /// `fall[i]`: instruction `i` falls through to `i + 1`.
    fall: Vec<bool>,
    /// The branch targets of `i`: `to[at[i]..at[i + 1]]`, [`ENTRY`] for the function label.
    at: Vec<u32>,
    to: Vec<u32>,
    live: Vec<Regs>,
    /// The number of Y slots before each instruction ([`NO_DEPTH`]: not reached), of
    /// [`Analysis::depths`].
    depth: Vec<u16>,
    /// Before each instruction, the registers whose value may reach the source of an update
    /// (or the last argument of a fun call), and in a loop those whose value may reach the
    /// fun of a fun call.
    need: Vec<[Regs; 2]>,
    /// The instructions a branch reaches: their `states` are set.
    queued: Vec<bool>,
    cols: Vec<Col>,
    failed: Vec<bool>,
    /// The holders of column `c` before instruction `i`, a branch target:
    /// `states[i * cols.len() + c]`.
    states: Vec<Regs>,
    /// The holders before the instruction being visited, and out of it.
    cur: Vec<Regs>,
    fall_out: Vec<Regs>,
    branch_out: Vec<Regs>,
    /// `(column, position, slot, the column of the fun)`.
    sites: Vec<(u16, u32, u16, u16)>,
    clears: Vec<(u16, u32)>,
    tails: Vec<(u16, u32, Regs)>,
    /// The fun calls whose result is followed: `(column, position, slot, the column of the
    /// fun)`, and the local calls their results reach: `(column, position, label, argument,
    /// the arguments that hold the fun)`.
    entries: Vec<(u16, u32, u16, u16)>,
    handoffs: Vec<(u16, u32, u64, u16, Regs)>,
    /// Of [`Analysis::column_marks`]: the token is cleared before the sites of the column.
    site_clears: bool,
    /// What the function is to the other functions of the module, of the last
    /// [`linear_function`].
    pub(crate) role: FunctionRole,
    /// Of the last pass: the updates and `return`s of each column, the `return`s of loops and
    /// origins, and at each tail self-call the parameter columns that hold their parameter's
    /// register.
    updates: Vec<(u16, Mark)>,
    ends: Vec<(u16, u32)>,
    self_calls: Vec<(u32, u64)>,
    run: Vec<u32>,
    /// Of [`Analysis::site_candidate`]: the branches of the function, the paths still to
    /// walk, the labels walked with the register that held the value.
    branches: Vec<(u64, u32)>,
    walk: Vec<(u32, Reg)>,
    seen: Vec<(u32, Reg)>,
    found: Vec<Mark>,
    marks: Vec<Mark>,
}

impl Analysis {
    pub(crate) fn new(st: &LoaderState) -> Analysis {
        let mut lambdas: Vec<(u64, u32)> = (st.beam.lambdas.entries().iter())
            .enumerate()
            .map(|(index, e)| (e.label as u64, index as u32))
            .collect();
        lambdas.sort_unstable();
        Analysis {
            imports: super::import_calls(st),
            lambdas,
            labels: Vec::new(),
            effects: Vec::new(),
            pos: Vec::new(),
            raw: Vec::new(),
            fall: Vec::new(),
            at: Vec::new(),
            to: Vec::new(),
            live: Vec::new(),
            depth: Vec::new(),
            need: Vec::new(),
            queued: Vec::new(),
            cols: Vec::new(),
            failed: Vec::new(),
            states: Vec::new(),
            cur: Vec::new(),
            fall_out: Vec::new(),
            branch_out: Vec::new(),
            sites: Vec::new(),
            clears: Vec::new(),
            tails: Vec::new(),
            entries: Vec::new(),
            handoffs: Vec::new(),
            site_clears: false,
            role: FunctionRole::default(),
            updates: Vec::new(),
            ends: Vec::new(),
            self_calls: Vec::new(),
            run: Vec::new(),
            branches: Vec::new(),
            walk: Vec::new(),
            seen: Vec::new(),
            found: Vec::new(),
            marks: Vec::new(),
        }
    }

    /// The buffers for a function of `AHEAD_CAP` operations, so that none grows while the
    /// module's functions are analysed.
    fn reserve(&mut self) {
        const N: usize = super::AHEAD_CAP;
        self.effects.reserve(N);
        self.pos.reserve(N);
        self.fall.reserve(N);
        self.at.reserve(N + 1);
        self.raw.reserve(N);
        self.to.reserve(N);
        self.labels.reserve(N);
        self.live.reserve(N);
        self.need.reserve(N);
        self.queued.reserve(N);
        self.states.reserve(4 * N);
    }

    /// Whether the import operand `import` is `maps:put/3` or `maps:update/3`.
    pub(crate) fn map_update(&self, import: BeamOpArg) -> bool {
        super::imported_call(&self.imports, import) == Some(MapProofCall::Update)
    }

    /// Whether a fun call of `f` may be a threading site: its last argument may be a
    /// parameter. Walking back from the call along every path to it, following the moves
    /// that copied the argument: at the function entry it is a parameter when it is one of
    /// the argument registers. A label is reached by the instruction before it, when that one
    /// falls through, and by each branch to it; a branch other than a test, a select or a
    /// jump may change the registers on its way, so there it may be anything. Defined by any
    /// other instruction, or ended by a call, it is a value that is no parameter on that path.
    fn site_candidate(&mut self, st: &LoaderState, f: &Func, arity: u16) -> bool {
        self.branches.clear();
        // A label walked with a register, for any call, reached no parameter.
        self.seen.clear();
        for p in BASE..f.len() {
            let passed = match f.op(p) {
                GENOP_CALL_FUN_1 => f.args(p)[0].val,
                GENOP_CALL_FUN2_3 => f.args(p)[1].val,
                _ => continue,
            };
            if passed == 0 || passed >= REGS {
                continue;
            }
            self.walk.clear();
            self.walk.push((p as u32, (passed - 1) as Reg));
            while let Some((from, reg)) = self.walk.pop() {
                if self.reaches_parameter(st, f, arity, from as usize, reg) {
                    return true;
                }
            }
        }
        false
    }

    /// One path of [`Analysis::site_candidate`]: back from instruction `q` with the value in
    /// `held`. The other paths at a label are put in `walk`.
    fn reaches_parameter(
        &mut self,
        st: &LoaderState,
        f: &Func,
        arity: u16,
        mut q: usize,
        mut held: Reg,
    ) -> bool {
        let small = |arg: &BeamOpArg| match arg.ty {
            TAG_X | TAG_Y => (arg.reg_index() as u64) < REGS,
            _ => true,
        };
        // The path came through a label: the instruction before it must fall through.
        let mut label = false;
        loop {
            q -= 1;
            if q == BASE {
                return held < arity;
            }
            if !f.args(q).iter().all(small) {
                return true;
            }
            if f.op(q) == GENOP_LABEL_1 {
                label = true;
                if self.seen.contains(&(q as u32, held)) {
                    return false;
                }
                self.seen.push((q as u32, held));
                if self.branches.is_empty() {
                    self.find_branches(f);
                }
                let label = f.args(q)[0].val;
                for b in 0..self.branches.len() {
                    let (l, from) = self.branches[b];
                    if l != label {
                        continue;
                    }
                    let from = from as usize;
                    self.raw.clear();
                    let e = effect(st, &self.imports, f.op(from), f.args(from), &mut self.raw);
                    if !matches!(e, Effect::Test(_) | Effect::Jump) {
                        return true;
                    }
                    self.walk.push((from as u32, held));
                }
                continue;
            }
            self.raw.clear();
            let e = effect(st, &self.imports, f.op(q), f.args(q), &mut self.raw);
            if std::mem::take(&mut label) && !e.falls_through() {
                return false;
            }
            match e {
                Effect::Move(src, dst) if dst == held => match src {
                    Some(r) => held = r,
                    None => return false,
                },
                Effect::Swap(x, y) if x == held => held = y,
                Effect::Swap(x, y) if y == held => held = x,
                Effect::Bif { dst: Some(d), .. } | Effect::Construct(_, d) if d == held => {
                    return false;
                }
                Effect::GetElements(_, defs) | Effect::Extract(_, defs) | Effect::InitY(defs)
                    if defs.has(held) =>
                {
                    return false;
                }
                Effect::Call { .. } | Effect::CallFun { .. } | Effect::ScheduleOut { .. }
                    if held < Y0 =>
                {
                    return false;
                }
                Effect::Frame if held >= Y0 => return false,
                Effect::Trim(k) if held >= Y0 => held += k,
                Effect::PutMap { .. }
                | Effect::Unmodelled
                | Effect::Jump
                | Effect::Exit(_)
                | Effect::Call { tail: true, .. } => return true,
                _ => {}
            }
        }
    }

    /// The branches of `f` into `branches`: `(label, instruction)`.
    fn find_branches(&mut self, f: &Func) {
        for p in BASE + 1..f.len() - 1 {
            if f.op(p) == GENOP_LABEL_1 {
                continue;
            }
            for a in f.args(p) {
                if a.ty == TAG_F {
                    self.branches.push((a.val, p as u32));
                }
            }
        }
    }

    /// The body of `f` (`int_func_start`, entry label, ..., `int_func_end`) into `effects`
    /// and the control flow, `None` when the analysis does not model it.
    fn body(&mut self, st: &LoaderState, f: &Func) -> Option<Shape> {
        let n = f.len();
        if n < 3 || f.op(0) != GENOP_INT_FUNC_START_5 || f.op(n - 1) != GENOP_INT_FUNC_END_2 {
            return None;
        }
        let start = f.args(0);
        let func_label = start[0].val;
        let arity = start[4].val;
        if arity == 0 || arity >= REGS || f.op(1) != GENOP_LABEL_1 {
            return None;
        }
        let entry_label = f.args(1)[0].val;
        let small = |arg: &BeamOpArg| match arg.ty {
            TAG_X | TAG_Y => (arg.reg_index() as u64) < REGS,
            _ => true,
        };
        if self.effects.capacity() == 0 {
            // Once per module: a function has at most `AHEAD_CAP` operations.
            self.reserve();
        }
        self.labels.clear();
        let mut last_label = 0;
        self.effects.clear();
        self.pos.clear();
        self.raw.clear();
        self.fall.clear();
        self.at.clear();
        let mut self_tail = false;
        for p in BASE..n - 1 {
            let (op, args) = (f.op(p), f.args(p));
            match op {
                GENOP_TRY_2 | GENOP_CATCH_2 | GENOP_DEBUG_LINE_4 => return None,
                GENOP_ALLOCATE_2 | GENOP_ALLOCATE_HEAP_3 | GENOP_TRIM_2 if args[0].val >= REGS => {
                    return None;
                }
                GENOP_LABEL_1 => {
                    // The labels of a function are numbered upward from its first.
                    let k = args[0].val.checked_sub(func_label)? as usize;
                    if k >= self.labels.len() {
                        self.labels.resize(k + 1, NO_LABEL);
                    }
                    self.labels[k] = self.effects.len() as u32;
                    last_label = self.labels[k];
                    continue;
                }
                GENOP_LINE_1 | GENOP_EXECUTABLE_LINE_2 | GENOP_TEST_HEAP_2 => continue,
                _ => {}
            }
            if !args.iter().all(small) {
                return None;
            }
            self.at.push(self.raw.len() as u32);
            let e = effect(st, &self.imports, op, args, &mut self.raw);
            if let Effect::Call {
                local: Some(l),
                tail: true,
                ..
            } = e
            {
                self_tail |= l == entry_label;
            }
            self.fall.push(e.falls_through());
            self.effects.push(e);
            self.pos.push(p as u32);
        }
        // A label last in the body: the branches to it go to an instruction that leaves.
        if last_label as usize == self.effects.len() {
            self.at.push(self.raw.len() as u32);
            self.fall.push(false);
            self.effects.push(Effect::Nop);
            self.pos.push((n - 2) as u32);
        }
        // The last instruction falls through to `int_func_end`, out of the body (the entry
        // label makes the body non-empty).
        let count = self.effects.len();
        self.fall[count - 1] = false;
        self.at.push(self.raw.len() as u32);
        self.to.clear();
        let mut back = false;
        for i in 0..count {
            for j in self.at[i]..self.at[i + 1] {
                let l = self.raw[j as usize];
                if l == func_label {
                    self.to.push(ENTRY);
                    continue;
                }
                let t = *self.labels.get(l.checked_sub(func_label)? as usize)?;
                if t == NO_LABEL {
                    return None;
                }
                back |= t as usize <= i;
                self.to.push(t);
            }
        }
        Some(Shape {
            entry_label,
            arity: arity as u16,
            self_tail,
            back,
        })
    }

    /// The registers before each instruction whose value may reach the source of a map
    /// update or, with `site`, the last argument of a fun call (`need`), and, with `site`,
    /// those whose value may reach the fun of a fun call (`funs`): backward to a fixpoint,
    /// with the moves and definitions of [`step`] and none of its conditions. The holders a
    /// column has are subsets of the registers its value may be in, so a value that is in none
    /// of these at its start has no mark.
    fn need(&mut self, site: bool, back: bool) {
        if site {
            self.need_sets::<true>(back);
        } else {
            self.need_sets::<false>(back);
        }
    }

    fn need_sets<const SITE: bool>(&mut self, back: bool) {
        let n = self.effects.len();
        self.need.clear();
        self.need.resize(n, [Regs::EMPTY; 2]);
        // Without a branch back, one sweep reads every successor final.
        let mut changed = true;
        while changed {
            changed = false;
            for i in (0..n).rev() {
                let mut s = if self.fall[i] {
                    self.need[i + 1]
                } else {
                    [Regs::EMPTY; 2]
                };
                let e = &self.effects[i];
                if matches!(e, Effect::Unmodelled) {
                    s = [Regs::EMPTY; 2];
                } else {
                    before(e, &mut s[0]);
                    if SITE {
                        before(e, &mut s[1]);
                    }
                    match e {
                        Effect::CallFun { arity, func } if SITE => {
                            if *arity > 0 {
                                s[0].add(arity - 1);
                            }
                            if let Some(f) = func {
                                s[1].add(*f);
                            }
                        }
                        Effect::PutMap { src: Some(r), .. } => s[0].add(*r),
                        _ => {}
                    }
                    for &t in &self.to[self.at[i] as usize..self.at[i + 1] as usize] {
                        if t != ENTRY {
                            let t = self.need[t as usize];
                            s[0].union(&t[0]);
                            s[1].union(&t[1]);
                        }
                    }
                }
                if s != self.need[i] {
                    self.need[i] = s;
                    changed = back;
                }
            }
        }
    }

    /// Whether column `col`'s value may reach an update (or a site, or, as a parameter
    /// followed as a fun, the fun of a fun call), by [`Analysis::need`].
    fn reaches(&self, col: Col) -> bool {
        match col {
            Col::Param(p) => self.need[0][1].has(p),
            Col::Loop(k) | Col::Fun(k) => self.need[0][0].has(k),
            // Followed whenever a parameter may be the fun of a fun call.
            Col::Entry(_) => true,
            Col::Origin(i) => match self.effects[i as usize] {
                Effect::PutMap { dst, .. } => {
                    self.fall[i as usize] && self.need[i as usize + 1][0].has(dst)
                }
                _ => false,
            },
        }
    }

    /// The fixpoint of every column, forward from the entry, in passes over the instructions
    /// in their order: the state is carried along the fall-through and joined at each branch
    /// target with the states the branches to it bring. Without a branch back, one pass
    /// visits each instruction once, after all its predecessors; with one, passes repeat
    /// until no branch back changes a state. The marks are those of the last pass.
    fn analyse(&mut self, f: &Func, shape: &Shape) {
        let n = self.effects.len();
        let w = self.cols.len();
        self.states.clear();
        self.states.resize(n * w, Regs::EMPTY);
        self.queued.clear();
        self.queued.resize(n, false);
        self.failed.clear();
        self.failed.resize(w, false);
        self.cur.clear();
        self.cur.resize(w, Regs::EMPTY);
        self.fall_out.clear();
        self.fall_out.resize(w, Regs::EMPTY);
        self.branch_out.clear();
        self.branch_out.resize(w, Regs::EMPTY);
        self.sites.clear();
        self.clears.clear();
        self.tails.clear();
        self.entries.clear();
        self.handoffs.clear();
        for (c, col) in self.cols.iter().enumerate() {
            self.states[c] = match *col {
                Col::Param(k) | Col::Loop(k) | Col::Fun(k) => Regs::only(k),
                Col::Origin(_) | Col::Entry(_) => Regs::EMPTY,
            };
        }
        self.queued[0] = true;
        loop {
            self.updates.clear();
            self.ends.clear();
            self.self_calls.clear();
            let mut reached = true;
            let mut again = false;
            for i in 0..n {
                // The state before `i`: the fall-through's, joined with the branches'.
                let live = self.live[i];
                if self.queued[i] {
                    if reached && i > 0 {
                        self.join(i, true);
                    }
                    let row = &self.states[i * w..(i + 1) * w];
                    self.cur.copy_from_slice(row);
                } else if !reached {
                    continue;
                } else if i > 0 {
                    for h in &mut self.cur {
                        h.0 &= live.0;
                    }
                }
                self.visit(f, shape, i);
                for j in self.at[i]..self.at[i + 1] {
                    let t = self.to[j as usize];
                    if t != ENTRY && self.join(t as usize, false) && t as usize <= i {
                        again = true;
                    }
                }
                std::mem::swap(&mut self.cur, &mut self.fall_out);
                reached = self.fall[i];
            }
            if !again {
                break;
            }
        }
        // Each site's fun is the same parameter, unchanged, at every self tail call.
        for &(c, _, _, fun) in &self.sites {
            if self
                .self_calls
                .iter()
                .any(|&(_, held)| held & (1 << fun) == 0)
            {
                self.failed[usize::from(c)] = true;
            }
        }
    }

    /// Instruction `i` in state `cur`: the uses, recorded, and the states out of it into
    /// `fall_out` and `branch_out`.
    fn visit(&mut self, f: &Func, shape: &Shape, i: usize) {
        let w = self.cols.len();
        let e = &self.effects[i];
        let after = self.live.get(i + 1).copied().unwrap_or(Regs::EMPTY);
        let at = i as u32;
        let pos = self.pos[i] as usize;
        if let Effect::Call {
            local: Some(l),
            tail: true,
            ..
        } = e
            && *l == shape.entry_label
        {
            let mut held = 0u64;
            for (c, col) in self.cols.iter().enumerate() {
                if let Col::Param(p) = *col
                    && self.cur[c].has(p)
                {
                    held |= 1 << c;
                }
            }
            self.self_calls.push((at, held));
        }
        for c in 0..w {
            let h = self.cur[c];
            let col = self.cols[c];
            let birth = col == Col::Origin(at);
            let entry = col == Col::Entry(at);
            if self.failed[c] || (h.is_empty() && !birth && !entry) {
                self.fall_out[c] = Regs::EMPTY;
                self.branch_out[c] = Regs::EMPTY;
                continue;
            }
            let mut site = false;
            if entry {
                // The fun call whose result the column follows: an entry site when its fun is
                // an unchanged parameter also in a Y slot, as a threading site's. A path that
                // comes back to the call with the earlier result still held is not followed.
                let c16 = c as u16;
                let found = match e {
                    Effect::CallFun { func: Some(f), .. } if h.is_empty() => self
                        .cols
                        .iter()
                        .zip(&self.cur)
                        .position(|(&p, r)| matches!(p, Col::Param(_)) && r.has(*f))
                        .and_then(|fun| Some((self.cur[fun].ys().lowest()? - Y0, fun as u16))),
                    _ => None,
                };
                let Some((slot, fun)) = found else {
                    self.failed[c] = true;
                    self.fall_out[c] = Regs::EMPTY;
                    self.branch_out[c] = Regs::EMPTY;
                    continue;
                };
                match self.entries.iter().position(|s| s.0 == c16) {
                    Some(k) if self.entries[k] != (c16, at, slot, fun) => {
                        self.failed[c] = true;
                        self.fall_out[c] = Regs::EMPTY;
                        self.branch_out[c] = Regs::EMPTY;
                        continue;
                    }
                    Some(_) => {}
                    None => self.entries.push((c16, at, slot, fun)),
                }
                site = true;
            } else if !matches!(col, Col::Param(_)) {
                let c16 = c as u16;
                let usage = if h.is_empty() {
                    Use::Plain
                } else {
                    check(e, h, after, col, shape, &self.cols, &self.cur)
                };
                // The result of an entry site only moves, is read, and is handed on: its
                // function's code stays the stock code, so nothing may need a clear.
                let usage = match (col, usage, e) {
                    (Col::Entry(_), Use::Clear | Use::Tail(_), _) => Use::Fail,
                    (Col::Entry(_), Use::Plain, Effect::PutMap { src: Some(r), .. })
                        if h.has(*r) =>
                    {
                        Use::Fail
                    }
                    (Col::Entry(_), Use::Plain, Effect::Exit(_))
                        if h.has(0) && f.op(pos) == GENOP_RETURN_0 =>
                    {
                        Use::Fail
                    }
                    (_, usage, _) => usage,
                };
                match usage {
                    Use::Plain => match e {
                        Effect::PutMap { src: Some(r), .. } if h.has(*r) => {
                            self.updates.push((c16, Mark::Update(pos)));
                        }
                        // The origin: its stock update makes the fresh map the token.
                        Effect::PutMap { .. } if birth => {
                            self.updates.push((c16, Mark::Update(pos)));
                        }
                        Effect::Exit(_) if h.has(0) && f.op(pos) == GENOP_RETURN_0 => {
                            match col {
                                Col::Fun(_) => self.updates.push((c16, Mark::ReturnLinear(pos))),
                                // A loop hands the block to a caller nothing is proved about.
                                _ => self.ends.push((c16, at)),
                            }
                        }
                        _ => {}
                    },
                    Use::Site(slot, fun) => {
                        site = true;
                        if !self.sites.iter().any(|s| (s.0, s.1) == (c16, at)) {
                            self.sites.push((c16, at, slot, fun));
                        }
                    }
                    Use::Clear => {
                        if !self.clears.contains(&(c16, at)) {
                            self.clears.push((c16, at));
                        }
                    }
                    Use::Tail(passed) => {
                        if !self.tails.iter().any(|t| (t.0, t.1) == (c16, at)) {
                            self.tails.push((c16, at, passed));
                        }
                    }
                    Use::Handoff(label, arg) => {
                        // The arguments that hold the fun of the entry site.
                        let funs = match (e, self.entries.iter().find(|s| s.0 == c16)) {
                            (Effect::Call { arity, .. }, Some(s)) => {
                                Regs(self.cur[usize::from(s.3)].0 & Regs::args(*arity).0)
                            }
                            _ => Regs::EMPTY,
                        };
                        match self.handoffs.iter().position(|t| (t.0, t.1) == (c16, at)) {
                            Some(k) => self.handoffs[k] = (c16, at, label, arg, funs),
                            None => self.handoffs.push((c16, at, label, arg, funs)),
                        }
                    }
                    Use::Fail => {
                        self.failed[c] = true;
                        self.fall_out[c] = Regs::EMPTY;
                        self.branch_out[c] = Regs::EMPTY;
                        continue;
                    }
                }
            }
            let (mut fall, branch) = step(e, h, after, birth);
            // The fun's result is the value from here on.
            if site {
                fall.add(0);
            }
            self.fall_out[c] = fall;
            self.branch_out[c] = branch;
        }
    }

    /// Joins the states out of an instruction (`cur` on its fall-through, `branch_out` on its
    /// branches) into those before `t`: whether they changed.
    fn join(&mut self, t: usize, fall: bool) -> bool {
        let w = self.cols.len();
        let live = self.live[t];
        let out = if fall { &self.cur } else { &self.branch_out };
        let row = &mut self.states[t * w..(t + 1) * w];
        if !self.queued[t] {
            self.queued[t] = true;
            for (dst, o) in row.iter_mut().zip(out) {
                *dst = Regs(o.0 & live.0);
            }
            return true;
        }
        let mut changed = false;
        for c in 0..w {
            if self.failed[c] {
                continue;
            }
            let new = Regs(out[c].0 & live.0);
            if new == row[c] {
                continue;
            }
            match self.cols[c] {
                // The paths hold it in different registers: shared from here on.
                Col::Param(_) => {
                    if !row[c].is_empty() {
                        row[c] = Regs::EMPTY;
                        changed = true;
                    }
                }
                // Which register holds the value is unknown from here on: not linear.
                _ => self.failed[c] = true,
            }
        }
        changed
    }

    /// The number of Y slots before each instruction into `depth`, forward from the entry
    /// (`allocate`, `trim`, `deallocate`, as `beam_validator.erl` counts `numy`): a linear
    /// fun's update finds the return address of the fun above them. `false` when two paths
    /// reach an instruction with different frames, which the compiler never makes.
    fn depths(&mut self, f: &Func) -> bool {
        let n = self.effects.len();
        self.depth.clear();
        self.depth.resize(n, NO_DEPTH);
        self.depth[0] = 0;
        loop {
            let mut again = false;
            for i in 0..n {
                let d = self.depth[i];
                if d == NO_DEPTH {
                    continue;
                }
                let p = self.pos[i] as usize;
                let out = match f.op(p) {
                    GENOP_ALLOCATE_2
                    | GENOP_ALLOCATE_HEAP_3
                    | GENOP_ALLOCATE_ZERO_2
                    | GENOP_ALLOCATE_HEAP_ZERO_3 => f.args(p)[0].val as u16,
                    GENOP_DEALLOCATE_1 => 0,
                    GENOP_TRIM_2 => d.saturating_sub(f.args(p)[0].val as u16),
                    _ => d,
                };
                let fall = self.fall[i].then_some((i + 1, out));
                let branches = self.to[self.at[i] as usize..self.at[i + 1] as usize]
                    .iter()
                    .filter(|&&t| t != ENTRY)
                    .map(|&t| (t as usize, d));
                for (t, v) in fall.into_iter().chain(branches) {
                    if self.depth[t] == NO_DEPTH {
                        self.depth[t] = v;
                        again |= t <= i;
                    } else if self.depth[t] != v {
                        return false;
                    }
                }
            }
            if !again {
                return true;
            }
        }
    }

    /// The marks of column `c` into `found`, `false` when it is not linear. The tail
    /// self-calls of an origin are resolved with `linear_param`.
    fn column_marks(&mut self, f: &Func, c: usize, linear_param: Option<u16>) -> bool {
        self.found.clear();
        if self.failed[c] {
            return false;
        }
        let c16 = c as u16;
        self.run.clear();
        for &(cc, i, passed) in &self.tails {
            if cc == c16 && !linear_param.is_some_and(|k| passed == Regs::only(k)) {
                self.run.push(i);
            }
        }
        self.found.extend(
            self.updates
                .iter()
                .filter(|&&(cc, _)| cc == c16)
                .map(|&(_, m)| m),
        );
        self.found.extend(
            self.sites
                .iter()
                .filter(|s| s.0 == c16)
                .map(|&(_, i, slot, _)| Mark::Site(self.pos[i as usize] as usize, slot)),
        );
        // A clear goes before the run of constructions, moves and `deallocate` that leads to
        // its instruction: they run no code that reads the token, and the loader fuses them
        // with what follows (consecutive `put_list`s into `store_cons`/`append_cons`, on arm
        // `move_call_last` and `move_deallocate_return`), which an operation between them
        // would split.
        let (effects, pos) = (&self.effects, &self.pos);
        let run_start = |i: u32| {
            let mut i = i as usize;
            while i > 0
                && pos[i - 1] + 1 == pos[i]
                && (matches!(effects[i - 1], Effect::Construct(..) | Effect::Move(..))
                    || f.op(pos[i - 1] as usize) == GENOP_DEALLOCATE_1)
            {
                i -= 1;
            }
            i as u32
        };
        self.run.extend(
            self.clears
                .iter()
                .chain(&self.ends)
                .filter(|&&(cc, _)| cc == c16)
                .map(|&(_, i)| i),
        );
        // A site hands the value to a fun nothing is proved about before any check runs: the
        // token may cross it only as a linear fun's checked return made it, the fun slot
        // holding that very lambda, so only into a call of that same fun. A loop that updates
        // the value itself, or is passed a map it built, may have made the token itself, for
        // no fun; a loop whose sites call different funs hands one fun's token to another.
        // Then the token is cleared before each of its sites.
        let mut funs = self.sites.iter().filter(|s| s.0 == c16).map(|s| s.3);
        let one_fun = funs.next().is_none_or(|first| funs.all(|f| f == first));
        self.site_clears = !one_fun
            || self.updates.iter().any(|&(cc, _)| cc == c16)
            || self.cols.iter().any(|c| matches!(c, Col::Origin(_)));
        if self.site_clears {
            self.run.extend(
                self.sites
                    .iter()
                    .filter(|s| s.0 == c16)
                    .map(|&(_, i, _, _)| i),
            );
        }
        for i in &mut self.run {
            *i = run_start(*i);
        }
        self.run.sort_unstable();
        self.run.dedup();
        self.found.extend(
            self.run
                .iter()
                .map(|&i| Mark::Clear(pos[i as usize] as usize)),
        );
        true
    }
}

/// The registers before `e` whose value is in one of `s` after it, on its fall-through: the
/// moves and definitions of [`step`] backward.
fn before(e: &Effect, s: &mut Regs) {
    match e {
        Effect::Nop | Effect::Test(_) | Effect::Jump | Effect::Exit(_) | Effect::Unmodelled => {}
        Effect::Move(src, dst) => {
            let copied = s.has(*dst);
            s.remove(*dst);
            if let Some(r) = *src
                && copied
            {
                s.add(r);
            }
        }
        Effect::Swap(x, y) => {
            let (hx, hy) = (s.has(*x), s.has(*y));
            for (r, h) in [(*x, hy), (*y, hx)] {
                if h {
                    s.add(r);
                } else {
                    s.remove(r);
                }
            }
        }
        Effect::Bif { dst, .. } => {
            if let Some(d) = dst {
                s.remove(*d);
            }
        }
        Effect::GetElements(_, defs) | Effect::Extract(_, defs) | Effect::InitY(defs) => {
            s.0 &= !defs.0
        }
        Effect::Construct(_, dst) => s.remove(*dst),
        Effect::Frame => s.clear_y(),
        Effect::ScheduleOut { .. } | Effect::Call { .. } | Effect::CallFun { .. } => s.clear_x(),
        // Y register `r` after the trim is `r + k` before it.
        Effect::Trim(k) => {
            *s = s.untrim(*k);
        }
        Effect::PutMap { dst, call, .. } => {
            s.remove(*dst);
            if *call {
                s.clear_x();
            }
        }
    }
}

/// How instruction `e` uses value `col`, held by `h`, with `after` live after it; `row`: the
/// holders of every column of `cols` before it.
fn check(
    e: &Effect,
    h: Regs,
    after: Regs,
    col: Col,
    shape: &Shape,
    cols: &[Col],
    row: &[Regs],
) -> Use {
    // The value escapes: from here on another holder (a term, a callee, a receiver) may read
    // it. The transfer drops the value from every register, so nothing after is marked, and
    // the token is cleared before the escape: the block is never fresh again, so it can never
    // be the token again.
    match e {
        Effect::Bif {
            args,
            borrow: false,
            ..
        } if args.meets(h) => Use::Clear,
        Effect::Construct(uses, _) if uses.meets(h) => Use::Clear,
        Effect::Call {
            arity, local, tail, ..
        } => {
            let passed = Regs(h.0 & Regs::args(*arity).0);
            if passed.is_empty() {
                return Use::Plain;
            }
            if let (Col::Entry(_), Some(label)) = (col, *local) {
                // Handed on once, in a tail call of another function of the module: the
                // frame that held the result is gone.
                let once = passed.0.count_ones() == 1;
                return match passed.lowest() {
                    Some(arg) if once && *tail && label != shape.entry_label => {
                        Use::Handoff(label, arg)
                    }
                    _ => Use::Clear,
                };
            }
            if !(*tail && *local == Some(shape.entry_label)) {
                return Use::Clear;
            }
            // The next iteration takes the value as the parameter the function is a linear
            // loop in.
            match col {
                Col::Loop(k) if passed == Regs::only(k) => Use::Plain,
                Col::Origin(_) => Use::Tail(passed),
                _ => Use::Clear,
            }
        }
        Effect::CallFun { arity, func } => {
            if func.is_some_and(|f| h.has(f)) {
                return Use::Fail;
            }
            let passed = Regs(h.0 & Regs::args(*arity).0);
            if passed.is_empty() {
                return Use::Plain;
            }
            site(*arity, *func, h, after, col, cols, row).unwrap_or(Use::Clear)
        }
        Effect::PutMap { src, operands, .. } => match *src {
            // A marked update: its result becomes the value.
            Some(r) if h.has(r) && in_place(e, h, after) => Use::Plain,
            // The source stays live (or is stored in the result): the stock update may
            // return it unchanged, a second holder, so it escapes.
            Some(r) if h.has(r) => Use::Clear,
            // The value stored as a key or a value of another map.
            _ if operands.meets(h) => Use::Clear,
            _ => Use::Plain,
        },
        Effect::Unmodelled => Use::Fail,
        _ => Use::Plain,
    }
}

/// A threading site: a loop's fun call that passes the value once, as the last argument,
/// held by no Y slot read after the call, whose fun is a parameter of the loop other than
/// the value (a [`Col::Param`] column), also in a Y slot.
fn site(
    arity: u16,
    func: Option<Reg>,
    h: Regs,
    after: Regs,
    col: Col,
    cols: &[Col],
    row: &[Regs],
) -> Option<Use> {
    let Col::Loop(k) = col else { return None };
    // Passed once, as the last argument.
    if arity == 0 || h.0 & Regs::args(arity).0 != Regs::only(arity - 1).0 || h.ys().meets(after) {
        return None;
    }
    let func = func?;
    let fun = cols
        .iter()
        .zip(row)
        .position(|(&c, r)| matches!(c, Col::Param(p) if p != k) && r.has(func))?;
    let slot = row[fun].ys().lowest()?;
    Some(Use::Site(slot - Y0, fun as u16))
}

/// The marks of `f`: those of the parameter it is a linear loop or a linear fun in, and those
/// of each map it builds itself (an origin) that it handles linearly. `self_tail`: the reader
/// saw a tail call of the function's own entry; `map_update`: a map update.
pub(crate) fn linear_function<'a>(
    st: &LoaderState,
    f: &FunctionOps,
    self_tail: bool,
    map_update: bool,
    entry: bool,
    a: &'a mut Analysis,
) -> &'a [Mark] {
    a.marks.clear();
    a.role.linear_loop = None;
    a.role.handoffs.clear();
    a.role.entries = 0;
    let f = &Func { st, ops: &f.ops };
    let lambda = |label: u64| {
        let at = a.lambdas.binary_search_by_key(&label, |l| l.0).ok()?;
        let index = a.lambdas[at].1;
        let e = &st.beam.lambdas.entries()[index as usize];
        Some((index, e.arity, e.num_free))
    };
    let entry_label = match f.ops.get(1) {
        Some(&(_, GENOP_LABEL_1)) => f.args(1)[0].val,
        _ => return &a.marks,
    };
    let lambda = if self_tail { None } else { lambda(entry_label) };
    // A function with no role (not a loop, not a lambda, no map built from the empty map)
    // can have no marks: its body is not built.
    let origin = || {
        (BASE..f.len()).any(|p| {
            matches!(f.op(p), GENOP_PUT_MAP_ASSOC_5 | GENOP_PUT_MAP_EXACT_5)
                && super::empty_map_literal(st, f.args(p)[1])
        })
    };
    if !self_tail && lambda.is_none() && !entry && !origin() {
        return &a.marks;
    }
    // A loop with no map update can only have the marks of a threading site.
    if self_tail && !map_update && !a.site_candidate(st, f, f.args(0)[4].val as u16) {
        return &a.marks;
    }
    let Some(shape) = a.body(st, f) else {
        return &a.marks;
    };
    // The columns: a loop follows each parameter (and, where a fun is called, every
    // parameter again as the fun of a site); a lambda its accumulator, the last user
    // argument before the free variables; any function each map it builds from the empty map.
    // Only a value that may reach an update or a site can have a mark.
    let entry = entry && !shape.self_tail;
    a.need(shape.self_tail || entry, shape.back);
    a.cols.clear();
    if shape.self_tail {
        a.cols.extend((0..shape.arity).map(Col::Loop));
    } else if let Some((_, arity, num_free)) = lambda {
        let user = arity - num_free;
        if user >= 1 && arity as u16 == shape.arity {
            a.cols.push(Col::Fun((user - 1) as u16));
        }
    }
    for (i, e) in a.effects.iter().enumerate() {
        if matches!(
            e,
            Effect::PutMap {
                empty_source: true,
                ..
            }
        ) {
            a.cols.push(Col::Origin(i as u32));
        }
    }
    let mut cols = std::mem::take(&mut a.cols);
    cols.retain(|&c| a.reaches(c));
    a.cols = cols;
    // In a function that is no loop, the result of each fun call that only moves lead from to
    // a tail call of another function of the module, when a parameter may be the fun of a
    // fun call: followed to that call, which hands it on.
    if entry && a.need[0][1].meets(Regs::args(shape.arity)) {
        for (i, e) in a.effects.iter().enumerate() {
            if !matches!(e, Effect::CallFun { func: Some(_), .. }) {
                continue;
            }
            let next = a.effects[i + 1..]
                .iter()
                .find(|e| !matches!(e, Effect::Move(..)));
            if let Some(Effect::Call {
                local: Some(l),
                tail: true,
                ..
            }) = next
                && *l != shape.entry_label
            {
                a.cols.push(Col::Entry(i as u32));
            }
        }
    }
    if a.cols.is_empty() {
        return &a.marks;
    }
    if a.cols
        .iter()
        .any(|c| matches!(c, Col::Loop(_) | Col::Entry(_)))
    {
        let funs = (0..shape.arity).filter(|&p| a.need[0][1].has(p));
        a.cols.splice(0..0, funs.map(Col::Param));
    }
    let params = a
        .cols
        .iter()
        .take_while(|c| !matches!(c, Col::Origin(_) | Col::Entry(_)))
        .count();
    liveness(
        &a.effects,
        &a.fall,
        &a.at,
        &a.to,
        shape.arity,
        shape.back,
        &mut a.live,
    );
    a.analyse(f, &shape);
    // The parameter a self-recursive function is linear in: the first with an update or a
    // site. A tail self-call may pass an origin there.
    let mut linear_param = None;
    for c in 0..params {
        let col = a.cols[c];
        if matches!(col, Col::Param(_)) || !a.column_marks(f, c, None) {
            continue;
        }
        let found = match col {
            Col::Loop(_) => a
                .found
                .iter()
                .any(|m| matches!(m, Mark::Update(_) | Mark::Site(..))),
            _ => a.found.iter().any(|m| matches!(m, Mark::Update(_))),
        };
        if found {
            match col {
                Col::Loop(k) => {
                    linear_param = Some(k);
                    // What a hand-off into this loop must pass: the token crosses its sites
                    // only into calls of one parameter.
                    let fun = match a.sites.iter().find(|s| usize::from(s.0) == c) {
                        Some(s) if !a.site_clears => match a.cols[usize::from(s.3)] {
                            Col::Param(p) => Some(p),
                            _ => None,
                        },
                        _ => None,
                    };
                    a.role.linear_loop = Some((shape.entry_label, k, fun));
                }
                // Each update of a linear fun that returns the value checks the fun's caller
                // where it makes the token: it reads the fun's return address above the
                // frame. A fun that never returns the value (every exit clears) keeps the
                // token to itself, so its updates need no caller.
                Col::Fun(_) if a.found.iter().any(|m| matches!(m, Mark::ReturnLinear(..))) => {
                    let (index, ..) = lambda.expect("a linear fun is a lambda");
                    if !a.depths(f) {
                        continue;
                    }
                    for m in 0..a.found.len() {
                        if let Mark::Update(p) = a.found[m] {
                            let i = a.pos.partition_point(|&q| (q as usize) < p);
                            a.found[m] = Mark::FunUpdate(p, a.depth[i], index);
                        }
                    }
                }
                _ => {}
            }
            a.found.retain(|m| !matches!(m, Mark::ReturnLinear(..)));
            a.marks.append(&mut a.found);
            break;
        }
    }
    // Each map the function builds from the empty map: its first update makes the token, the
    // later ones write in place.
    for c in params..a.cols.len() {
        let at = match a.cols[c] {
            Col::Origin(at) => at,
            Col::Entry(_) => {
                // An entry site: the result of the fun call reaches a hand-off and nothing
                // that would need a clear (such a use fails the column).
                let c16 = c as u16;
                let site = a.entries.iter().find(|s| s.0 == c16).copied();
                if let Some((_, i, slot, _)) = site
                    && !a.failed[c]
                    && a.handoffs.iter().any(|h| h.0 == c16)
                {
                    let n = a.role.entries;
                    a.role.entries += 1;
                    for &(_, _, label, arg, funs) in a.handoffs.iter().filter(|h| h.0 == c16) {
                        a.role.handoffs.push((n, label, arg, funs.0 as u32));
                    }
                    a.marks
                        .push(Mark::Entry(a.pos[i as usize] as usize, slot, n));
                }
                continue;
            }
            _ => continue,
        };
        if a.column_marks(f, c, linear_param)
            && a.found
                .iter()
                .any(|m| matches!(m, Mark::Update(p) if *p != a.pos[at as usize] as usize))
        {
            a.marks.append(&mut a.found);
        }
    }
    a.marks.sort_unstable_by_key(|m| m.at());
    a.marks.dedup();
    &a.marks
}

/// Puts operation `new` in the chain just before the operation at `p`: after the operation
/// before it and whatever was put there already (the body starts at `BASE`, so there is one).
fn insert_before(st: &mut LoaderState, f: &FunctionOps, p: usize, new: OpId) {
    let mut before = f.id(p - 1);
    while let Some(next) = st.ops.op(before).next
        && next != f.id(p)
    {
        before = next;
    }
    st.ops.op_mut(new).next = Some(f.id(p));
    st.ops.op_mut(before).next = Some(new);
}

/// Applies `mark` to the chain: a hint, or the operation rewritten into its linear form.
/// `entries`: the number of entry sites of the module's functions before this one.
pub(crate) fn apply_mark(st: &mut LoaderState, f: &FunctionOps, mark: Mark, entries: u32) {
    match mark {
        Mark::Update(p) => st.ops.op_mut(f.id(p)).inplace = true,
        Mark::Clear(p) => {
            let clear = st.new_op(GENOP_CLEAR_UNIQ_MAP_0, 0);
            insert_before(st, f, p, clear);
        }
        Mark::FunUpdate(p, frame, lambda) => {
            // `put_map_assoc Fail Src Dst Live Size Rest` → `i_put_map_assoc_linear Frame
            // Lambda Fail Src Dst Live Size Rest` (and `put_map_exact`, `call_ext Arity Bif`
            // alike): the update with its frame and lambda as operands, as `update_record`
            // carries its hint.
            let o = st.ops.op_mut(f.id(p));
            o.op = match o.op {
                GENOP_PUT_MAP_ASSOC_5 => GENOP_I_PUT_MAP_ASSOC_LINEAR_7,
                GENOP_PUT_MAP_EXACT_5 => GENOP_I_PUT_MAP_EXACT_LINEAR_7,
                op => {
                    debug_assert_eq!(op, GENOP_CALL_EXT_2, "an update the analysis marks");
                    GENOP_I_CALL_EXT_LINEAR_4
                }
            };
            o.prepend(&[
                BeamOpArg::new(TAG_U, u64::from(frame)),
                BeamOpArg::new(TAG_U, u64::from(lambda)),
            ]);
        }
        Mark::ReturnLinear(..) => unreachable!("a linear return writes nothing"),
        Mark::Entry(p, slot, n) => {
            // `call_fun Arity` → `i_call_fun_entry Arity Slot Entry`, `call_fun2 Tag Arity
            // Func` → `i_call_fun2_entry Tag Arity Func Slot Entry`: the stock instruction
            // with the fun's Y slot and the number of the entry site in the module.
            let entry = u64::from(entries + n);
            let o = st.ops.op_mut(f.id(p));
            let (op, at) = if o.op == GENOP_CALL_FUN_1 {
                (GENOP_I_CALL_FUN_ENTRY_3, 1)
            } else {
                (GENOP_I_CALL_FUN2_ENTRY_5, 3)
            };
            o.op = op;
            o.set_arity(at + 2);
            o.set_a(at, BeamOpArg::new(TAG_U, u64::from(slot)));
            o.set_a(at + 1, BeamOpArg::new(TAG_U, entry));
        }
        Mark::Site(p, slot) => {
            // `call_fun Arity` → `i_call_fun_linear Arity Slot`, `call_fun2 Tag Arity Func` →
            // `i_call_fun2_linear Tag Arity Func Slot`: the stock instruction erts loads, with
            // the fun's Y slot.
            let o = st.ops.op_mut(f.id(p));
            let (op, at) = if o.op == GENOP_CALL_FUN_1 {
                (GENOP_I_CALL_FUN_LINEAR_2, 1)
            } else {
                (GENOP_I_CALL_FUN2_LINEAR_4, 3)
            };
            o.op = op;
            o.set_arity(at + 1);
            o.set_a(at, BeamOpArg::new(TAG_U, u64::from(slot)));
        }
    }
}

#[cfg(test)]
mod tests;
