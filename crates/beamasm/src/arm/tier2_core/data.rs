//! Beyond erts: AArch64 tier-2 emitters for list and tuple access and construction, the arm
//! side of `x86/tier2_core/data.rs`.
//!
//! The instruction forms are BeamAsm's. Construction differs in one point: a region never
//! moves `HTOP` between two re-execution points. Terms are written at `HTOP + pending`, where
//! `pending` counts the bytes the region has built since the dominating re-execution point, and
//! `HTOP` is advanced at the next re-execution point (or before the region leaves by a return or
//! a tail call). Every exit re-executes from the dominating point, so leaving `HTOP` unmoved
//! is exactly the baseline heap state there: the baseline builds the same terms again at the
//! same addresses. A heap test that fails exits the same way, so the baseline `test_heap` runs
//! the erts collection with a baseline `c_p->i`; region code collects only through
//! [`BeamModuleAssembler::emit_tier2_garbage_collect`].
// Anchors: erts/emulator/beam/jit/arm/instr_common.cpp (emit_get_list, emit_get_hd,
// emit_get_tl, emit_i_get_tuple_element, emit_put_cons, emit_append_cons, emit_store_cons,
// emit_put_tuple2, emit_test_heap, emit_gc_test, emit_init_yregs), OTP-29.1.1.

use super::{
    HEADER_ARITY_OFFS, HomeLoc, TAG_PRIMARY_BOXED, TAG_PRIMARY_LIST, Tier2Home, Tier2Loc,
    Tier2Operand,
};
use crate::arm::beam_asm::{E, SUPER_TMP, TMP1, TMP2};
use crate::arm::module::BeamModuleAssembler;
use arinsal_a64::buf::Label;
use arinsal_a64::enc::{Cond, Gpr, Shift};

/// The young heap top (`HTOP`, x23).
const HTOP: Gpr = Gpr::x(23);
/// `ARG3`/`ARG4` of the `garbage_collect` fragment: the heap top it must reach and `Live`.
const GC_NEED: Gpr = Gpr::x(2);
const GC_LIVE: Gpr = Gpr::x(3);

/// The largest offset of an `stp`/`ldp` pair (`imm7` scaled by 8).
const MAX_PAIR_OFFSET: u32 = 8 * 0x3f;

impl BeamModuleAssembler {
    /// The register a load into `dst` writes: `dst`'s own register, or `scratch` for a home in
    /// memory, which [`Self::tier2_data_store_loaded`] then writes back.
    fn tier2_data_load_target(dst: Tier2Loc, scratch: Gpr) -> Gpr {
        match dst {
            Tier2Loc::Reg(r) => r,
            Tier2Loc::Home(h) => match h.loc() {
                HomeLoc::Reg(r) => r,
                HomeLoc::Mem(..) => scratch,
            },
        }
    }

    /// Stores a word loaded into `loaded` (from [`Self::tier2_data_load_target`]) to `dst`
    /// when `dst` is a home in memory.
    fn tier2_data_store_loaded(&mut self, dst: Tier2Loc, loaded: Gpr) {
        if let Tier2Loc::Home(h) = dst
            && let HomeLoc::Mem(base, offset) = h.loc()
        {
            self.code.emit(|e| e.str_uoff(loaded, base, offset));
        }
    }

    /// `get_hd` / `get_tl` of a value proved to be a cons cell: `dst := CAR(src)` or
    /// `CDR(src)`. Writes no value register but `dst` ([`super::Tier2Clobber::NONE`]).
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:299-317 (emit_get_hd, emit_get_tl),
    // OTP-29.1.1.
    pub fn emit_tier2_get_list_field(&mut self, dst: Tier2Loc, src: Tier2Operand, tail: bool) {
        let cons = self.tier2_read_reg(src, TMP1);
        let offset = if tail { 8 } else { 0 } - TAG_PRIMARY_LIST as i16;
        let to = Self::tier2_data_load_target(dst, TMP2);
        self.code.emit(|e| e.ldur(to, cons, offset));
        self.tier2_data_store_loaded(dst, to);
    }

