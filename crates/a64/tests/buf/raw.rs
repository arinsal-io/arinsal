use arinsal_a64::buf::{CodeBuffer, Label, LabelTable};
#[cfg(target_arch = "aarch64")]
use arinsal_a64::enc::Shift;
use arinsal_a64::enc::{Cond, Gpr};
#[cfg(target_arch = "aarch64")]
use arinsal_a64::exec::CodeMemory;
use similar_asserts::assert_eq;

fn disp(words: &[u32], index: usize, shift: u8, bits: u8) -> i64 {
    let raw = (words[index] >> shift) & ((1_u32 << bits) - 1);
    let sign = 1_u32 << (bits - 1);
    let signed = ((raw ^ sign) as i32 - sign as i32) as i64;
    signed * 4
}

fn adr_disp(word: u32) -> i64 {
    let raw = ((word >> 29) & 3) | (((word >> 5) & 0x7ffff) << 2);
    (((raw << 11) as i32) >> 11) as i64
}

fn assert_forward_veneer(words: &[u32], labels: &LabelTable, veneer: usize, target: Label) {
    assert_eq!(words[veneer] & 0xff00_001f, 0x5800_000e);
    assert_eq!(words[veneer + 1], 0xd61f_01c0);
    let site = veneer * 4 + disp(words, veneer, 5, 19) as usize;
    assert_eq!(site % 8, 0);
    let mut text = words.to_vec();
    let base = 0x1000_0000;
    labels.relocate(&mut text, base);
    let pointer = u64::from(text[site / 4]) | (u64::from(text[site / 4 + 1]) << 32);
    assert_eq!(pointer as usize, base + labels[&target]);
}

#[test]
fn forward_and_backward_fixups_cover_each_branch_form() {
    let mut b = CodeBuffer::new();
    let forward = b.new_label();
    b.b(forward);
    b.bl(forward);
    b.b_cond(Cond::Eq, forward);
    b.cbz(Gpr::x(0), forward);
    b.cbnz(Gpr::w(1), forward);
    b.tbz(Gpr::x(2), 4, forward);
    b.tbnz(Gpr::w(3), 7, forward);
    b.adr(Gpr::x(4), forward);
    b.word(0xd503_201f);
    b.bind(forward);
    let backward = b.new_label();
    b.bind(backward);
    b.b(backward);
    b.bl(backward);
    b.b_cond(Cond::Ne, backward);
    b.cbz(Gpr::x(0), backward);
    b.cbnz(Gpr::w(1), backward);
    b.tbz(Gpr::x(2), 4, backward);
    b.tbnz(Gpr::w(3), 7, backward);
    b.adr(Gpr::x(4), backward);
    let (words, labels) = b.finish_with_labels().unwrap();
    let f = labels[&forward] as i64;
    for index in 0..7 {
        assert_eq!(
            disp(
                &words,
                index,
                if index < 2 { 0 } else { 5 },
                if index == 0 || index == 1 {
                    26
                } else if index < 5 {
                    19
                } else {
                    14
                }
            ),
            f - (index * 4) as i64
        );
    }
    assert_eq!(adr_disp(words[7]), 8); // ADR to forward label.
    let back = labels[&backward] as i64;
    assert_eq!(disp(&words, 9, 0, 26), back - 36);
    assert_eq!(disp(&words, 11, 5, 19), back - 44);
    assert_eq!(disp(&words, 14, 5, 14), back - 56);
    assert_eq!(adr_disp(words[16]), back - 64);
}

#[test]
fn short_branch_uses_veneer_when_target_is_too_far() {
    let mut b = CodeBuffer::new();
    let target = b.new_label();
    b.tbz(Gpr::x(0), 1, target);
    for i in 0..10_000 {
        b.word(0xd503_201f);
        if i % 768 == 767 {
            b.check_pending_stubs();
        }
    }
    b.check_pending_stubs();
    b.bind(target);
    let (words, labels) = b.finish_with_labels().unwrap();
    let veneer_delta = disp(&words, 0, 5, 14);
    assert!(veneer_delta.abs() < 32 * 1024);
    let veneer = veneer_delta as usize / 4;
    assert_forward_veneer(&words, &labels, veneer, target);
}

#[test]
fn beam_label_tbnz_uses_reach_limited_veneer() {
    let mut b = CodeBuffer::new();
    let target = b.new_label();
    b.mark_beam_label(target);
    b.tbnz(Gpr::x(25), 0, target);
    for i in 0..10_240 {
        b.word(0xd503_201f);
        if i % 1024 == 1023 {
            b.check_pending_stubs();
        }
    }
    b.bind(target);
    let (words, labels) = b.finish_with_labels().unwrap();
    let delta = disp(&words, 0, 5, 14);
    assert!(delta.abs() < 32 * 1024);
    let veneer = delta as usize / 4;
    assert_forward_veneer(&words, &labels, veneer, target);
}

#[test]
fn nearby_forward_beam_label_binds_veneer_anchor_in_place() {
    let mut b = CodeBuffer::new();
    let target = b.new_label();
    b.mark_beam_label(target);
    b.tbnz(Gpr::x(25), 1, target);
    for _ in 0..32 {
        b.word(0xd503_201f);
    }
    b.bind(target);

    let (words, labels) = b.finish_with_labels().unwrap();
    assert_eq!(disp(&words, 0, 5, 14), labels[&target] as i64);
}

