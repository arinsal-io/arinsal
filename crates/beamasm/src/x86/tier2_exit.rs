//! Beyond erts: x86-64 entry and exit-stub emitters for tier-2 regions.
//!
//! A region enters with the baseline calling convention (`X0..X(arity-1)` in `registers`,
//! caller return address on `E`, `FCALLS`, `HTOP`, `C_P`, `ACTIVE_CODE_IX`), jumped to by the
//! function's prologue while the region is its only flag. Entry decrements `FCALLS`; on yield
//! it restores baseline state and jumps into the installed `i_test_yield`. Out-of-line exit
//! stubs restore baseline state and jump to the exact installed baseline address of the
//! instruction that ended the region.
// Anchors: erts/emulator/beam/jit/x86/instr_call.cpp,
// erts/emulator/beam/jit/x86/instr_common.cpp (emit_i_test_yield),
// erts/emulator/beam/jit/beam_jit_common.cpp (labels/trampolines), OTP-29.1.1.

use arinsal_x64::buf::Label;
use arinsal_x64::enc::{CondCode, Gp, qword_ptr};

use super::beam_asm::register::{ARG1, ARG2, ARG3, ARG4, ARG5, ARG6, E, FCALLS, HTOP, RET, TMP1};
use super::beam_asm::{get_x_ref_at, process, process_ref};
use super::beam_asm_global::GlobalLabels;
use super::beam_asm_module::BeamModuleAssembler;
use super::tier2_core::{Tier2Home, Tier2Loc, Tier2Operand};
use crate::common::args::{ArgLabel, ArgVal};
use crate::common::beam_asm_h::FUNC_INFO_BYTES;
pub use crate::common::tier2::{
    Tier2CursorCommit, Tier2ElidedFrames, Tier2EntryTargets, Tier2ExitState, Tier2FrameCounts,
};

/// The prologue word linking a function to its tier-2 region: `EB 01 90 E9 <rel32>` (`jmp
/// short .enabled; nop; jmp region`), stored over the erts word `EB 06 90 E8 <trampoline>`
/// (`jmp short .next; nop; call i_breakpoint_trampoline`). `code` is the word's address.
// Anchor: erts/emulator/beam/jit/x86/beam_asm_module.cpp:207-231 (emit_i_breakpoint_trampoline:
// the prologue bytes), erts/emulator/beam/jit/beam_asm.h:185-202 (erts_asm_bp_enable),
// OTP-29.1.1.
/// `None` when the region lies beyond `rel32` reach of the function (never for a region in
/// its module's [`tier2_region_window`](crate::common::tier2::tier2_region_window)).
pub fn tier2_linked_prologue(code: usize, region_entry: usize) -> Option<Tier2PatchWord> {
    // `jmp rel32` ends the word, as the `call` it replaces does.
    let rel = i32::try_from(region_entry.wrapping_sub(code + 8) as isize).ok()?;
    let mut linked = [0xEB, 0x01, 0x90, 0xE9, 0, 0, 0, 0];
    linked[4..].copy_from_slice(&rel.to_le_bytes());
    Some(linked)
}

/// How far apart module code and region code may lie: the `rel32` of a prologue word
/// ([`tier2_linked_prologue`]) or a resume point's patch ([`tier2_resume_patch`]) reaches any
/// byte this many bytes away from any byte of the word's code.
pub const TIER2_BRANCH_REACH: usize = 1 << 31;

/// A word the tier links or unlinks with one aligned store: the 8-byte prologue word, or a
/// resume point's word.
pub type Tier2PatchWord = [u8; 8];

/// Bytes from a function's `ErtsCodeInfo` to its prologue word ([`tier2_linked_prologue`]).
pub const TIER2_PROLOGUE_WORD_OFFSET: usize = FUNC_INFO_BYTES;

/// The bytes after a resume point's `jmp rel32` (a 3-byte `nop`), filling its 8-byte word.
pub const TIER2_RESUME_PAD: [u8; 3] = [0x0F, 0x1F, 0x00];

/// The word an unlink stores over a region resume point at `resume`: `jmp <continuation>` into the
/// baseline, the instruction the point stands for. A process the scheduler resumes there after the
/// unlink continues in the baseline with the state the point already left exact, as erts' would at
/// the continuation.
// Anchor: erts/emulator/beam/jit/beam_asm.h:185-202 (erts_asm_bp_enable: one aligned word
// store patches running code), OTP-29.1.1.
pub fn tier2_resume_patch(resume: usize, continuation: usize) -> Option<Tier2PatchWord> {
    let rel = i32::try_from(continuation.wrapping_sub(resume + 5) as isize).ok()?;
    let mut word = [0xE9, 0, 0, 0, 0, 0, 0, 0];
    word[1..5].copy_from_slice(&rel.to_le_bytes());
    word[5..].copy_from_slice(&TIER2_RESUME_PAD);
    Some(word)
}

