//! Beyond erts: the register facts of the map ownership proof, their transfer through one
//! instruction, and the liveness of the registers (`beam_ssa_alias.erl` `aa_is`,
//! `aa_merge_ss`; `beam_validator.erl` register model).
// Port (of the analysis rules) of lib/compiler/src/beam_ssa_alias.erl (aa_is, aa_merge_ss)
// and lib/compiler/src/beam_validator.erl (trim, prune_x_regs), OTP-29.1.1.

use super::effect::Effect;
use crate::beam_op::*;
use smallvec::SmallVec;

/// X registers are `0..64`, Y registers `64..128`: a function that names a register beyond
/// (or has a larger frame or arity) is not analysed.
pub(super) type Reg = u16;
pub(super) const REGS: u64 = 64;
pub(super) const Y0: Reg = REGS as Reg;
const X_MASK: u128 = u64::MAX as u128;

/// The labels of one instruction, inline.
pub(super) type LabelList = SmallVec<[u64; 2]>;
pub(super) type Succs = SmallVec<[Option<usize>; 2]>;

/// A set of registers.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Regs(pub(super) u128);

impl Regs {
    pub(super) const EMPTY: Regs = Regs(0);
    pub(super) const ALL: Regs = Regs(u128::MAX);

    pub(super) fn has(&self, r: Reg) -> bool {
        self.0 & (1 << r) != 0
    }
    pub(super) fn add(&mut self, r: Reg) {
        self.0 |= 1 << r;
    }
    pub(super) fn remove(&mut self, r: Reg) {
        self.0 &= !(1 << r);
    }
    pub(super) fn union(&mut self, other: &Regs) {
        self.0 |= other.0;
    }
    pub(super) fn clear_x(&mut self) {
        self.0 &= !X_MASK;
    }
    fn clear_y(&mut self) {
        self.0 &= X_MASK;
    }
    /// The registers among `args`.
    pub(super) fn of(args: &[BeamOpArg]) -> Regs {
        let mut set = Regs::EMPTY;
        args.iter().filter_map(|&a| reg(a)).for_each(|r| set.add(r));
        set
    }
    pub(super) fn iter(self) -> impl Iterator<Item = Reg> {
        let mut bits = self.0;
        std::iter::from_fn(move || {
            (bits != 0).then(|| {
                let r = bits.trailing_zeros() as Reg;
                bits &= bits - 1;
                r
            })
        })
    }
}

/// The owned registers at one point: `(register, identity)`, sorted by register. A register
/// that is absent holds a value with no proof.
#[derive(Clone, PartialEq, Eq, Default)]
pub(super) struct State(SmallVec<[(Reg, u32); 6]>);

impl State {
    pub(super) fn get(&self, r: Reg) -> Option<u32> {
        self.0
            .binary_search_by_key(&r, |&(reg, _)| reg)
            .ok()
            .map(|i| self.0[i].1)
    }
    pub(super) fn set(&mut self, r: Reg, id: Option<u32>) {
        match (self.0.binary_search_by_key(&r, |&(reg, _)| reg), id) {
            (Ok(i), Some(id)) => self.0[i].1 = id,
            (Ok(i), None) => {
                self.0.remove(i);
            }
            (Err(i), Some(id)) => self.0.insert(i, (r, id)),
            (Err(_), None) => {}
        }
    }
    /// The value with identity `id` is shared from now on.
    pub(super) fn kill(&mut self, id: u32) {
        self.0.retain(|&mut (_, i)| i != id);
    }
    pub(super) fn kill_reg(&mut self, r: Reg) {
        if let Some(id) = self.get(r) {
            self.kill(id);
        }
    }
    pub(super) fn holders(&self, id: u32) -> impl Iterator<Item = Reg> + '_ {
        self.0
            .iter()
            .filter(move |&&(_, i)| i == id)
            .map(|&(r, _)| r)
    }
    pub(super) fn retain(&mut self, keep: impl Fn(Reg) -> bool) {
        self.0.retain(|&mut (r, _)| keep(r));
    }
    /// The meet of two paths: an identity survives only where both paths hold it in exactly
    /// the same registers (`aa_merge_ss`); otherwise its aliases differ and it is shared.
    pub(super) fn meet(&self, other: &State) -> State {
        if self.0 == other.0 {
            return self.clone();
        }
        let mut out = State::default();
        for &pair in &self.0 {
            if other.0.binary_search(&pair).is_ok() {
                out.0.push(pair);
            }
        }
        let differs = |id: u32| {
            let common = out.holders(id).count();
            self.holders(id).count() != common || other.holders(id).count() != common
        };
        let mut dropped: SmallVec<[u32; 4]> = SmallVec::new();
        for &(_, id) in &out.0 {
            if differs(id) {
                dropped.push(id);
            }
        }
        out.0.retain(|(_, id)| !dropped.contains(id));
        out
    }
}