    /// `get_list` of a value proved to be a cons cell: `hd := CAR(src)`, `tl := CDR(src)`, both
    /// loaded by one `ldp` before either is written. Destinations in adjacent memory slots
    /// take one `stp`. Writes no value register but `hd`'s and `tl`'s
    /// ([`super::Tier2Clobber::NONE`]).
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:274-297 (emit_get_list), OTP-29.1.1.
    pub fn emit_tier2_get_list(&mut self, hd: Tier2Loc, tl: Tier2Loc, src: Tier2Operand) {
        let cons = self.tier2_read_reg(src, TMP1);
        // emit_untag_ptr: the cell's address in `SUPER_TMP`, so a destination may be the
        // cell's own register (the list dies here).
        self.code.emit(|e| e.and_imm(SUPER_TMP, cons, !7));
        let hd_reg = Self::tier2_data_load_target(hd, TMP1);
        let tl_reg = Self::tier2_data_load_target(tl, TMP2);
        if hd_reg == tl_reg {
            // erts: when both destinations are the same register, the tail is what remains.
            self.code.emit(|e| e.ldr_uoff(tl_reg, SUPER_TMP, 8));
            self.tier2_data_store_loaded(tl, tl_reg);
            return;
        }
        self.code.emit(|e| e.ldp(hd_reg, tl_reg, SUPER_TMP, 0));
        if let (Tier2Loc::Home(h), Tier2Loc::Home(t)) = (hd, tl)
            && let (HomeLoc::Mem(hb, ho), HomeLoc::Mem(tb, to)) = (h.loc(), t.loc())
            && hb == tb
            && to == ho + 8
            && ho <= MAX_PAIR_OFFSET
        {
            self.code.emit(|e| e.stp(hd_reg, tl_reg, hb, ho as i16));
            return;
        }
        self.tier2_data_store_loaded(hd, hd_reg);
        self.tier2_data_store_loaded(tl, tl_reg);
    }

    /// `i_get_tuple_element` of a value proved to be a tuple with more than `index` elements:
    /// `dst := element(index + 1, src)`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:351-388 (emit_load_tuple_ptr,
    // emit_i_get_tuple_element), OTP-29.1.1.
    pub fn emit_tier2_get_tuple_element(&mut self, dst: Tier2Loc, src: Tier2Operand, index: u32) {
        let element = (u64::from(index) + 1) * 8;
        let tuple = self.tier2_read_reg(src, TMP1);
        let to = Self::tier2_data_load_target(dst, TMP2);
        match i16::try_from(element - TAG_PRIMARY_BOXED) {
            Ok(offset) if offset <= 255 => self.code.emit(|e| e.ldur(to, tuple, offset)),
            _ => {
                self.code.emit(|e| e.and_imm(SUPER_TMP, tuple, !7));
                match u32::try_from(element) {
                    Ok(offset) if offset <= 8 * 0xfff => {
                        self.code.emit(|e| e.ldr_uoff(to, SUPER_TMP, offset));
                    }
                    _ => self.code.emit(|e| {
                        e.mov_const(to, element)?;
                        e.ldr_regoff(to, SUPER_TMP, to, 0)
                    }),
                }
            }
        }
        self.tier2_data_store_loaded(dst, to);
    }

    /// The byte offset `offset` from `HTOP` of a term the region builds, as an unsigned
    /// displacement.
    fn tier2_heap_offset(offset: i32) -> u32 {
        u32::try_from(offset).expect("a region builds terms above HTOP")
    }

    /// `str src, [HTOP, #offset]`, through `SUPER_TMP` beyond the scaled 12-bit displacement.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1784 (safe_str), OTP-29.1.1.
    fn tier2_heap_str(&mut self, src: Gpr, offset: u32) {
        if offset <= 8 * 0xfff {
            self.code.emit(|e| e.str_uoff(src, HTOP, offset));
        } else {
            self.code.emit(|e| {
                e.mov_const(SUPER_TMP, u64::from(offset))?;
                e.str_regoff(src, HTOP, SUPER_TMP, 0)
            });
        }
    }

    /// Reads `op` for a store: `xzr` for zero, else its register or `scratch` loaded with it.
    fn tier2_data_store_reg(&mut self, op: Tier2Operand, scratch: Gpr) -> Gpr {
        match op {
            Tier2Operand::Immed(0) | Tier2Operand::Word(0) => Gpr::xzr(),
            _ => self.tier2_read_reg(op, scratch),
        }
    }