/// Instructions the linked prologue ([`tier2_linked_prologue`]) runs beyond the baseline's:
/// both run the `jmp short`; the linked one then runs the `jmp rel32` (its `nop` is jumped
/// over), where the baseline's `jmp short .next` lands on the body.
pub const TIER2_LINKED_PROLOGUE_ADDED: u32 = 1;

impl BeamModuleAssembler {
    /// Emits a tier-2 IR region's function entry: binds `entry_label` at offset 0 and enters
    /// the Erlang frame when the function has `i_test_yield`. Reduction checks are emitted
    /// inside the IR by `IrOp::CheckYield`.
    ///
    /// The installed function's prologue jumps here only while `ERTS_ASM_BP_FLAG_TIER2` is
    /// its only flag (`erts_asm_bp_link_region`); any other flag restores the erts prologue
    /// first, so the entry checks no flag, as the baseline body after `.next:` checks none.
    // Anchor: erts/emulator/beam/jit/x86/beam_asm_module.cpp:207-231
    // (emit_i_breakpoint_trampoline: the body after the prologue), OTP-29.1.1.
    ///
    /// Returns the instructions every entry adds to the baseline entry, for the install rule:
    /// the linked prologue's (the frame entered here is the one the baseline body enters).
    pub fn emit_tier2_ir_entry(
        &mut self,
        entry_label: ArgLabel,
        targets: Tier2EntryTargets,
    ) -> u32 {
        self.emit_aligned_label(entry_label.into(), ArgVal::word(8));
        if targets.baseline_test_yield.is_some() {
            self.asm.emit_enter_frame();
            if arinsal_alloc::erts_alcu_enable_code_atags() {
                self.asm.mov_imm(ARG3, targets.baseline_body as u64);
                self.asm
                    .emit(|e| e.mov_mr(process_ref(process::I, 8), ARG3));
            }
        }
        TIER2_LINKED_PROLOGUE_ADDED
    }

    /// Emits the `FCALLS` adjustment and absolute jump to `baseline_pc` at the tail of an
    /// out-of-line exit stub.
    pub fn emit_tier2_exit_tail(&mut self, baseline_pc: usize, fcalls_delta: i32) {
        if fcalls_delta == 1 {
            self.asm.emit(|e| e.inc_r(FCALLS));
        } else if fcalls_delta == -1 {
            self.asm.emit(|e| e.dec_r(FCALLS));
        } else if fcalls_delta != 0 {
            self.asm.emit(|e| e.add_ri(FCALLS, i64::from(fcalls_delta)));
        }
        self.asm.abs_jmp(baseline_pc);
    }