/// The identity of parameter `i` at function entry, and of a value built at stream position
/// `p`.
pub(super) const fn param_id(i: u16) -> u32 {
    i as u32
}
const fn fresh_id(p: usize) -> u32 {
    REGS as u32 + p as u32
}

pub(super) fn reg(arg: BeamOpArg) -> Option<Reg> {
    match arg.ty {
        TAG_X => Some(arg.reg_index() as Reg),
        TAG_Y => Some(Y0 + arg.reg_index() as Reg),
        TAG_R => Some(0),
        _ => None,
    }
}

/// The states after instruction `i` at stream position `p`: on its fall-through, and on its
/// branches.
pub(super) fn transfer(
    e: &Effect,
    mut s: State,
    p: usize,
    live: &[Regs],
    i: usize,
) -> (State, State) {
    let branch = s.clone();
    match e {
        Effect::Nop | Effect::Test(..) | Effect::Jump(_) | Effect::Exit(_) => {}
        Effect::Move(src, dst) => {
            let id = reg(*src).and_then(|r| s.get(r));
            s.set(*dst, id);
        }
        Effect::Swap(x, y) => {
            let (a, b) = (s.get(*x), s.get(*y));
            s.set(*x, b);
            s.set(*y, a);
        }
        Effect::Bif {
            args, dst, borrow, ..
        } => {
            if !borrow {
                args.iter().for_each(|r| s.kill_reg(r));
            }
            if let Some(d) = dst {
                s.set(*d, None);
            }
        }
        Effect::GetElements(_, _, defs) | Effect::Extract(_, defs) => {
            defs.iter().for_each(|r| s.set(r, None));
        }
        Effect::Construct(uses, dst) => {
            uses.iter().for_each(|r| s.kill_reg(r));
            s.set(*dst, None);
        }
        Effect::Frame => s.retain(|r| r < Y0),
        Effect::ScheduleOut { .. } => s.retain(|r| r >= Y0),
        Effect::Trim(k) => {
            let k = *k;
            s.retain(|r| r < Y0 || r >= Y0 + k);
            for pair in &mut s.0 {
                if pair.0 >= Y0 {
                    pair.0 -= k;
                }
            }
        }
        Effect::InitY(ys) => ys.iter().for_each(|r| s.set(r, None)),
        Effect::Call { arity, fresh, .. } => {
            for r in 0..*arity {
                s.kill_reg(r);
            }
            s.retain(|r| r >= Y0);
            if *fresh {
                s.set(0, Some(fresh_id(p)));
            }
        }
        Effect::PutMap {
            src,
            dst,
            operands,
            empty_source,
            call,
            ..
        } => {
            let after = live.get(i + 1).copied().unwrap_or(Regs::EMPTY);
            let owned = !*empty_source && in_place(e, &s, &after);
            let source = reg(*src).and_then(|r| s.get(r));
            // Keys and values are stored in the result: shared from now on. None of them is
            // the source of an in-place update (`in_place`).
            operands.iter().for_each(|r| s.kill_reg(r));
            if *empty_source {
                s.set(*dst, Some(fresh_id(p)));
            } else if owned {
                let id = source.expect("an owned source");
                s.kill(id);
                s.set(*dst, Some(id));
            } else {
                if let Some(id) = source {
                    s.kill(id);
                }
                s.set(*dst, None);
            }
            if *call {
                s.retain(|r| r >= Y0 || r == *dst);
            }
        }
        Effect::Unmodelled(_) => s = State::default(),
    }
    let branch = if matches!(e, Effect::Unmodelled(_)) {
        State::default()
    } else if matches!(
        e,
        Effect::Bif { borrow: false, .. } | Effect::ScheduleOut { .. }
    ) {
        s.clone()
    } else {
        branch
    };
    (s, branch)
}