    /// Stores the words `first` and `second` at `HTOP + offset` and `HTOP + offset + 8`, as
    /// one `stp` where it reaches.
    fn tier2_heap_pair(&mut self, first: Tier2Operand, second: Tier2Operand, offset: u32) {
        let a = self.tier2_data_store_reg(first, TMP1);
        let b = self.tier2_data_store_reg(second, TMP2);
        self.safe_stp(a, b, HTOP, offset);
    }

    /// Writes the tagged pointer `HTOP + offset` into the value location `dst`.
    fn tier2_store_heap_ptr(&mut self, dst: Tier2Loc, offset: u32) {
        let to = Self::tier2_data_load_target(dst, TMP1);
        self.add(to, HTOP, u64::from(offset));
        self.tier2_data_store_loaded(dst, to);
    }

    /// `put_cons` / `append_cons`: writes the cell `[head | tail]` at `HTOP + offset` and stores
    /// its tagged pointer in `dst`. `HTOP` itself is advanced by
    /// [`Self::emit_tier2_commit_htop`].
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_put_cons, emit_append_cons,
    // emit_store_cons), OTP-29.1.1.
    pub fn emit_tier2_put_cons(
        &mut self,
        dst: Tier2Loc,
        head: Tier2Operand,
        tail: Tier2Operand,
        offset: i32,
    ) {
        let offset = Self::tier2_heap_offset(offset);
        self.tier2_heap_pair(head, tail, offset);
        self.tier2_store_heap_ptr(dst, offset + TAG_PRIMARY_LIST as u32);
    }

    /// The next cell of a list a region builds front to back: the heap test of the frame the
    /// elided body self call would `allocate` (one slot; the return address the call saves is
    /// the second word, which `allocate`'s test does not count), then `[head | the next
    /// cell]` at `HTOP + offset`. The cell takes the frame's two words from the space between
    /// the heap top and the stack, so the test decides as the baseline's on the same element.
    /// The tail is final when the next cell is built; the loop's end writes the last one.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_allocate_heap: `emit_gc_test`
    // with `NeedStack` words, and emit_put_list), OTP-29.1.1.
    pub fn emit_tier2_cons_cell(&mut self, head: Tier2Operand, offset: i32, fail: Label) {
        self.emit_tier2_heap_check(offset, 1, fail);
        let offset = Self::tier2_heap_offset(offset);
        let next = offset + 16 + TAG_PRIMARY_LIST as u32;
        let h = self.tier2_data_store_reg(head, TMP1);
        self.add(TMP2, HTOP, u64::from(next));
        self.safe_stp(h, TMP2, HTOP, offset);
    }

    /// `put_tuple2`: writes the arity word and `elems` at `HTOP + offset` and stores the tagged
    /// pointer in `dst`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:794-872 (emit_put_tuple2),
    // OTP-29.1.1.
    pub fn emit_tier2_put_tuple(&mut self, dst: Tier2Loc, elems: &[Tier2Operand], offset: i32) {
        let offset = Self::tier2_heap_offset(offset);
        let mut words = Vec::with_capacity(elems.len() + 1);
        words.push(Tier2Operand::Word(
            (elems.len() as u64) << HEADER_ARITY_OFFS,
        ));
        words.extend_from_slice(elems);
        let (pairs, last) = words.as_chunks::<2>();
        let mut at = offset;
        for (n, &[first, second]) in pairs.iter().enumerate() {
            // erts flushes the branch veneers every 64 pairs of a large tuple.
            if n % 64 == 63 {
                self.check_pending_stubs();
            }
            self.tier2_heap_pair(first, second, at);
            at += 16;
        }
        if let [word] = last {
            let r = self.tier2_data_store_reg(*word, TMP1);
            self.tier2_heap_str(r, at);
        }
        self.tier2_store_heap_ptr(dst, offset + TAG_PRIMARY_BOXED as u32);
    }

