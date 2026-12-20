//! Beyond erts: the register facts of the map ownership proof, their transfer through one
//! instruction, and the liveness of the registers (`beam_ssa_alias.erl` `aa_is`,
//! `aa_merge_ss`; `beam_validator.erl` register model).
// Port (of the analysis rules) of lib/compiler/src/beam_ssa_alias.erl (aa_is, aa_merge_ss)
// and lib/compiler/src/beam_validator.erl (trim, prune_x_regs), OTP-29.1.1.

use super::effect::Effect;
use crate::beam_op::*;

/// X registers are `0..32`, Y registers `32..64`: a function that names a register beyond
/// (or has a larger frame or arity) is not analysed.
pub(super) type Reg = u16;
pub(super) const REGS: u64 = 32;
pub(super) const Y0: Reg = REGS as Reg;
/// The bits of a register set, and of its X or Y half.
type Bits = u64;
type Half = u32;
const X_MASK: Bits = Half::MAX as Bits;

/// A set of registers.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct Regs(pub(super) Bits);

impl Regs {
    pub(super) const EMPTY: Regs = Regs(0);
    pub(super) const ALL: Regs = Regs(Bits::MAX);

    pub(super) fn only(r: Reg) -> Regs {
        Regs(1 << r)
    }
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
    pub(super) fn meets(self, other: Regs) -> bool {
        self.0 & other.0 != 0
    }
    pub(super) fn is_empty(self) -> bool {
        self.0 == 0
    }
    pub(super) fn clear_x(&mut self) {
        self.0 &= !X_MASK;
    }
    pub(super) fn clear_y(&mut self) {
        self.0 &= X_MASK;
    }
    /// The X registers `0..arity`.
    pub(super) fn args(arity: u16) -> Regs {
        Regs(X_MASK >> (REGS as u16 - arity.min(REGS as u16)))
    }
    /// The registers among `args`.
    pub(super) fn of(args: &[BeamOpArg]) -> Regs {
        let mut set = Regs::EMPTY;
        args.iter().filter_map(|&a| reg(a)).for_each(|r| set.add(r));
        set
    }
    /// The Y registers renumbered by `trim k`: `r + k` before is `r` after.
    pub(super) fn trim(self, k: u16) -> Regs {
        let y = ((self.0 >> Y0) as Half)
            .checked_shr(u32::from(k))
            .unwrap_or(0);
        Regs((self.0 & X_MASK) | (Bits::from(y) << Y0))
    }
    /// The Y registers renumbered backward through `trim k`: `r` after is `r + k` before.
    pub(super) fn untrim(self, k: u16) -> Regs {
        let y = ((self.0 >> Y0) as Half)
            .checked_shl(u32::from(k))
            .unwrap_or(0);
        Regs((self.0 & X_MASK) | (Bits::from(y) << Y0))
    }
    pub(super) fn lowest(self) -> Option<Reg> {
        (self.0 != 0).then(|| self.0.trailing_zeros() as Reg)
    }
    pub(super) fn ys(self) -> Regs {
        Regs(self.0 & !X_MASK)
    }
}

pub(super) fn reg(arg: BeamOpArg) -> Option<Reg> {
    match arg.ty {
        TAG_X => Some(arg.reg_index() as Reg),
        TAG_Y => Some(Y0 + arg.reg_index() as Reg),
        TAG_R => Some(0),
        _ => None,
    }
}