pub(super) fn y_only(mut r: Regs) -> Regs {
    r.clear_x();
    r
}

/// Whether the update `e` may write its source in place in state `s`, with `after` live after
/// it: the source is owned, no key or value is the source, and no other register that holds
/// the source is read again (the destination is overwritten).
pub(super) fn in_place(e: &Effect, s: &State, after: &Regs) -> bool {
    let Effect::PutMap {
        src,
        dst,
        operands,
        empty_source: false,
        ..
    } = e
    else {
        return false;
    };
    let Some(src_reg) = reg(*src) else {
        return false;
    };
    let Some(id) = s.get(src_reg) else {
        return false;
    };
    if operands.iter().any(|r| s.get(r) == Some(id)) {
        return false;
    }
    s.holders(id).all(|r| r == *dst || !after.has(r))
}

/// Live registers before each instruction (backward, to a fixpoint).
pub(super) fn liveness(effects: &[Effect], succs: &[Succs], arity: u16) -> Vec<Regs> {
    let n = effects.len();
    let mut live = vec![Regs::EMPTY; n];
    let mut args = Regs::EMPTY;
    for r in 0..arity {
        args.add(r);
    }
    let mut changed = true;
    while changed {
        changed = false;
        for i in (0..n).rev() {
            let e = &effects[i];
            let mut fall = Regs::EMPTY;
            let mut branch = Regs::EMPTY;
            for (k, s) in succs[i].iter().enumerate() {
                let set = match s {
                    Some(t) => live[*t],
                    None => args,
                };
                if k == 0 && e.falls_through() && *s == Some(i + 1) {
                    fall = set;
                } else {
                    branch.union(&set);
                }
            }
            let new = live_in(e, fall, branch);
            if new != live[i] {
                live[i] = new;
                changed = true;
            }
        }
    }
    live
}

fn live_in(e: &Effect, mut fall: Regs, branch: Regs) -> Regs {
    let uses = match e {
        Effect::Nop | Effect::Jump(_) | Effect::Frame => Regs::EMPTY,
        Effect::Move(src, dst) => {
            fall.remove(*dst);
            Regs::of(std::slice::from_ref(src))
        }
        Effect::Swap(x, y) => {
            fall.add(*x);
            fall.add(*y);
            Regs::EMPTY
        }
        Effect::Test(uses, _) | Effect::Exit(uses) => *uses,
        Effect::Bif { args, dst, .. } => {
            if let Some(d) = dst {
                fall.remove(*d);
            }
            *args
        }
        Effect::GetElements(_, uses, defs) | Effect::Extract(uses, defs) => {
            fall.0 &= !defs.0;
            *uses
        }
        Effect::Construct(uses, dst) => {
            fall.remove(*dst);
            *uses
        }
        Effect::Trim(k) => {
            // Y register `r` after the trim is `r + k` before it.
            let y = ((fall.0 >> Y0) as u64)
                .checked_shl(u32::from(*k))
                .unwrap_or(0);
            fall = Regs((fall.0 & X_MASK) | (u128::from(y) << Y0));
            Regs::EMPTY
        }
        Effect::InitY(ys) => {
            fall.0 &= !ys.0;
            Regs::EMPTY
        }
        Effect::Call { arity, tail, .. } => {
            if *tail {
                fall = Regs::EMPTY;
            } else {
                fall.clear_x();
            }
            for r in 0..*arity {
                fall.add(r);
            }
            Regs::EMPTY
        }
        Effect::PutMap {
            src, dst, operands, ..
        } => {
            fall.remove(*dst);
            if let Some(r) = reg(*src) {
                fall.add(r);
            }
            *operands
        }
        Effect::ScheduleOut { uses, .. } => {
            fall.union(&branch);
            fall.clear_x();
            fall.union(uses);
            return fall;
        }
        Effect::Unmodelled(_) => return Regs::ALL,
    };
    if matches!(e, Effect::Frame) {
        fall.clear_y();
    }
    fall.union(&uses);
    fall.union(&branch);
    fall
}