    /// `HTOP + (need + S_RESERVED) * 8 + pending` compared with `E`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:137-160 (emit_gc_test: `add ARG3,
    // HTOP, bytes; cmp ARG3, E`), OTP-29.1.1.
    fn tier2_heap_compare(&mut self, into: Gpr, pending: i32, need: u32) {
        let bytes = u64::try_from(pending).expect("a region builds terms above HTOP")
            + (u64::from(need) + arinsal_term::s_reserved() as u64) * 8;
        self.add(into, HTOP, bytes);
        self.code.emit(|e| e.cmp_reg(into, E, Shift::Lsl, 0));
    }

    /// The heap test of `test_heap` inside a region: jumps to `fail` unless `need` words plus
    /// `S_RESERVED` fit between the baseline heap top (`HTOP + pending`, the region's pending
    /// terms included) and the stack (`E`). The failure re-executes the baseline, whose heap
    /// test then collects exactly as erts does. erts compares through `ARG3`; `TMP1` keeps
    /// every value register for values.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:137-160 (emit_gc_test: `b.ls`
    // past the collection), OTP-29.1.1.
    pub fn emit_tier2_heap_check(&mut self, pending: i32, need: u32, fail: Label) {
        self.tier2_heap_compare(TMP1, pending, need);
        self.code.b_cond(Cond::Hi, fail);
    }

    /// The frame of `allocate` whose heap test an earlier combined test covers.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:206-218 (emit_allocate_heap: `sub
    // E, E, stack * 8`), OTP-29.1.1.
    pub fn emit_tier2_allocate_frame(&mut self, stack: u16) {
        if stack > 0 {
            self.sub_signed(E, E, i64::from(stack) * 8);
        }
    }

    /// The baseline's own heap test at a point where the region asked for more: jumps to
    /// `fits` when `need` words fit, so the baseline collects nowhere here.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:137-160 (emit_gc_test: the
    // comparison), OTP-29.1.1.
    pub fn emit_tier2_heap_fits(&mut self, need: u32, fits: Label) {
        self.tier2_heap_compare(TMP1, 0, need);
        self.code.b_cond(Cond::Ls, fits);
    }

    /// The collection of a failed `test_heap`: the baseline's need and `Live` in the
    /// arguments `emit_gc_test` passes, then the `garbage_collect` fragment. The roots are in
    /// `X0..live-1`; every value register is clobbered. The fragment's `bl` leaves the return
    /// address in the link register; the Erlang frame the prologue entered holds the
    /// function's own.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:137-160 (emit_gc_test: `mov ARG4,
    // Live; fragment_call(garbage_collect)` with `ARG3 = HTOP + (need + S_RESERVED) * 8`),
    // OTP-29.1.1.
    pub fn emit_tier2_garbage_collect(&mut self, need: u32, live: u16) {
        let bytes = (u64::from(need) + arinsal_term::s_reserved() as u64) * 8;
        self.add(GC_NEED, HTOP, bytes);
        self.code.emit(|e| e.mov_const(GC_LIVE, u64::from(live)));
        self.gc_fragment_call();
    }

    /// `init_yregs`: stores `[]` in every listed Y register, two adjacent slots with one
    /// `stp`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:424-508 (emit_init_yregs),
    // OTP-29.1.1.
    pub fn emit_tier2_init_yregs(&mut self, ys: &[Tier2Home]) {
        self.code
            .emit(|e| e.mov_const(TMP1, arinsal_term::Term::NIL.word()));
        let mut i = 0;
        while i < ys.len() {
            if let (Some(&Tier2Home::Y(a)), Some(&Tier2Home::Y(b))) = (ys.get(i), ys.get(i + 1))
                && b == a + 1
                && a * 8 <= MAX_PAIR_OFFSET
            {
                self.code.emit(|e| e.stp(TMP1, TMP1, E, (a * 8) as i16));
                i += 2;
                continue;
            }
            self.tier2_store(Tier2Loc::Home(ys[i]), TMP1);
            i += 1;
        }
    }

    /// Advances `HTOP` over the `bytes` the region built since the last re-execution point
    /// (BeamAsm's `store_cons` / the post-increment stores of `put_tuple2`).
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_store_cons), OTP-29.1.1.
    pub fn emit_tier2_commit_htop(&mut self, bytes: i32) {
        if bytes != 0 {
            self.sub_signed(HTOP, HTOP, -i64::from(bytes));
        }
    }
}