    /// Emits the out-of-line exit stub of one exiting instruction: writes back exactly the BEAM
    /// X/Y registers the baseline expects at the re-execution point from the locations `state`
    /// names (values the region holds in registers or in other BEAM slots move by one parallel
    /// move), optionally leaves the frame, applies the `FCALLS` correction and jumps to the
    /// baseline.
    // Anchor: V8 `maglev-code-generator.cc` (EmitDeopts: an eager deopt exit materializes the
    // frame state from the register snapshot of its node); reuses `emit_tier2_exit_tail`.
    pub fn emit_tier2_reexec_exit_stub(&mut self, stub: Label, state: &Tier2ExitState) {
        self.asm.bind(stub);
        // The positions first: the moves may overwrite the slots the contexts are read from.
        for c in &state.cursors {
            self.emit_tier2_bs_cursor_commit_at(c.ctx, c.cursor, c.delta);
        }
        // The count clobbers only `TMP1`, which no exit state holds.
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
            self.asm.emit(|e| e.mov_rm(Gp::q(id), home.mem(8)));
        }
        if state.leave_frame {
            self.asm.emit_leave_frame();
        }
        self.emit_tier2_exit_tail(state.baseline_pc, state.fcalls_delta);
    }

    /// The loop's entry: keeps the heap top, where its first cell will be.
    pub fn emit_tier2_cons_loop_enter(&mut self, frames: Tier2ElidedFrames) {
        self.asm
            .emit(|e| e.mov_mr(get_x_ref_at(frames.base_slot, 8), HTOP));
    }

    /// Turns the cells built since the loop's entry back into the erts frames they stand for and
    /// moves the heap top back to that entry: the state erts has after as many body self calls,
    /// where every frame is `{return address, y0 = head}` and the heap holds none of the list.
    ///
    /// With `H0` the heap top at the loop's entry, `k` cells and `E0` the stack top, the cells
    /// are `[H0, H0 + 16k)` and the frames `[E0 - 16k, E0)`: element `j`'s `y0` at
    /// `E0 - 8 - 16j`, the return address its call pushed at `E0 - 16 - 16j`. The two ranges
    /// can overlap (each element's `allocate` test only guarantees the frames fit, as in
    /// erts, where the cells do not exist yet), so the heads move in three passes, each of
    /// which never overwrites a word it has still to read:
    /// 1. heads upward into `[E0 - 8k, E0)`, last first (each goes to an address at or above
    ///    its own: `E0 - H0 >= 16k`);
    /// 2. that array reversed in place (head `j` at `E0 - 8 - 8j`);
    /// 3. frames from the deepest up: frame `j` writes below `E0 - 16j`, under every head
    ///    `j' < j` still to read.
    ///
    /// The stack pointer moves first, so the frames are never written below it. Clobbers
    /// `ARG1`..`ARG6`, `RET` and `TMP1`: every value is in its baseline slot by then.
    // Anchors: erts/emulator/beam/jit/x86/instr_call.cpp (emit_i_call: the return address the call
    // pushes) and instr_common.cpp (emit_allocate_heap: `sub E`, the frame's slot), OTP-29.1.1.
    pub fn emit_tier2_rebuild_elided_frames(&mut self, frames: Tier2ElidedFrames) {
        let (done, heads_up, reverse, reversed, rebuild) = (
            self.asm.new_label(),
            self.asm.new_label(),
            self.asm.new_label(),
            self.asm.new_label(),
            self.asm.new_label(),
        );
        // ARG1 = H0, ARG2 = 16k, RET = E0.
        self.asm
            .emit(|e| e.mov_rm(ARG1, get_x_ref_at(frames.base_slot, 8)));
        self.asm.emit(|e| e.mov_rr(ARG2, HTOP));
        self.asm.emit(|e| e.sub_rr(ARG2, ARG1));
        self.asm.jcc(CondCode::E, done);
        if let Some(counts) = frames.counts {
            self.asm.emit(|e| e.mov_rr(ARG3, ARG2));
            self.asm.emit(|e| e.shr_ri(ARG3, 4));
            self.asm.mov_imm(TMP1, counts.rebuilt as u64);
            self.asm.emit(|e| e.add_mr(qword_ptr(TMP1, 0), ARG3));
        }
        self.asm.emit(|e| e.mov_rr(RET, E));
        self.asm.emit(|e| e.sub_rr(E, ARG2));
        // 1. ARG3 = destination, ARG4 = source.
        self.asm.emit(|e| e.lea(ARG3, qword_ptr(RET, -8)));
        self.asm.emit(|e| e.lea(ARG4, qword_ptr(HTOP, -16)));
        self.asm.bind(heads_up);
        self.asm.emit(|e| e.mov_rm(ARG5, qword_ptr(ARG4, 0)));
        self.asm.emit(|e| e.mov_mr(qword_ptr(ARG3, 0), ARG5));
        self.asm.emit(|e| e.sub_ri(ARG3, 8));
        self.asm.emit(|e| e.sub_ri(ARG4, 16));
        self.asm.emit(|e| e.cmp_rr(ARG4, ARG1));
        self.asm.jcc(CondCode::AE, heads_up);
        // 2. ARG3 = low end, ARG4 = high end.
        self.asm.emit(|e| e.add_ri(ARG3, 8));
        self.asm.emit(|e| e.lea(ARG4, qword_ptr(RET, -8)));
        self.asm.bind(reverse);
        self.asm.emit(|e| e.cmp_rr(ARG3, ARG4));
        self.asm.jcc(CondCode::AE, reversed);
        self.asm.emit(|e| e.mov_rm(ARG5, qword_ptr(ARG3, 0)));
        self.asm.emit(|e| e.mov_rm(ARG6, qword_ptr(ARG4, 0)));
        self.asm.emit(|e| e.mov_mr(qword_ptr(ARG3, 0), ARG6));
        self.asm.emit(|e| e.mov_mr(qword_ptr(ARG4, 0), ARG5));
        self.asm.emit(|e| e.add_ri(ARG3, 8));
        self.asm.emit(|e| e.sub_ri(ARG4, 8));
        self.asm.jmp(reverse);
        self.asm.bind(reversed);
        // 3. ARG3 = head j (from E0 - 8k up), ARG4 = its y0 slot (from E - ... + 8 up).
        self.asm.emit(|e| e.shr_ri(ARG2, 1));
        self.asm.emit(|e| e.mov_rr(ARG3, RET));
        self.asm.emit(|e| e.sub_rr(ARG3, ARG2));
        self.asm.emit(|e| e.lea(ARG4, qword_ptr(E, 8)));
        self.asm.mov_imm(ARG6, frames.return_address as u64);
        self.asm.bind(rebuild);
        self.asm.emit(|e| e.mov_rm(ARG5, qword_ptr(ARG3, 0)));
        self.asm.emit(|e| e.mov_mr(qword_ptr(ARG4, 0), ARG5));
        self.asm.emit(|e| e.mov_mr(qword_ptr(ARG4, -8), ARG6));
        self.asm.emit(|e| e.add_ri(ARG3, 8));
        self.asm.emit(|e| e.add_ri(ARG4, 16));
        self.asm.emit(|e| e.cmp_rr(ARG4, RET));
        self.asm.jcc(CondCode::B, rebuild);
        self.asm.emit(|e| e.mov_rr(HTOP, ARG1));
        self.asm.bind(done);
    }

    /// A base clause's `return v` inside a loop that builds a list front to back. erts returns
    /// through the `k` frames: the base clause's `return`, then per frame `test_heap 2, 1`,
    /// `put_list y0, x0`, `deallocate 1` and `return`, each `return` charging one reduction
    /// (`emit_return`: `dec FCALLS; jl dispatch_return`).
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
    // Port of erts/emulator/beam/jit/x86/instr_call.cpp (emit_return) and instr_common.cpp
    // (emit_gc_test), OTP-29.1.1.
    ///
    /// Every path ends in the region's one return loop, whose label this returns unbound: the
    /// caller binds it by emitting [`Self::emit_tier2_cons_frames_return`] right after.
    pub fn emit_tier2_cons_loop_return(
        &mut self,
        val: Tier2Operand,
        frames: Tier2ElidedFrames,
    ) -> Label {
        let (gc, partial, plain, ret_loop) = (
            self.asm.new_label(),
            self.asm.new_label(),
            self.asm.new_label(),
            self.asm.new_label(),
        );
        // Frames rebuilt here are returned by the return loop, also after a schedule-out (the
        // process resumes in it): they count as completed.
        let returned = Tier2ElidedFrames {
            counts: frames.counts.map(|c| Tier2FrameCounts {
                rebuilt: c.kept,
                ..c
            }),
            ..frames
        };
        // `val` may be in any value register; ARG2 = H0, TMP1 = 16k (then k).
        self.asm
            .emit(|e| e.mov_rm(ARG2, get_x_ref_at(frames.base_slot, 8)));
        self.asm.emit(|e| e.mov_rr(TMP1, HTOP));
        self.asm.emit(|e| e.sub_rr(TMP1, ARG2));
        self.asm.jcc(CondCode::E, plain);
        let bytes = i32::try_from((1 + arinsal_term::s_reserved() as u64) * 8).expect("need");
        self.asm.emit(|e| e.lea(RET, qword_ptr(HTOP, bytes)));
        self.asm.emit(|e| e.cmp_rr(RET, E));
        self.asm.jcc(CondCode::A, gc);
        self.asm.emit(|e| e.shr_ri(TMP1, 4));
        self.asm.emit(|e| e.cmp_rr(FCALLS, TMP1.r32()));
        self.asm.jcc(CondCode::LE, partial);
        self.asm.emit(|e| e.sub_rr(FCALLS, TMP1.r32()));
        // `TMP1` holds k; `val` is in no scratch register (the terminator declares
        // `Tier2Clobber::SCRATCH`).
        self.tier2_store_mem_via(qword_ptr(HTOP, -8), val, ARG1);
        self.asm.emit(|e| e.lea(RET, qword_ptr(ARG2, 1)));
        if let Some(counts) = frames.counts {
            self.asm.mov_imm(ARG1, counts.kept as u64);
            self.asm.emit(|e| e.add_mr(qword_ptr(ARG1, 0), TMP1));
        }
        self.emit_tier2_move(Tier2Loc::Home(Tier2Home::X(0)), Tier2Operand::Reg(RET));
        self.asm.jmp(ret_loop);
        self.asm.bind(gc);
        self.emit_tier2_move(Tier2Loc::Home(Tier2Home::X(0)), val);
        self.emit_tier2_rebuild_elided_frames(returned);
        self.asm.jmp(ret_loop);
        self.asm.bind(partial);
        self.emit_tier2_move(Tier2Loc::Home(Tier2Home::X(0)), val);
        self.emit_tier2_cons_loop_partial_return(returned, ret_loop);
        self.asm.bind(plain);
        self.emit_tier2_move(Tier2Loc::Home(Tier2Home::X(0)), val);
        ret_loop
    }

    /// `return` with `x0` in `X0`, where the frames below may be erts frames of the elided call
    /// (rebuilt by an exit, or pushed by the baseline after one): while the return address is the
    /// elided call's continuation, runs that continuation's steps (`test_heap 2, 1`, `put_list y0,
    /// x0`, `deallocate 1`, `return`) here and jumps back instead of returning, so no `ret` lands
    /// on a return address no `call` pushed. Each step is erts' own: the same reduction test, the
    /// same heap test and `garbage_collect` with one live register. Binds `next`, the loop's head.
    ///
    /// Scheduling out: erts' `return` with no reductions left runs `dispatch_return`, which pops
    /// the return address into `c_p->i` and sets `current = 0`, `arity = 1`. When that address is
    /// the continuation, the loop stores its own resume point over it first, so the same
    /// `dispatch_return` leaves `c_p->i` at the resume point and the process continues in the loop
    /// when it is scheduled in. Every other part of the state is erts' (`x0`, the frames, `E` past
    /// the popped address), and the resume point stands for the continuation: the PC map resolves
    /// it there, and an unlink patches its word into `jmp continuation` ([`tier2_resume_patch`]).
    ///
    /// Returns the resume point: an 8-byte aligned word `jmp rel32` to the continuation's
    /// steps, padded with a 3-byte `nop`.
    // Port of erts/emulator/beam/jit/x86/instr_call.cpp (emit_return, emit_dispatch_return),
    // instr_common.cpp (emit_gc_test, emit_deallocate) and instr_common.cpp (put_list), OTP-29.1.1.
    pub fn emit_tier2_cons_frames_return(
        &mut self,
        frames: Tier2ElidedFrames,
        next: Label,
    ) -> Label {
        let (steps, leave, yield_out, resume) = (
            self.asm.new_label(),
            self.asm.new_label(),
            self.asm.new_label(),
            self.asm.new_label(),
        );
        self.asm.bind(next);
        self.emit_return_reductions_to(false, yield_out);
        self.asm.mov_imm(ARG1, frames.return_address as u64);
        self.asm.emit(|e| e.cmp_rm(ARG1, qword_ptr(E, 0)));
        self.asm.jcc(CondCode::NE, leave);
        // The `ret`, then the continuation: `[E]` is the caller frame's y0.
        self.asm.emit(|e| e.add_ri(E, 8));
        self.asm.bind(steps);
        self.emit_gc_test(0, 2, 1);
        self.asm.emit(|e| e.mov_rm(ARG1, qword_ptr(E, 0)));
        self.asm.emit(|e| e.mov_rm(ARG2, get_x_ref_at(0, 8)));
        self.asm.emit(|e| e.mov_mr(qword_ptr(HTOP, 0), ARG1));
        self.asm.emit(|e| e.mov_mr(qword_ptr(HTOP, 8), ARG2));
        self.asm.emit(|e| e.lea(ARG1, qword_ptr(HTOP, 1)));
        self.asm.emit(|e| e.mov_mr(get_x_ref_at(0, 8), ARG1));
        self.asm.emit(|e| e.add_ri(HTOP, 16));
        self.asm.emit(|e| e.add_ri(E, 8));
        self.asm.jmp(next);
        self.asm.bind(leave);
        self.asm.emit(|e| e.ret());
        // Out of reductions: `dispatch_return`, with the resume point as the address it pops
        // when the frame is the continuation's.
        let dispatch_return = self.ga_get(GlobalLabels::DispatchReturn);
        let dispatch_return = self.resolve_fragment(dispatch_return);
        self.asm.bind(yield_out);
        self.asm.mov_imm(ARG1, frames.return_address as u64);
        self.asm.emit(|e| e.cmp_rm(ARG1, qword_ptr(E, 0)));
        self.asm.jcc(CondCode::NE, dispatch_return);
        self.lea_label(ARG1, resume);
        self.asm.emit(|e| e.mov_mr(qword_ptr(E, 0), ARG1));
        self.asm.jmp(dispatch_return);
        self.asm.align_code(8);
        self.asm.bind(resume);
        self.asm.a.jmp_near(steps);
        self.asm.a.embed(&TIER2_RESUME_PAD);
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
    /// `v` is in `X0`. Clobbers `ARG1`..`ARG6`, `RET` and `TMP1`. Ends in `ret_loop`, whose
    /// first `return` schedules out.
    // Port of erts/emulator/beam/jit/x86/instr_call.cpp (emit_return, emit_dispatch_return),
    // OTP-29.1.1: the state erts' `dispatch_return` saves.
    pub fn emit_tier2_cons_loop_partial_return(
        &mut self,
        frames: Tier2ElidedFrames,
        ret_loop: Label,
    ) {
        let (all, compact, heads_up, no_frames, heads_down, cells, rebuild, done) = (
            self.asm.new_label(),
            self.asm.new_label(),
            self.asm.new_label(),
            self.asm.new_label(),
            self.asm.new_label(),
            self.asm.new_label(),
            self.asm.new_label(),
            self.asm.new_label(),
        );
        self.asm.emit(|e| e.test_rr(FCALLS, FCALLS));
        self.asm.jcc(CondCode::LE, all);
        // ARG1 = H0, RET = E0, ARG2 = 8f, ARG3 = 8k, then 8m.
        self.asm
            .emit(|e| e.mov_rm(ARG1, get_x_ref_at(frames.base_slot, 8)));
        self.asm.emit(|e| e.mov_rr(RET, E));
        self.asm.emit(|e| e.mov_rr(ARG2.r32(), FCALLS));
        self.asm.emit(|e| e.shl_ri(ARG2, 3));
        self.asm.emit(|e| e.mov_rr(ARG3, HTOP));
        self.asm.emit(|e| e.sub_rr(ARG3, ARG1));
        self.asm.emit(|e| e.shr_ri(ARG3, 1));
        // 1. ARG4 = destination, ARG5 = source.
        self.asm.emit(|e| e.mov_rr(ARG4, ARG1));
        self.asm.emit(|e| e.mov_rr(ARG5, ARG1));
        self.asm.bind(compact);
        self.asm.emit(|e| e.mov_rm(ARG6, qword_ptr(ARG5, 0)));
        self.asm.emit(|e| e.mov_mr(qword_ptr(ARG4, 0), ARG6));
        self.asm.emit(|e| e.add_ri(ARG4, 8));
        self.asm.emit(|e| e.add_ri(ARG5, 16));
        self.asm.emit(|e| e.cmp_rr(ARG5, HTOP));
        self.asm.jcc(CondCode::B, compact);
        self.asm.emit(|e| e.sub_rr(ARG3, ARG2));
        if let Some(counts) = frames.counts {
            self.asm.emit(|e| e.mov_rr(ARG6, ARG2));
            self.asm.emit(|e| e.shr_ri(ARG6, 3));
            self.asm.mov_imm(TMP1, counts.kept as u64);
            self.asm.emit(|e| e.add_mr(qword_ptr(TMP1, 0), ARG6));
            self.asm.emit(|e| e.mov_rr(ARG6, ARG3));
            self.asm.emit(|e| e.shr_ri(ARG6, 3));
            self.asm.mov_imm(TMP1, counts.rebuilt as u64);
            self.asm.emit(|e| e.add_mr(qword_ptr(TMP1, 0), ARG6));
        }
        // The stack pointer moves first, so nothing is written below it.
        self.asm.emit(|e| e.sub_rr(E, ARG3));
        self.asm.emit(|e| e.sub_rr(E, ARG3));
        // 2. ARG4 = destination (down), ARG5 = source (up), TMP1 = H0 + 8m.
        self.asm.emit(|e| e.lea(TMP1, qword_ptr(ARG1, 0)));
        self.asm.emit(|e| e.add_rr(TMP1, ARG3));
        self.asm.emit(|e| e.mov_rr(ARG5, ARG1));
        self.asm.emit(|e| e.test_rr(ARG3, ARG3));
        self.asm.jcc(CondCode::E, no_frames);
        self.asm.emit(|e| e.lea(ARG4, qword_ptr(RET, -8)));
        self.asm.bind(heads_up);
        self.asm.emit(|e| e.mov_rm(ARG6, qword_ptr(ARG5, 0)));
        self.asm.emit(|e| e.mov_mr(qword_ptr(ARG4, 0), ARG6));
        self.asm.emit(|e| e.sub_ri(ARG4, 8));
        self.asm.emit(|e| e.add_ri(ARG5, 8));
        self.asm.emit(|e| e.cmp_rr(ARG5, TMP1));
        self.asm.jcc(CondCode::B, heads_up);
        self.asm.bind(no_frames);
        // 3. ARG4 = destination, ARG5 = source (from H0 + 8m), TMP1 = H0 + 8k.
        self.asm.emit(|e| e.add_rr(TMP1, ARG2));
        self.asm.emit(|e| e.mov_rr(ARG4, ARG1));
        self.asm.bind(heads_down);
        self.asm.emit(|e| e.mov_rm(ARG6, qword_ptr(ARG5, 0)));
        self.asm.emit(|e| e.mov_mr(qword_ptr(ARG4, 0), ARG6));
        self.asm.emit(|e| e.add_ri(ARG4, 8));
        self.asm.emit(|e| e.add_ri(ARG5, 8));
        self.asm.emit(|e| e.cmp_rr(ARG5, TMP1));
        self.asm.jcc(CondCode::B, heads_down);
        // 4. ARG5 = head i (from H0 + 8f - 8 down), ARG4 = cell i, TMP1 = its tail.
        self.asm.emit(|e| e.lea(ARG5, qword_ptr(ARG1, -8)));
        self.asm.emit(|e| e.add_rr(ARG5, ARG2));
        self.asm.emit(|e| e.lea(ARG4, qword_ptr(ARG5, -8)));
        self.asm.emit(|e| e.add_rr(ARG4, ARG2));
        self.asm.emit(|e| e.mov_rm(TMP1, get_x_ref_at(0, 8)));
        self.asm.bind(cells);
        self.asm.emit(|e| e.mov_rm(ARG6, qword_ptr(ARG5, 0)));
        self.asm.emit(|e| e.mov_mr(qword_ptr(ARG4, 0), ARG6));
        self.asm.emit(|e| e.mov_mr(qword_ptr(ARG4, 8), TMP1));
        self.asm.emit(|e| e.lea(TMP1, qword_ptr(ARG4, 1)));
        self.asm.emit(|e| e.sub_ri(ARG4, 16));
        self.asm.emit(|e| e.sub_ri(ARG5, 8));
        self.asm.emit(|e| e.cmp_rr(ARG5, ARG1));
        self.asm.jcc(CondCode::AE, cells);
        self.asm.emit(|e| e.mov_mr(get_x_ref_at(0, 8), TMP1));
        self.asm.emit(|e| e.mov_rr(HTOP, ARG1));
        self.asm.emit(|e| e.add_rr(HTOP, ARG2));
        self.asm.emit(|e| e.add_rr(HTOP, ARG2));
        // 5. ARG5 = head j (from E0 - 8m up), ARG4 = its y0 slot (from E + 8 up).
        self.asm.emit(|e| e.test_rr(ARG3, ARG3));
        self.asm.jcc(CondCode::E, done);
        self.asm.emit(|e| e.mov_rr(ARG5, RET));
        self.asm.emit(|e| e.sub_rr(ARG5, ARG3));
        self.asm.emit(|e| e.lea(ARG4, qword_ptr(E, 8)));
        self.asm.mov_imm(ARG6, frames.return_address as u64);
        self.asm.bind(rebuild);
        self.asm.emit(|e| e.mov_rm(TMP1, qword_ptr(ARG5, 0)));
        self.asm.emit(|e| e.mov_mr(qword_ptr(ARG4, 0), TMP1));
        self.asm.emit(|e| e.mov_mr(qword_ptr(ARG4, -8), ARG6));
        self.asm.emit(|e| e.add_ri(ARG5, 8));
        self.asm.emit(|e| e.add_ri(ARG4, 16));
        self.asm.emit(|e| e.cmp_rr(ARG4, RET));
        self.asm.jcc(CondCode::B, rebuild);
        self.asm.bind(done);
        // The `f` returns are charged: the next one schedules out, in the return loop, so the
        // process resumes there.
        self.asm.emit(|e| e.xor_rr(FCALLS, FCALLS));
        self.asm.jmp(ret_loop);
        self.asm.bind(all);
        self.emit_tier2_rebuild_elided_frames(frames);
        self.asm.jmp(ret_loop);
    }

    /// Binds an unbound external BEAM label (`ErtsCodeInfo` for `function_clause`, another
    /// function's entry for a non-self local tail call, etc.) to an out-of-line jump to
    /// `baseline_pc` in the installed module.
    // Anchor: erts/emulator/beam/jit/beam_jit_common.cpp (external label trampolines),
    // OTP-29.1.1.
    pub fn emit_tier2_external_label_stub(&mut self, beam_label: ArgLabel, baseline_pc: usize) {
        let raw = self.resolve_beam_label(beam_label);
        if self.asm.a.label_location(raw).is_none() {
            self.asm.bind(raw);
            self.asm.abs_jmp(baseline_pc);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arinsal_x64::buf::{RelocationKind, Section};

    #[test]
    fn tier2_entry_and_exit_stubs_encode_exact_targets() {
        let mut ba = BeamModuleAssembler::new(8);
        let targets = Tier2EntryTargets {
            code_info: 0x0000_1234_5678_0000,
            baseline_entry: 0x0000_1234_5678_0028,
            baseline_test_yield: Some(0x0000_1234_5678_0030),
            baseline_body: 0x0000_1234_5678_0040,
        };
        ba.emit_tier2_ir_entry(ArgLabel::new(2), targets);
        let body_exit = ba.asm.new_label();
        ba.asm.jmp(body_exit);
        let body_target = 0x0000_1234_5678_0058usize;
        let func_clause_target = 0x0000_1234_5678_0000usize;

        ba.asm.bind(body_exit);
        ba.emit_tier2_exit_tail(body_target, 0);
        ba.emit_tier2_external_label_stub(ArgLabel::new(1), func_clause_target);

        let code = ba.asm.a.finish().expect("finish tier2 exit test code");

        // Entry label 2 is bound at offset 0.
        let entry_raw = ba.resolve_beam_label(ArgLabel::new(2));
        assert_eq!(code.label_offset_from_base(entry_raw), Some(0));

        // The out-of-line exit stubs produce an AddressEntry relocation for every target.
        let addr_targets: Vec<u64> = code
            .relocations
            .iter()
            .filter_map(|rel| match (rel.section, rel.kind) {
                (Section::Code, RelocationKind::AddressEntry { address, .. }) => Some(address),
                _ => None,
            })
            .collect();
        assert_eq!(
            addr_targets,
            vec![body_target as u64, func_clause_target as u64,]
        );
    }

    /// An exit stub writes back exactly the re-execution point's X registers from where the
    /// register snapshot says the values are (value registers and other X slots), as one parallel
    /// move: a slot that is both read and written is read first.
    #[test]
    fn tier2_exit_stub_writes_back_registers_and_slots_from_the_snapshot() {
        use arinsal_x64::enc;
        let mut ba = BeamModuleAssembler::new(4);
        let stub = ba.asm.new_label();
        let state = Tier2ExitState {
            elided: None,
            slots: vec![
                (Tier2Home::X(0), Tier2Operand::Reg(enc::R8)),
                (Tier2Home::X(1), Tier2Operand::Reg(enc::R9)),
                (Tier2Home::X(2), Tier2Operand::Home(Tier2Home::X(0))),
                (Tier2Home::X(3), Tier2Operand::Home(Tier2Home::X(3))),
            ],
            cursors: Vec::new(),
            trap_count: None,
            leave_frame: false,
            baseline_pc: 0x0000_1234_5678_0058,
            fcalls_delta: 1,
            cached: Vec::new(),
        };
        ba.emit_tier2_reexec_exit_stub(stub, &state);
        let code = ba.asm.a.finish().expect("finish register exit stub");
        let hex: Vec<String> = code.code.iter().map(|b| format!("{b:02x}")).collect();
        // mov [rbx+8],r9; mov r10,[rbx]; mov [rbx+16],r10 (X2 reads X0 before X0 is written);
        // mov [rbx],r8; inc r14d; jmp <baseline>. X3 is already in place.
        assert_eq!(
            hex[..20].join(" "),
            "4c 89 4b 08 4c 8b 13 4c 89 53 10 4c 89 03 41 ff c6 40 e9 00"
        );
        assert_eq!(code.code.len(), 23);
        assert!(code.relocations.iter().any(|r| matches!(
            (r.section, r.kind),
            (Section::Code, RelocationKind::AddressEntry { address, .. })
                if address == state.baseline_pc as u64
        )));
    }

    /// The return loop's resume point is an aligned word `jmp rel32` to the continuation's steps
    /// plus a 3-byte `nop`, its yield stores the point over the frame's return address before
    /// `dispatch_return`, and an unlink's patch is the same shape aimed at the continuation.
    #[test]
    fn tier2_return_loop_resume_point_is_an_aligned_patchable_jump() {
        let fragments =
            vec![Some(0x0000_1234_0000_0000); super::super::beam_asm_global::GLOBAL_LABELS.len()];
        let mut ba = BeamModuleAssembler::with_fragment_addresses(4, fragments);
        let frames = Tier2ElidedFrames {
            base_slot: 4,
            return_address: 0x0000_1234_5678_0040,
            counts: None,
        };
        let next = ba.asm.new_label();
        let resume = ba.emit_tier2_cons_frames_return(frames, next);
        ba.emit_dispatch_table();
        let code = ba.asm.a.finish().expect("finish return loop");
        let at = code.label_offset_from_base(resume).expect("resume bound");
        let steps_from = code.label_offset_from_base(next).expect("loop bound");
        assert_eq!(at % 8, 0, "the resume word is aligned");
        assert_eq!(code.code[at], 0xE9);
        assert_eq!(code.code[at + 5..at + 8], TIER2_RESUME_PAD);
        let rel = i32::from_le_bytes(code.code[at + 1..at + 5].try_into().unwrap());
        let steps = (at as i64 + 5 + i64::from(rel)) as usize;
        assert!(
            steps > steps_from && steps < at,
            "the jump lands on the loop's steps"
        );
        // `add rsp, 8` right before the steps: the `ret` the resume point has already made.
        assert_eq!(code.code[steps - 4..steps], [0x48, 0x83, 0xC4, 0x08]);

        let word = tier2_resume_patch(0x7000_0000_1000, 0x7000_0000_0040).unwrap();
        assert_eq!(word[0], 0xE9);
        assert_eq!(
            i32::from_le_bytes(word[1..5].try_into().unwrap()),
            0x40 - 0x1005
        );
        assert_eq!(word[5..], TIER2_RESUME_PAD);
    }

    #[test]
    fn tier2_exit_tail_with_zero_delta_is_only_abs_jmp() {
        let mut ba = BeamModuleAssembler::new(4);
        let stub_zero = ba.asm.new_label();
        let stub_inc = ba.asm.new_label();
        let stub_dec = ba.asm.new_label();
        let stub_add = ba.asm.new_label();

        ba.asm.bind(stub_zero);
        ba.emit_tier2_exit_tail(0x1000, 0);
        ba.asm.bind(stub_inc);
        ba.emit_tier2_exit_tail(0x2000, 1);
        ba.asm.bind(stub_dec);
        ba.emit_tier2_exit_tail(0x3000, -1);
        ba.asm.bind(stub_add);
        ba.emit_tier2_exit_tail(0x4000, 3);

        let code = ba.asm.a.finish().expect("finish stub delta test");
        let off_zero = code.label_offset_from_base(stub_zero).unwrap();
        let off_inc = code.label_offset_from_base(stub_inc).unwrap();
        let off_dec = code.label_offset_from_base(stub_dec).unwrap();
        let off_add = code.label_offset_from_base(stub_add).unwrap();

        // Zero-delta stub is strictly the 6-byte `abs_jmp` (preserves all registers & flags).
        assert_eq!(off_inc - off_zero, 6);
        // +1 / -1 emit 3-byte `inc r14d` / `dec r14d` + 6-byte `abs_jmp`.
        assert_eq!(off_dec - off_inc, 9);
        assert_eq!(off_add - off_dec, 9);
        // General delta emits 4-byte `add r14d, imm8` + 6-byte `abs_jmp`.
        assert_eq!(code.code.len() - off_add, 10);
    }
}
