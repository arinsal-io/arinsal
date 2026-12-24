//! Beyond erts: AArch64 entry, exit-stub and patch-word emitters for tier-2 regions, the arm
//! side of `x86/tier2_exit.rs`.
//!
//! A function's prologue is `str x30, [E, #-8]!; b .next; bl i_breakpoint_trampoline_shared;
//! .next:` (`emit_i_breakpoint_trampoline`). Linking a region stores `b region` over the
//! `b .next` word, the one word `erts_asm_bp_enable` rewrites: a call enters the region with
//! the frame the prologue's first word entered, exactly where the baseline body starts. Exit
//! stubs restore the baseline state and branch to the installed baseline address of the
//! instruction that ended the region through the region's own dispatch stubs.
// Anchors: erts/emulator/beam/jit/arm/beam_asm_module.cpp:231-255
// (emit_i_breakpoint_trampoline), erts/emulator/beam/jit/beam_asm.h:185-262
// (erts_asm_bp_enable, erts_asm_bp_set_flag), erts/emulator/beam/jit/arm/instr_common.cpp
// (emit_i_test_yield), OTP-29.1.1.

use arinsal_a64::enc::{Cond, Emitter, Gpr, Shift};

use super::beam_asm::{C_P, E, FCALLS, SUPER_TMP, TMP1, TMP2};
use super::beam_asm_global::GlobalLabels;
use super::module::BeamModuleAssembler;
use super::tier2_core::{Label, TAG_PRIMARY_LIST, Tier2Home, Tier2Loc, Tier2Operand};
use crate::common::args::{ArgExport, ArgLabel, ArgVal, ArgWord};
use crate::common::beam_asm_h::FUNC_INFO_BYTES;
use crate::common::process;
pub use crate::common::tier2::{
    Tier2CursorCommit, Tier2ElidedFrames, Tier2EntryTargets, Tier2ExitState, Tier2FrameCounts,
};

/// `HTOP` (x23), the young heap top.
const HTOP: Gpr = Gpr::x(23);
/// `active_code_ix` (x24).
const ACTIVE_CODE_IX: Gpr = Gpr::x(24);
/// The link register: `bl` writes the return address there and `ret` reads it.
const LR: Gpr = Gpr::x(30);
/// The caller-saved scratch of the frame rebuilds and the return loop: x0..x7 (`ARG1`..`ARG8`).
/// They run where every value is in its BEAM home, and no home is one of them (X0..X5 are
/// x25..x28, x15, x16).
const A: [Gpr; 8] = [
    Gpr::x(0),
    Gpr::x(1),
    Gpr::x(2),
    Gpr::x(3),
    Gpr::x(4),
    Gpr::x(5),
    Gpr::x(6),
    Gpr::x(7),
];

/// Reach of `B imm26` in bytes, used for the region's placement window.
// Port of erts/emulator/asmjit/arm/a64assembler.cpp (B imm26), OTP-29.1.1.
pub(crate) const TIER2_BRANCH_REACH: usize = 128 << 20;

/// `B target` encoded at `at`, or `None` when `target` lies beyond the reach of `B imm26`
/// (128 MiB either way).
// Port of erts/emulator/asmjit/arm/a64assembler.cpp (B imm26), OTP-29.1.1.
fn branch_word(at: usize, target: usize) -> Option<u32> {
    let delta = (target as i64).wrapping_sub(at as i64);
    debug_assert!(delta % 4 == 0, "branch between instruction words");
    let mut e = Emitter::new();
    e.b(i32::try_from(delta / 4).ok()?).ok()?;
    e.words.first().copied()
}

/// The prologue word linking a function to its tier-2 region: `b region_entry`, stored at
/// `branch` (the function's code + 4) over the erts word `b .next` (`0x14000002`). `None`
/// when the region lies beyond the branch's reach of the function: the region is not linked.
// Anchor: erts/emulator/beam/jit/beam_asm.h:185-202 (erts_asm_bp_enable: the branch word at
// `(Uint32 *)rw_p + 1`), OTP-29.1.1.
pub fn tier2_linked_prologue(branch: usize, region_entry: usize) -> Option<Tier2PatchWord> {
    branch_word(branch, region_entry)
}

/// A word the tier links or unlinks with one aligned store: the prologue's branch word, or a
/// resume point's word.
pub type Tier2PatchWord = u32;

/// Bytes from a function's `ErtsCodeInfo` to its prologue branch word: the `ErtsCodeInfo`,
/// then the `str x30` of emit_enter_erlang_frame.
// Port of erts/emulator/beam/jit/beam_asm.h:234-238 (`(Uint32 *)rw_p + 1` on AArch64),
// OTP-29.1.1.
pub const TIER2_PROLOGUE_WORD_OFFSET: usize = FUNC_INFO_BYTES + 4;

/// The word an unlink stores over a region resume point at `resume`: `b <continuation>` into the
/// baseline, the instruction the point stands for. `None` beyond the branch's reach; a region whose
/// resume points cannot reach the baseline is never linked.
// Anchor: erts/emulator/beam/jit/beam_asm.h:185-202 (erts_asm_bp_enable: one aligned word
// store patches running code), OTP-29.1.1.
pub fn tier2_resume_patch(resume: usize, continuation: usize) -> Option<Tier2PatchWord> {
    branch_word(resume, continuation)
}