/// The registers that hold one value after instruction `e`, from `h` before it: on the
/// fall-through and on the branches. `after`: the registers live after `e`; `birth`: `e` is
/// the update of the empty map that creates the value. A value is shared from where it is
/// stored in a term, passed to a call or a BIF that may keep it, or used by an unmodelled
/// instruction: it is held by no register from there on (`aa_is`).
pub(super) fn step(e: &Effect, h: Regs, after: Regs, birth: bool) -> (Regs, Regs) {
    let mut s = h;
    match e {
        Effect::Nop | Effect::Test(_) | Effect::Jump | Effect::Exit(_) => {}
        Effect::Move(src, dst) => {
            if src.is_some_and(|r| h.has(r)) {
                s.add(*dst);
            } else {
                s.remove(*dst);
            }
        }
        Effect::Swap(x, y) => {
            for (to, from) in [(*x, *y), (*y, *x)] {
                if h.has(from) {
                    s.add(to);
                } else {
                    s.remove(to);
                }
            }
        }
        Effect::Bif {
            args, dst, borrow, ..
        } => {
            if !borrow && args.meets(h) {
                s = Regs::EMPTY;
            }
            if let Some(d) = dst {
                s.remove(*d);
            }
            // A BIF that may keep an argument has kept it whether it fails or not.
            return (s, if *borrow { h } else { s });
        }
        Effect::GetElements(_, defs) | Effect::Extract(_, defs) | Effect::InitY(defs) => {
            s.0 &= !defs.0;
        }
        Effect::Construct(uses, dst) => {
            if uses.meets(h) {
                s = Regs::EMPTY;
            }
            s.remove(*dst);
        }
        Effect::Frame => s.clear_y(),
        Effect::ScheduleOut { .. } => {
            s.clear_x();
            return (s, s);
        }
        Effect::Trim(k) => s = h.trim(*k),
        Effect::Call { arity, .. } | Effect::CallFun { arity, .. } => {
            if h.meets(Regs::args(*arity)) {
                s = Regs::EMPTY;
            }
            s.clear_x();
        }
        Effect::PutMap {
            src,
            dst,
            operands,
            call,
            ..
        } => {
            // Keys and values are stored in the result: shared from now on. An owned source
            // becomes the result; any other is shared (the stock update may return it).
            if operands.meets(h) {
                s = Regs::EMPTY;
            } else if src.is_some_and(|r| h.has(r)) {
                s = if in_place(e, h, after) {
                    Regs::only(*dst)
                } else {
                    Regs::EMPTY
                };
            } else {
                s.remove(*dst);
            }
            if birth {
                s.add(*dst);
            }
            if *call {
                s.0 &= !X_MASK | (1 << *dst);
            }
        }
        Effect::Unmodelled => return (Regs::EMPTY, Regs::EMPTY),
    }
    (s, h)
}

/// Whether the update `e` may write its source, held by `h`, in place with `after` live after
/// it: no key or value is the source, and no other register that holds the source is read
/// again (the destination is overwritten).
pub(super) fn in_place(e: &Effect, h: Regs, after: Regs) -> bool {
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
    src.is_some_and(|r| h.has(r)) && !operands.meets(h) && h.0 & after.0 & !(1 << *dst) == 0
}

/// Live registers before each instruction (backward, to a fixpoint). `fall[i]`: `i` falls
/// through to `i + 1`; `to[at[i]..at[i + 1]]`: its branch targets, `ENTRY` for the function's
/// own label, where the arguments are live; `back`: some branch goes backward.
pub(super) fn liveness(
    effects: &[Effect],
    fall: &[bool],
    at: &[u32],
    to: &[u32],
    arity: u16,
    back: bool,
    live: &mut Vec<Regs>,
) {
    let n = effects.len();
    live.clear();
    live.resize(n, Regs::EMPTY);
    let args = Regs::args(arity);
    // Without a branch back, one sweep reads every successor final.
    let mut changed = true;
    while changed {
        changed = false;
        for i in (0..n).rev() {
            let next = if fall[i] { live[i + 1] } else { Regs::EMPTY };
            let mut branch = Regs::EMPTY;
            for &t in &to[at[i] as usize..at[i + 1] as usize] {
                branch.union(&live.get(t as usize).copied().unwrap_or(args));
            }
            let new = live_in(&effects[i], next, branch);
            if new != live[i] {
                live[i] = new;
                changed = back;
            }
        }
    }
}

fn live_in(e: &Effect, mut fall: Regs, branch: Regs) -> Regs {
    let uses = match e {
        Effect::Nop | Effect::Jump => Regs::EMPTY,
        Effect::Frame => {
            fall.clear_y();
            Regs::EMPTY
        }
        Effect::Move(src, dst) => {
            fall.remove(*dst);
            src.map_or(Regs::EMPTY, Regs::only)
        }
        Effect::Swap(x, y) => {
            fall.add(*x);
            fall.add(*y);
            Regs::EMPTY
        }
        Effect::Test(uses) | Effect::Exit(uses) => *uses,
        Effect::Bif { args, dst, .. } => {
            if let Some(d) = dst {
                fall.remove(*d);
            }
            *args
        }
        Effect::GetElements(uses, defs) | Effect::Extract(uses, defs) => {
            fall.0 &= !defs.0;
            *uses
        }
        Effect::Construct(uses, dst) => {
            fall.remove(*dst);
            *uses
        }
        Effect::Trim(k) => {
            // Y register `r` after the trim is `r + k` before it.
            fall = fall.untrim(*k);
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
            fall.union(&Regs::args(*arity));
            Regs::EMPTY
        }
        Effect::CallFun { arity, func } => {
            fall.clear_x();
            fall.union(&Regs::args(*arity));
            if let Some(f) = func {
                fall.add(*f);
            }
            Regs::EMPTY
        }
        Effect::PutMap {
            src, dst, operands, ..
        } => {
            fall.remove(*dst);
            if let Some(r) = *src {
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
        Effect::Unmodelled => return Regs::ALL,
    };
    fall.union(&uses);
    fall.union(&branch);
    fall
}