#[test]
fn conditional_branch_uses_veneer_past_one_megabyte() {
    let mut b = CodeBuffer::new();
    let target = b.new_label();
    b.b_cond(Cond::Eq, target);
    for i in 0..270_000 {
        b.word(0xd503_201f);
        if i % 1024 == 1023 {
            b.check_pending_stubs();
        }
    }
    b.bind(target);
    let (words, labels) = b.finish_with_labels().unwrap();
    let veneer = disp(&words, 0, 5, 19) as usize / 4;
    assert!(veneer * 4 < 1024 * 1024);
    assert_forward_veneer(&words, &labels, veneer, target);
}

#[test]
fn literal_pool_stays_in_range_after_more_than_one_megabyte() {
    let mut b = CodeBuffer::new();
    b.ldr_literal(Gpr::x(0), 0x1234_5678_9abc_def0);
    for i in 0..270_000 {
        b.word(0xd503_201f);
        if i % 1024 == 1023 {
            b.check_pending_stubs();
        }
    }
    let words = b.finish().unwrap();
    let pool_off = disp(&words, 0, 5, 19);
    assert!(pool_off.abs() < 1 << 20);
    let pool_index = pool_off as usize / 4;
    assert_eq!(
        words[pool_index] as u64 | ((words[pool_index + 1] as u64) << 32),
        0x1234_5678_9abc_def0
    );
}

#[test]
fn a_flushed_constant_can_make_the_next_constant_due() {
    let mut buffer = CodeBuffer::new();
    buffer.ldr_literal(Gpr::x(0), 0x1234_5678_9abc_def0);
    buffer.ldr_literal(Gpr::x(1), 0xfedc_ba98_7654_3210);
    let reach = 32 * 1024;
    let range = 16;
    while buffer.offset() < reach - range - 4 {
        buffer.word(0xd503_201f);
    }

    // The aligned first constant advances the cursor far enough for the next one to be due.
    buffer.flush_pending_stubs(range);
    let stub_end = buffer.offset();
    let words = buffer.finish().unwrap();
    let second_constant = (4 + disp(&words, 1, 5, 19)) as usize;
    assert_eq!(stub_end, reach);
    assert_eq!(second_constant, stub_end - 8);
}

#[test]
fn literal_pool_uses_the_32k_reach_of_erts_constants() {
    let mut b = CodeBuffer::new();
    b.ldr_literal(Gpr::x(17), 0x1234_5678_9abc_def0);
    for i in 0..30_000 {
        b.word(0xd503_201f);
        if i % 1024 == 1023 {
            b.check_pending_stubs();
        }
    }
    let words = b.finish().unwrap();
    assert!(disp(&words, 0, 5, 19).abs() < 32 * 1024);
}

#[cfg(target_arch = "aarch64")]
#[test]
fn generated_function_executes_forward_branch_loop_and_literal() {
    let mut b = CodeBuffer::new();
    let init = b.new_label();
    let loop_label = b.new_label();
    b.b(init);
    b.word(0xd420_0000); // unreachable BRK
    b.bind(loop_label);
    b.emit(|e| e.sub_reg(Gpr::x(0), Gpr::x(0), Gpr::x(1), Shift::Lsl, 0));
    b.cbnz(Gpr::x(0), loop_label);
    b.emit(|e| {
        e.ret(Gpr::x(30))?;
        Ok(())
    });
    b.bind(init);
    b.emit(|e| e.mov_const(Gpr::x(0), 3));
    b.ldr_literal(Gpr::x(1), 1);
    b.b(loop_label);
    let words = b.finish().unwrap();
    let allocator = arinsal_asmjit::JitAllocator::new(!cfg!(target_os = "macos")).unwrap();
    arinsal_asmjit::init_allocator(allocator);
    let mut memory = CodeMemory::new(words.len() * 4).unwrap();
    memory
        .write_bytes(
            0,
            &words
                .iter()
                .flat_map(|w| w.to_le_bytes())
                .collect::<Vec<_>>(),
        )
        .unwrap();
    // SAFETY: the generated function uses the AArch64 C ABI with no arguments and returns u64.
    let f: extern "C" fn() -> u64 = unsafe { memory.entry(0).get() };
    assert_eq!(f(), 0);
}

/// erts `emit_i_flush_stubs` restarts the stub check interval, so the per-instruction check
/// cannot place a veneer between a function's `ErtsCodeInfo` and its entry.
#[test]
fn function_boundary_flush_keeps_stubs_out_of_the_next_prologue() {
    let interval = arinsal_a64::buf::STUB_CHECK_INTERVAL;
    // Function boundaries around the point where the pending veneer falls due.
    for boundary in (32 * 1024 - 3 * interval..32 * 1024 - interval).step_by(4) {
        let mut b = CodeBuffer::new();
        let target = b.new_label();
        b.mark_beam_label(target);
        b.tbnz(Gpr::x(25), 0, target);
        while b.offset() < boundary {
            b.word(0xd503_201f);
        }
        b.flush_stubs_before_function();
        let prologue = b.offset();
        // A 40-byte prologue with the stub check before each instruction, as the loader runs it.
        for _ in 0..10 {
            b.check_pending_stubs();
            b.word(0xd503_201f);
        }
        assert_eq!(
            b.offset(),
            prologue + 40,
            "stub inside the prologue at {boundary}"
        );
        for i in 0..2048 {
            b.word(0xd503_201f);
            if i % 256 == 255 {
                b.check_pending_stubs();
            }
        }
        b.bind(target);
        let (words, labels) = b.finish_with_labels().unwrap();
        let veneer = disp(&words, 0, 5, 14) as usize / 4;
        assert_forward_veneer(&words, &labels, veneer, target);
    }
}