/// Instructions the linked prologue runs beyond the baseline's: none, `b region` takes the
/// place of `b .next`.
pub const TIER2_LINKED_PROLOGUE_ADDED: u32 = 0;

impl BeamModuleAssembler {
    /// Emits a tier-2 IR region's function entry: binds `entry_label`. The prologue word
    /// before the linked branch entered the Erlang frame, so the region starts where the
    /// baseline body after `.next:` does. Reduction checks are emitted inside the IR by
    /// `IrOp::CheckYield`.
    ///
    /// Returns the instructions every entry adds to the baseline entry, for the install rule.
    // Anchor: erts/emulator/beam/jit/arm/beam_asm_module.cpp:231-255
    // (emit_i_breakpoint_trampoline: the body after the prologue), OTP-29.1.1.
    pub fn emit_tier2_ir_entry(
        &mut self,
        entry_label: ArgLabel,
        targets: Tier2EntryTargets,
    ) -> u32 {
        self.emit_aligned_label(entry_label, ArgVal::word(8).r#as());
        if targets.baseline_test_yield.is_some() && arinsal_alloc::erts_alcu_enable_code_atags() {
            // See emit_i_test_yield: `c_p->i` follows the code for allocation tags.
            self.code.emit(|e| {
                e.mov_const(TMP1, targets.baseline_body as u64)?;
                e.str_uoff(TMP1, C_P, process::I as u32)
            });
        }
        TIER2_LINKED_PROLOGUE_ADDED
    }

    /// Emits the `FCALLS` adjustment and the branch to `baseline_pc` at the tail of an
    /// out-of-line exit stub.
    pub fn emit_tier2_exit_tail(&mut self, baseline_pc: usize, fcalls_delta: i32) {
        let magnitude = u16::try_from(fcalls_delta.unsigned_abs())
            .expect("an FCALLS correction within an add immediate");
        if fcalls_delta > 0 {
            self.code
                .emit(|e| e.add_imm(FCALLS, FCALLS, magnitude, false));
        } else if fcalls_delta < 0 {
            self.code
                .emit(|e| e.sub_imm(FCALLS, FCALLS, magnitude, false));
        }
        self.fragment_branch(baseline_pc);
    }

    /// Emits the out-of-line exit stub of one exiting instruction: writes back exactly the BEAM
    /// X/Y registers the baseline expects at the re-execution point from the locations `state`
    /// names (values the region holds in registers or in other BEAM slots move by one parallel
    /// move), applies the `FCALLS` correction and branches to the baseline.
    ///
    /// `state.leave_frame` needs nothing here: the arm prologue enters the Erlang frame before
    /// the linked branch, so the region entry entered none ([`Self::emit_tier2_ir_entry`]) and
    /// the baseline `i_test_yield` expects the frame the prologue entered.
    // Anchor: V8 `maglev-code-generator.cc` (EmitDeopts: an eager deopt exit materializes the
    // frame state from the register snapshot of its node); reuses `emit_tier2_exit_tail`.
    pub fn emit_tier2_reexec_exit_stub(&mut self, stub: Label, state: &Tier2ExitState) {
        self.code.bind(stub);
        // The positions first: the moves may overwrite the slots the contexts are read from.
        for c in &state.cursors {
            self.emit_tier2_bs_cursor_commit_at(c.ctx, c.cursor, c.delta);
        }
        // The count clobbers only `TMP1` and `TMP2`, which no exit state holds.
        if let Some(counter) = state.trap_count {
            self.emit_tier2_trap_count(counter);
        }
        let moves: Vec<(Tier2Loc, Tier2Operand)> = state
            .slots
            .iter()
            .map(|&(home, src)| (Tier2Loc::Home(home), src))
            .collect();
        self.emit_tier2_parallel_moves(&moves);
        if let Some(frames) = state.elided {
            self.emit_tier2_rebuild_elided_frames(frames);
        }
        // The baseline enters here with these slots in machine registers (`reg_cache`). Last
        // register writes before the tail: the frame rebuild and the cursor commits above
        // overwrite the argument registers and `TMP1`.
        for &(home, id) in &state.cached {
            self.tier2_load_reg(Gpr::x(id), Tier2Operand::Home(home));
        }
        self.emit_tier2_exit_tail(state.baseline_pc, state.fcalls_delta);
    }

    /// `*counter += amount`: an elided-frame count. Clobbers `TMP2` and `SUPER_TMP`, so
    /// `amount` may be `TMP1`.
    fn tier2_exit_count_add(&mut self, counter: usize, amount: Gpr) {
        self.code.emit(|e| {
            e.mov_const(SUPER_TMP, counter as u64)?;
            e.ldr_uoff(TMP2, SUPER_TMP, 0)?;
            e.add_reg(TMP2, TMP2, amount, Shift::Lsl, 0)?;
            e.str_uoff(TMP2, SUPER_TMP, 0)
        });
    }

    /// The loop's entry: keeps the heap top, where its first cell will be.
    pub fn emit_tier2_cons_loop_enter(&mut self, frames: Tier2ElidedFrames) {
        self.tier2_store(Tier2Loc::Home(Tier2Home::X(frames.base_slot)), HTOP);
    }

    /// Turns the cells built since the loop's entry back into the erts frames they stand for and
    /// moves the heap top back to that entry: the state erts has after as many body self calls,
    /// where every frame is `{return address, y0 = head}` and the heap holds none of the list. The
    /// arm frame is the x86 one: the caller's `allocate 1` makes `y0`, the callee's prologue
    /// (`emit_enter_erlang_frame`) pushes the return address the `bl` left in `x30` below it.
    ///
    /// With `H0` the heap top at the loop's entry, `k` cells and `E0` the stack top, the cells
    /// are `[H0, H0 + 16k)` and the frames `[E0 - 16k, E0)`: element `j`'s `y0` at
    /// `E0 - 8 - 16j`, its return address at `E0 - 16 - 16j`. The two ranges can overlap (each
    /// element's `allocate` test only guarantees the frames fit, as in erts, where the cells
    /// do not exist yet), so the heads move in three passes, each of which never overwrites a
    /// word it has still to read:
    /// 1. heads upward into `[E0 - 8k, E0)`, last first (each goes to an address at or above
    ///    its own: `E0 - H0 >= 16k`);
    /// 2. that array reversed in place (head `j` at `E0 - 8 - 8j`);
    /// 3. frames from the deepest up: frame `j` writes below `E0 - 16j`, under every head
    ///    `j' < j` still to read.
    ///
    /// The stack pointer moves first, so the frames are never written below it. Clobbers
    /// x0..x6, `TMP2` and `SUPER_TMP`: every value is in its baseline slot by then.
    // Anchors: erts/emulator/beam/jit/arm/instr_call.cpp (emit_i_call: the `bl` whose return
    // address the callee's frame entry pushes), beam_asm.hpp (emit_enter_erlang_frame) and
    // instr_common.cpp (emit_allocate: `sub E`, the frame's slot), OTP-29.1.1.
    pub fn emit_tier2_rebuild_elided_frames(&mut self, frames: Tier2ElidedFrames) {
        let (done, heads_up, reverse, reversed, rebuild) = (
            self.code.new_label(),
            self.code.new_label(),
            self.code.new_label(),
            self.code.new_label(),
            self.code.new_label(),
        );
        let [h0, len, e0, dst, src, w1, w2, _] = A;
        // h0 = H0, len = 16k, e0 = E0.
        self.tier2_load_reg(h0, Tier2Operand::Home(Tier2Home::X(frames.base_slot)));
        self.code.emit(|e| e.subs_reg(len, HTOP, h0, Shift::Lsl, 0));
        self.code.b_cond(Cond::Eq, done);
        self.code.emit(|e| e.lsr_imm(dst, len, 4));
        self.tier2_exit_count_add(frames.counts.rebuilt, dst);
        self.code.emit(|e| {
            e.mov_reg(e0, E)?;
            e.sub_reg(E, E, len, Shift::Lsl, 0)?;
            // 1. dst = destination, src = source.
            e.sub_imm(dst, e0, 8, false)?;
            e.sub_imm(src, HTOP, 16, false)
        });
        self.code.bind(heads_up);
        self.code.emit(|e| {
            e.ldr_post(w1, src, -16)?;
            e.str_post(w1, dst, -8)?;
            e.cmp_reg(src, h0, Shift::Lsl, 0)
        });
        self.code.b_cond(Cond::Cs, heads_up);
        // 2. dst = low end, src = high end.
        self.code.emit(|e| {
            e.add_imm(dst, dst, 8, false)?;
            e.sub_imm(src, e0, 8, false)
        });
        self.code.bind(reverse);
        self.code.emit(|e| e.cmp_reg(dst, src, Shift::Lsl, 0));
        self.code.b_cond(Cond::Cs, reversed);
        self.code.emit(|e| {
            e.ldr_uoff(w1, dst, 0)?;
            e.ldr_uoff(w2, src, 0)?;
            e.str_post(w2, dst, 8)?;
            e.str_post(w1, src, -8)
        });
        self.code.b(reverse);
        self.code.bind(reversed);
        // 3. dst = head j (from E0 - 8k up), src = frame j's return address slot (from E up).
        self.code.emit(|e| {
            e.lsr_imm(len, len, 1)?;
            e.sub_reg(dst, e0, len, Shift::Lsl, 0)?;
            e.mov_reg(src, E)?;
            e.mov_const(w2, frames.return_address as u64)
        });
        self.code.bind(rebuild);
        self.code.emit(|e| {
            e.ldr_post(w1, dst, 8)?;
            e.stp_post(w2, w1, src, 16)?;
            e.cmp_reg(src, e0, Shift::Lsl, 0)
        });
        self.code.b_cond(Cond::Cc, rebuild);
        self.code.emit(|e| e.mov_reg(HTOP, h0));
        self.code.bind(done);
    }

    /// A base clause's `return v` inside a loop that builds a list front to back. erts returns
    /// through the `k` frames: the base clause's `return`, then per frame `test_heap 2, 1`,
    /// `put_list y0, x0`, `deallocate 1` and `return`, each `return` charging one reduction
    /// (`emit_dispatch_return`: `subs FCALLS, FCALLS, 1; b.mi dispatch_return`).
    ///
    /// Every one of those `test_heap`s decides as the first: per frame the heap grows by two
    /// words as the stack shrinks by two, so with the cells already on the heap and no frame on
    /// the stack the test is `HTOP + (1 + S_RESERVED) * 8 <= E`.
    /// - It passes and `FCALLS = F > k`: the list is complete. `v` closes the last cell, `k`
    ///   returns are charged here and the last return runs in
    ///   [`Self::emit_tier2_cons_frames_return`].
    /// - It passes and `F <= k`: erts makes `f = max(F, 0)` returns and the next one schedules
    ///   out with `k - f` frames left ([`Self::emit_tier2_cons_loop_partial_return`]).
    /// - It fails: erts collects at the first frame's `test_heap`. The frames are rebuilt with
    ///   `x0 = v` and returned through with erts' steps.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp (emit_return, emit_dispatch_return)
    // and instr_common.cpp (emit_gc_test), OTP-29.1.1.
    ///
    /// Every path ends in the region's one return loop, whose label this returns unbound: the
    /// caller binds it by emitting [`Self::emit_tier2_cons_frames_return`] right after.
    pub fn emit_tier2_cons_loop_return(
        &mut self,
        val: Tier2Operand,
        frames: Tier2ElidedFrames,
    ) -> Label {
        let (gc, partial, plain, ret_loop) = (
            self.code.new_label(),
            self.code.new_label(),
            self.code.new_label(),
            self.code.new_label(),
        );
        // Frames rebuilt here are returned by the return loop, also after a schedule-out (the
        // process resumes in it): they count as completed.
        let returned = Tier2ElidedFrames {
            counts: Tier2FrameCounts {
                rebuilt: frames.counts.kept,
                ..frames.counts
            },
            ..frames
        };
        // `val` is in no scratch register (the terminator declares `Tier2Clobber::SCRATCH`):
        // x0..x2, `TMP1` and `TMP2` are free. x1 = H0, `TMP1` = 16k (then k).
        let [x0, x1, x2, ..] = A;
        self.tier2_load_reg(x1, Tier2Operand::Home(Tier2Home::X(frames.base_slot)));
        self.code
            .emit(|e| e.subs_reg(TMP1, HTOP, x1, Shift::Lsl, 0));
        self.code.b_cond(Cond::Eq, plain);
        let bytes = (1 + arinsal_term::s_reserved() as u64) * 8;
        self.add(x0, HTOP, bytes);
        self.code.emit(|e| e.cmp_reg(x0, E, Shift::Lsl, 0));
        self.code.b_cond(Cond::Hi, gc);
        let k32 = Gpr::w(TMP1.number);
        self.code.emit(|e| {
            e.lsr_imm(TMP1, TMP1, 4)?;
            e.cmp_reg(FCALLS, k32, Shift::Lsl, 0)
        });
        self.code.b_cond(Cond::Le, partial);
        self.code
            .emit(|e| e.sub_reg(FCALLS, FCALLS, k32, Shift::Lsl, 0));
        // `TMP1` holds k.
        let v = match val {
            Tier2Operand::Immed(0) | Tier2Operand::Word(0) => Gpr::xzr(),
            _ => self.tier2_read_reg(val, x2),
        };
        self.code.emit(|e| {
            e.stur(v, HTOP, -8)?;
            e.add_imm(x0, x1, TAG_PRIMARY_LIST as u16, false)
        });
        self.tier2_exit_count_add(frames.counts.kept, TMP1);
        self.emit_tier2_move(Tier2Loc::Home(Tier2Home::X(0)), Tier2Operand::Reg(x0));
        self.code.b(ret_loop);
        self.code.bind(gc);
        self.emit_tier2_move(Tier2Loc::Home(Tier2Home::X(0)), val);
        self.emit_tier2_rebuild_elided_frames(returned);
        self.code.b(ret_loop);
        self.code.bind(partial);
        self.emit_tier2_move(Tier2Loc::Home(Tier2Home::X(0)), val);
        self.emit_tier2_cons_loop_partial_return(returned, ret_loop);
        self.code.bind(plain);
        self.emit_tier2_move(Tier2Loc::Home(Tier2Home::X(0)), val);
        ret_loop
    }

    /// `return` with `x0` in `X0`, where the frames below may be erts frames of the elided call
    /// (rebuilt by an exit, or pushed by the baseline after one): while the return address is the
    /// elided call's continuation, runs that continuation's steps (`test_heap 2, 1`, `put_list y0,
    /// x0`, `deallocate 1`, `return`) here and branches back instead of returning, so no `ret`
    /// lands on a return address no `bl` left. Each step is erts' own: the same reduction test, the
    /// same heap test and `garbage_collect` with one live register. Binds `next`, the loop's head.
    ///
    /// Scheduling out: erts' `return` pops the return address into `x30`
    /// (`emit_leave_erlang_frame`) and with no reductions left branches to `dispatch_return`, which
    /// hands `x30` to the scheduler as `c_p->i` and sets `current = 0`, `arity = 1`. When that
    /// address is the continuation, the loop puts its own resume point in `x30` first, so the same
    /// `dispatch_return` leaves `c_p->i` at the resume point and the process continues in the loop
    /// when it is scheduled in. Every other part of the state is erts' (`x0`, the frames, `E` past
    /// the popped address), and the resume point stands for the continuation: the PC map resolves
    /// it there, and an unlink patches its word into `b continuation` ([`tier2_resume_patch`]).
    ///
    /// Returns the resume point: one word `b` to the continuation's steps.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp (emit_return, emit_dispatch_return),
    // instr_common.cpp (emit_gc_test, emit_deallocate) and instr_common.cpp (put_list),
    // OTP-29.1.1.
    pub fn emit_tier2_cons_frames_return(
        &mut self,
        frames: Tier2ElidedFrames,
        next: Label,
    ) -> Label {
        let (steps, leave, yield_out, resume) = (
            self.code.new_label(),
            self.code.new_label(),
            self.code.new_label(),
            self.code.new_label(),
        );
        let x0_home = Tier2Loc::Home(Tier2Home::X(0));
        let [a1, a2, ..] = A;
        self.tier2_bind(next);
        // `emit_return_do(false)` up to its `ret`: `emit_leave_erlang_frame`, then
        // `emit_dispatch_return`'s reduction test, branching to the loop's own yield.
        self.emit_leave_frame();
        if arinsal_alloc::erts_alcu_enable_code_atags() {
            // See emit_i_test_yield.
            self.code.emit(|e| e.str_uoff(LR, C_P, process::I as u32));
        }
        self.code.emit(|e| e.subs_imm(FCALLS, FCALLS, 1, false));
        self.code.b_cond(Cond::Mi, yield_out);
        self.code.emit(|e| {
            e.mov_const(TMP1, frames.return_address as u64)?;
            e.cmp_reg(LR, TMP1, Shift::Lsl, 0)
        });
        self.code.b_cond(Cond::Ne, leave);
        // The continuation: `[E]` is the caller frame's y0.
        self.tier2_bind(steps);
        self.emit_gc_test(ArgWord::new(0), ArgWord::new(2), ArgWord::new(1));
        let x0 = self.tier2_read_reg(Tier2Operand::Home(Tier2Home::X(0)), a2);
        self.code.emit(|e| {
            e.ldr_uoff(a1, E, 0)?;
            e.stp(a1, x0, HTOP, 0)?;
            e.add_imm(a1, HTOP, TAG_PRIMARY_LIST as u16, false)?;
            e.add_imm(HTOP, HTOP, 16, false)?;
            e.add_imm(E, E, 8, false)
        });
        self.tier2_store(x0_home, a1);
        self.code.b(next);
        self.code.bind(leave);
        self.code.emit(|e| e.ret(LR));
        // Out of reductions: `dispatch_return`, with the resume point as the address it hands
        // over when the frame is the continuation's.
        let dispatch_return = self.fragment_label(self.ga(GlobalLabels::DispatchReturn));
        self.code.bind(yield_out);
        self.code.emit(|e| {
            e.mov_const(TMP1, frames.return_address as u64)?;
            e.cmp_reg(LR, TMP1, Shift::Lsl, 0)
        });
        self.code.b_cond(Cond::Ne, dispatch_return);
        self.code.adr(LR, resume);
        self.code.b(dispatch_return);
        self.code.bind(resume);
        self.code.b(steps);
        resume
    }

    /// The loop's end when `0 < F = FCALLS <= k` and the heap test passed: erts makes `f = F`
    /// returns, building the last `f` cells and leaving `m = k - f` frames, and its next
    /// `return` schedules out through `dispatch_return` with `x0` the list of the last `f`
    /// elements. That state is built from the `k` cells at `[H0, H0 + 16k)`: the last `f`
    /// cells at `[H0, H0 + 16f)` (`HTOP = H0 + 16f`, the heap erts has), the first `m` heads as
    /// the frames `[E0 - 16m, E0)`, `FCALLS = 0`; then the baseline `return` schedules out.
    /// `F <= 0` is `f = 0`: every frame is rebuilt.
    ///
    /// Erts' heap and stack meet the cells' range: `E0 - H0 >= 16k`, the cells reach `H0 + 16k`
    /// and the frames start at `E0 - 16m >= H0 + 16f`. The heads move in four passes, each of
    /// which never overwrites a word it has still to read:
    /// 1. every head down into `[H0, H0 + 8k)`, first first;
    /// 2. the first `m` up into `[E0 - 8m, E0)`, head `j` at `E0 - 8 - 8j` (disjoint:
    ///    `E0 - 8m >= H0 + 8k`);
    /// 3. the last `f` down into `[H0, H0 + 8f)`, first first;
    /// 4. the last `f` cells, last first: cell `i` covers heads `2i, 2i + 1 >= i`;
    /// 5. the frames, as [`Self::emit_tier2_rebuild_elided_frames`]' last pass.
    ///
    /// `v` is in `X0`. Clobbers x0..x7, `TMP2` and `SUPER_TMP`. Ends in `ret_loop`, whose first
    /// `return` schedules out.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp (emit_return, emit_dispatch_return),
    // OTP-29.1.1: the state erts' `dispatch_return` saves.
    pub fn emit_tier2_cons_loop_partial_return(
        &mut self,
        frames: Tier2ElidedFrames,
        ret_loop: Label,
    ) {
        let (all, compact, heads_up, no_frames, heads_down, cells, rebuild, done) = (
            self.code.new_label(),
            self.code.new_label(),
            self.code.new_label(),
            self.code.new_label(),
            self.code.new_label(),
            self.code.new_label(),
            self.code.new_label(),
            self.code.new_label(),
        );
        let [h0, e0, f8, m8, dst, src, w, t] = A;
        self.code.emit(|e| e.cmp_imm(FCALLS, 0, false));
        self.code.b_cond(Cond::Le, all);
        // h0 = H0, e0 = E0, f8 = 8f, m8 = 8k, then 8m.
        self.tier2_load_reg(h0, Tier2Operand::Home(Tier2Home::X(frames.base_slot)));
        self.code.emit(|e| {
            e.mov_reg(e0, E)?;
            // `FCALLS > 0` here: the 32-bit move zero-extends it.
            e.mov_reg(Gpr::w(f8.number), FCALLS)?;
            e.lsl_imm(f8, f8, 3)?;
            e.sub_reg(m8, HTOP, h0, Shift::Lsl, 0)?;
            e.lsr_imm(m8, m8, 1)?;
            // 1. dst = destination, src = source.
            e.mov_reg(dst, h0)?;
            e.mov_reg(src, h0)
        });
        self.code.bind(compact);
        self.code.emit(|e| {
            e.ldr_post(w, src, 16)?;
            e.str_post(w, dst, 8)?;
            e.cmp_reg(src, HTOP, Shift::Lsl, 0)
        });
        self.code.b_cond(Cond::Cc, compact);
        self.code.emit(|e| e.sub_reg(m8, m8, f8, Shift::Lsl, 0));
        self.code.emit(|e| e.lsr_imm(w, f8, 3));
        self.tier2_exit_count_add(frames.counts.kept, w);
        self.code.emit(|e| e.lsr_imm(w, m8, 3));
        self.tier2_exit_count_add(frames.counts.rebuilt, w);
        self.code.emit(|e| {
            // The stack pointer moves first, so nothing is written below it.
            e.sub_reg(E, E, m8, Shift::Lsl, 1)?;
            // 2. dst = destination (down), src = source (up), t = H0 + 8m.
            e.add_reg(t, h0, m8, Shift::Lsl, 0)?;
            e.mov_reg(src, h0)
        });
        self.code.cbz(m8, no_frames);
        self.code.emit(|e| e.sub_imm(dst, e0, 8, false));
        self.code.bind(heads_up);
        self.code.emit(|e| {
            e.ldr_post(w, src, 8)?;
            e.str_post(w, dst, -8)?;
            e.cmp_reg(src, t, Shift::Lsl, 0)
        });
        self.code.b_cond(Cond::Cc, heads_up);
        self.code.bind(no_frames);
        // 3. dst = destination, src = source (from H0 + 8m), t = H0 + 8k.
        self.code.emit(|e| {
            e.add_reg(t, t, f8, Shift::Lsl, 0)?;
            e.mov_reg(dst, h0)
        });
        self.code.bind(heads_down);
        self.code.emit(|e| {
            e.ldr_post(w, src, 8)?;
            e.str_post(w, dst, 8)?;
            e.cmp_reg(src, t, Shift::Lsl, 0)
        });
        self.code.b_cond(Cond::Cc, heads_down);
        // 4. src = head i (from H0 + 8f - 8 down), dst = cell i, t = its tail.
        self.code.emit(|e| {
            e.add_reg(src, h0, f8, Shift::Lsl, 0)?;
            e.sub_imm(src, src, 8, false)?;
            e.add_reg(dst, src, f8, Shift::Lsl, 0)?;
            e.sub_imm(dst, dst, 8, false)
        });
        self.tier2_load_reg(t, Tier2Operand::Home(Tier2Home::X(0)));
        self.code.bind(cells);
        self.code.emit(|e| {
            e.ldr_post(w, src, -8)?;
            e.stp(w, t, dst, 0)?;
            e.add_imm(t, dst, TAG_PRIMARY_LIST as u16, false)?;
            e.sub_imm(dst, dst, 16, false)?;
            e.cmp_reg(src, h0, Shift::Lsl, 0)
        });
        self.code.b_cond(Cond::Cs, cells);
        self.tier2_store(Tier2Loc::Home(Tier2Home::X(0)), t);
        self.code.emit(|e| e.add_reg(HTOP, h0, f8, Shift::Lsl, 1));
        // 5. src = head j (from E0 - 8m up), dst = frame j's return address slot (from E up).
        self.code.cbz(m8, done);
        self.code.emit(|e| {
            e.sub_reg(src, e0, m8, Shift::Lsl, 0)?;
            e.mov_reg(dst, E)?;
            e.mov_const(w, frames.return_address as u64)
        });
        self.code.bind(rebuild);
        self.code.emit(|e| {
            e.ldr_post(t, src, 8)?;
            e.stp_post(w, t, dst, 16)?;
            e.cmp_reg(dst, e0, Shift::Lsl, 0)
        });
        self.code.b_cond(Cond::Cc, rebuild);
        self.code.bind(done);
        // The `f` returns are charged: the next one schedules out, in the return loop, so the
        // process resumes there.
        self.code.emit(|e| e.mov_reg(FCALLS, Gpr::wzr()));
        self.code.b(ret_loop);
        self.code.bind(all);
        self.emit_tier2_rebuild_elided_frames(frames);
        self.code.b(ret_loop);
    }

    /// Emits `TailCallLocal`: places `args` in `X0..` via parallel moves and tail-calls
    /// `target` as `i_call_only` does.
    pub fn emit_tier2_tail_call_local(
        &mut self,
        target: ArgLabel,
        args: &[Tier2Operand],
        elided: Option<Tier2ElidedFrames>,
    ) {
        let moves: Vec<(Tier2Loc, Tier2Operand)> = args
            .iter()
            .enumerate()
            .map(|(i, &op)| (Tier2Loc::Home(Tier2Home::X(i as u32)), op))
            .collect();
        self.emit_tier2_parallel_moves(&moves);
        // erts' callee returns through the frames of the body self calls: the loop that elided them
        // rebuilds them first.
        if let Some(frames) = elided {
            self.emit_tier2_rebuild_elided_frames(frames);
        }
        self.emit_i_call_only(target);
    }

    /// Emits `TailCallExt`: places `args` in `X0..` via parallel moves and tail-calls `export`.
    pub fn emit_tier2_tail_call_ext(
        &mut self,
        export: ArgExport,
        args: &[Tier2Operand],
        elided: Option<Tier2ElidedFrames>,
    ) {
        let moves: Vec<(Tier2Loc, Tier2Operand)> = args
            .iter()
            .enumerate()
            .map(|(i, &op)| (Tier2Loc::Home(Tier2Home::X(i as u32)), op))
            .collect();
        self.emit_tier2_parallel_moves(&moves);
        // erts' callee returns through the frames of the body self calls: the loop that elided them
        // rebuilds them first.
        if let Some(frames) = elided {
            self.emit_tier2_rebuild_elided_frames(frames);
        }
        self.emit_i_call_ext_only(export);
    }

    /// Branches to `fail` unless the export `export` resolves, in the process's code index, to
    /// `entry`: what `i_call_ext_only` would branch to (`emit_setup_dispatchable_call`) is this
    /// function's own entry, so the tail call is the self loop's back edge. A traced export, a
    /// reloaded module or `save_calls` (`active_code_ix` = `ERTS_SAVE_CALLS_CODE_IX`) fails it, and
    /// the region makes the call as `i_call_ext_only` does. Writes only `TMP1` and `TMP2`.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp (emit_i_call_ext_only) and
    // beam_asm.hpp (emit_setup_dispatchable_call), OTP-29.1.1: the same address load, compared
    // instead of branched to.
    pub fn emit_tier2_self_export_test(&mut self, export: u32, entry: usize, fail: Label) {
        self.load_import(TMP1, export);
        self.code.emit(|e| {
            e.ldr_regoff(TMP1, TMP1, ACTIVE_CODE_IX, 3)?;
            e.mov_const(TMP2, entry as u64)?;
            e.cmp_reg(TMP1, TMP2, Shift::Lsl, 0)
        });
        self.code.b_cond(Cond::Ne, fail);
    }

    /// Binds an external BEAM label the region refers to as a branch to its installed address
    /// `baseline_pc`, unless the region bound it already.
    pub fn emit_tier2_external_label_stub(&mut self, beam_label: ArgLabel, baseline_pc: usize) {
        let raw = self.resolve_beam_label(beam_label);
        if self.code.label_offset(raw).is_none() {
            self.code.bind(raw);
            self.fragment_branch(baseline_pc);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

    /// A branch word links code only within the reach of `B imm26`.
    #[test]
    fn linked_branch_words_encode_their_targets_within_reach() {
        let at = 0x0000_7f00_1000_0004;
        assert_eq!(tier2_linked_prologue(at, at + 8), Some(0x1400_0002));
        assert_eq!(tier2_linked_prologue(at, at + 4), Some(0x1400_0001));
        assert_eq!(tier2_linked_prologue(at, at - 4), Some(0x17ff_ffff));
        let far = TIER2_BRANCH_REACH - 4;
        assert_eq!(tier2_linked_prologue(at, at + far), Some(0x15ff_ffff));
        assert_eq!(
            tier2_linked_prologue(at, at - TIER2_BRANCH_REACH),
            Some(0x1600_0000)
        );
        assert_eq!(tier2_linked_prologue(at, at + TIER2_BRANCH_REACH), None);
        assert_eq!(tier2_resume_patch(at, at - TIER2_BRANCH_REACH - 4), None);
    }

    use super::super::beam_asm::{SCHEDULER_REGS, x_ref};
    use arinsal_a64::enc::EncodeError;

    /// The words `f` encodes.
    fn expect(f: impl FnOnce(&mut Emitter) -> Result<(), EncodeError>) -> Vec<u32> {
        let mut e = Emitter::new();
        f(&mut e).expect("encode expectation");
        e.words
    }

    /// An assembler whose global fragments sit at fixed addresses.
    fn assembler() -> BeamModuleAssembler {
        let mut ba = BeamModuleAssembler::blank();
        ba.ga =
            vec![Some(0x0000_1234_0000_0000); super::super::beam_asm_global::GLOBAL_LABELS.len()];
        ba
    }

    /// The target of the `b` / `b.cond` word at `at` (bytes).
    fn branch_target(words: &[u32], at: usize) -> usize {
        let word = words[at / 4];
        let delta = if word >> 26 == 0b000101 {
            (((word & 0x03ff_ffff) << 6) as i32) >> 6
        } else {
            assert_eq!(word >> 24, 0x54, "a conditional branch at {at}");
            (((word >> 5) & 0x7_ffff) << 13) as i32 >> 13
        };
        (at as i64 + i64::from(delta) * 4) as usize
    }

    /// An exit stub writes back the point's registers by one parallel move (a slot read and
    /// written is read first), corrects `FCALLS` and branches through a dispatch stub; the
    /// register-backed `X0` is a register move.
    #[test]
    fn exit_stub_writes_back_registers_then_corrects_fcalls() {
        let mut ba = assembler();
        let stub = ba.code.new_label();
        let state = Tier2ExitState {
            elided: None,
            slots: vec![
                (Tier2Home::X(0), Tier2Operand::Reg(Gpr::x(10))),
                (Tier2Home::X(6), Tier2Operand::Home(Tier2Home::X(0))),
            ],
            cursors: Vec::new(),
            trap_count: None,
            leave_frame: true,
            cached: vec![(Tier2Home::X(7), 11)],
            baseline_pc: 0x0000_1234_5678_0058,
            fcalls_delta: 1,
        };
        ba.emit_tier2_reexec_exit_stub(stub, &state);
        ba.emit_dispatch_table();
        let words = ba.code.finish().expect("finish exit stub");
        assert_eq!(
            words[..4],
            expect(|e| {
                e.str_uoff(Gpr::x(25), SCHEDULER_REGS, x_ref(6))?;
                e.mov_reg(Gpr::x(25), Gpr::x(10))?;
                e.ldr_uoff(Gpr::x(11), SCHEDULER_REGS, x_ref(7))?;
                e.add_imm(FCALLS, FCALLS, 1, false)
            })[..]
        );
        // `leave_frame` emits nothing: the next word is the branch to the dispatch stub.
        assert_eq!(words[4] >> 26, 0b000101);
    }

    /// The self export test compares the export's address for `active_code_ix` with the
    /// entry through `TMP1`/`TMP2` alone.
    #[test]
    fn self_export_test_compares_the_dispatch_address() {
        let mut ba = assembler();
        let fail = ba.code.new_label();
        ba.emit_tier2_self_export_test(3, 0x0000_1234_5678_0040, fail);
        ba.code.bind(fail);
        let (words, labels) = ba
            .code
            .finish_with_labels()
            .expect("finish self export test");
        let tail = expect(|e| {
            e.ldr_regoff(TMP1, TMP1, ACTIVE_CODE_IX, 3)?;
            e.mov_const(TMP2, 0x0000_1234_5678_0040)?;
            e.cmp_reg(TMP1, TMP2, Shift::Lsl, 0)
        });
        let at = words
            .windows(tail.len())
            .position(|w| w == tail)
            .expect("the dispatch address compare");
        assert_eq!(at, 1, "after the export's literal load");
        assert_eq!(branch_target(&words, (at + tail.len()) * 4), labels[&fail]);
    }

    /// A rebuilt frame is `{return address, y0}` from the stack top up, as the callee's
    /// `str x30, [E, #-8]!` leaves it below the caller's `y0`.
    #[test]
    fn rebuilt_frames_put_the_return_address_below_y0() {
        let mut ba = assembler();
        let frames = Tier2ElidedFrames {
            base_slot: 6,
            return_address: 0x0000_1234_5678_0040,
            counts: Tier2FrameCounts {
                kept: 0x0000_1234_5678_1000,
                rebuilt: 0x0000_1234_5678_1008,
            },
        };
        ba.emit_tier2_rebuild_elided_frames(frames);
        let words = ba.code.finish().expect("finish rebuild");
        assert_eq!(
            words[..2],
            expect(|e| {
                e.ldr_uoff(A[0], SCHEDULER_REGS, x_ref(6))?;
                e.subs_reg(A[1], HTOP, A[0], Shift::Lsl, 0)
            })[..]
        );
        let store = expect(|e| e.stp_post(A[6], A[5], A[4], 16));
        assert!(
            words.windows(1).any(|w| w == store),
            "ret address, then head"
        );
        assert_eq!(words.last(), expect(|e| e.mov_reg(HTOP, A[0])).last());
    }

    /// The return loop's resume point is one `b` word to the continuation's steps, which
    /// follow the return address test; the yield hands it over in `x30`.
    #[test]
    fn return_loop_resume_point_is_one_branch_word_to_the_steps() {
        let mut ba = assembler();
        let frames = Tier2ElidedFrames {
            base_slot: 6,
            return_address: 0x0000_1234_5678_0040,
            counts: Tier2FrameCounts {
                kept: 0x0000_1234_5678_1000,
                rebuilt: 0x0000_1234_5678_1008,
            },
        };
        let next = ba.code.new_label();
        let resume = ba.emit_tier2_cons_frames_return(frames, next);
        ba.emit_dispatch_table();
        let (words, labels) = ba.code.finish_with_labels().expect("finish return loop");
        let at = labels[&resume];
        let loop_head = labels[&next];
        assert_eq!(words[at / 4] >> 26, 0b000101, "a b word");
        let steps = branch_target(&words, at);
        assert!(steps > loop_head && steps < at);
        // `cmp x30, TMP1; b.ne leave` right before the steps.
        assert_eq!(
            words[steps / 4 - 2],
            expect(|e| e.cmp_reg(LR, TMP1, Shift::Lsl, 0))[0]
        );
        assert_eq!(words[steps / 4 - 1] & 0xff00_001f, 0x5400_0001);
        // The loop head pops the return address into x30 (`emit_leave_erlang_frame`).
        assert_eq!(words[loop_head / 4], expect(|e| e.ldr_post(LR, E, 8))[0]);
        // The word before the resume point branches to `dispatch_return` after `adr x30`.
        let adr = words[at / 4 - 2];
        assert_eq!(adr & 0x9f00_001f, 0x1000_001e, "adr x30");
    }
}
