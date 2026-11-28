#![cfg(target_arch = "aarch64")]
use arinsal_term_test_symbols as _;

// This binary collects for real ([`erts_garbage_collect_nobump`] below), so it takes only the
// fragments of the shared support.
#[path = "common/ga.rs"]
mod common;

use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicUsize, Ordering},
};

use arinsal_a64::enc::Gpr;
use arinsal_beamasm::{
    ExitReason, ProcessHeader, SchedulerRegisters, enter_native,
    module::{ArgVal, BeamModuleAssembler, FinalizedModule},
    rt,
    types::{ArgType, TypedArg},
};

/// The process native code runs on: the native prefix at `c_p` and the `ERTS_PSFLG_*` word
/// at `offsetof(Process, state)`, which the garbage-collection fragment reads.
#[repr(C)]
struct TestProcess {
    header: ProcessHeader,
    state: u32,
}

const STATE_OFFSET: u32 = std::mem::offset_of!(TestProcess, state) as u32;

static MOVED_AREAS: OnceLock<Mutex<Vec<Box<[u64]>>>> = OnceLock::new();
static GC_CALLS: AtomicUsize = AtomicUsize::new(0);
static LAST_GC_LIVE: AtomicUsize = AtomicUsize::new(0);
/// One past the last stack word of the running case (`run_native`'s area end): the moving
/// collector relocates the stack words in `[stop, STACK_END)`.
static STACK_END: AtomicUsize = AtomicUsize::new(0);

/// The process-wide fragments (`ga`), built once as the VM builds them, with [`moving_gc`] as
/// `erts_garbage_collect_nobump`.
fn global_assembler() -> &'static arinsal_beamasm::beam_asm_global::BeamGlobalAssembler {
    static GLOBAL: OnceLock<arinsal_beamasm::beam_asm_global::BeamGlobalAssembler> =
        OnceLock::new();
    GLOBAL.get_or_init(|| common::global_assembler(STATE_OFFSET))
}

fn yield_entries() -> arinsal_beamasm::beam_asm_global::YieldEntries {
    global_assembler().yield_entries()
}

/// The process-wide fragments the arithmetic emitters call on their slow paths, which these
/// tests never take (their operands are smalls).
fn bif_fragments() -> arinsal_beamasm::raise_frag::BifFragments {
    global_assembler().bif_fragments()
}

/// `int eq(Eterm, Eterm)` (utils.c) of these cases: exact equality of two terms.
#[unsafe(no_mangle)]
extern "C" fn eq(a: u64, b: u64) -> i32 {
    i32::from(arinsal_term::exact_eq(
        rt::fixture_term(a),
        rt::fixture_term(b),
    ))
}

/// `Eterm add_stacktrace(Process *c_p, Eterm Value, Eterm exc)` (beam_common.c) of a byte
/// test: no stack trace is built, the value is returned as is.
#[unsafe(no_mangle)]
extern "C" fn add_stacktrace(_: *mut arinsal_beamasm::ProcessHeader, value: u64, _: u64) -> u64 {
    value
}

/// `erts_garbage_collect_nobump` of these cases: moves the heap to a new area and relocates
/// the `nobj` X roots in `objv` and the stack words.
#[unsafe(no_mangle)]
extern "C" fn erts_garbage_collect_nobump(
    header_pointer: *mut ProcessHeader,
    need_words: usize,
    objv: *mut u64,
    nobj: i32,
    _fcalls: i32,
) -> i32 {
    let live = usize::try_from(nobj).unwrap();
    LAST_GC_LIVE.store(live, Ordering::SeqCst);
    rt::process_header_mut(header_pointer, |header| {
        // `objv` is `load_x_reg_array`, the start of the register file.
        rt::scheduler_registers_mut(objv, |regs| {
            let old_heap = header.heap;
            let old_top = header.htop;
            let old_start = old_heap as usize;
            let old_end = old_top as usize;
            let used = (old_end - old_start) / std::mem::size_of::<u64>();
            let capacity = used + need_words + 64;
            let mut new_area = vec![0u64; capacity].into_boxed_slice();
            let new_heap = new_area.as_mut_ptr();
            rt::copy_words(old_heap, new_heap, used);
            for root in regs.x_reg_array.iter_mut().take(live.min(6)) {
                let mut word = root.tagged_word();
                relocate_test_root(&mut word, old_start, old_end, new_heap);
                *root = rt::fixture_term(word);
            }
            let mut slot = header.stop;
            while (slot as usize) < STACK_END.load(Ordering::SeqCst) {
                let mut word = 0;
                rt::copy_words(slot, &mut word, 1);
                relocate_test_root(&mut word, old_start, old_end, new_heap);
                rt::copy_words(&word, slot, 1);
                slot = slot.wrapping_add(1);
            }
            header.heap = new_heap;
            header.htop = new_heap.wrapping_add(used);
            header.hend = new_heap.wrapping_add(capacity);
            MOVED_AREAS
                .get_or_init(Default::default)
                .lock()
                .unwrap()
                .push(new_area);
            GC_CALLS.fetch_add(1, Ordering::SeqCst);
            0
        })
    })
}

fn relocate_test_root(root: &mut u64, old_start: usize, old_end: usize, new_heap: *mut u64) {
    let tag = *root & 7;
    if tag == 1 || tag == 2 {
        let pointer = (*root & !7) as usize;
        if (old_start..old_end).contains(&pointer) {
            *root = ((*root & !7).wrapping_add((new_heap as usize).wrapping_sub(old_start) as u64))
                | tag;
        }
    }
}

fn run_native(
    emit: impl FnOnce(&mut BeamModuleAssembler) -> Result<(), arinsal_beamasm::module::ModuleError>,
    setup: impl FnOnce(&mut [u64; 128], &mut ProcessHeader, &mut SchedulerRegisters),
) -> (
    ProcessHeader,
    [u64; arinsal_beamasm::ERTS_X_REGS_ALLOCATED],
    [u64; 128],
    usize,
) {
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(yield_entries());
    asm.set_bif_fragments(bif_fragments());
    asm.emit_i_func_label(1).unwrap();
    asm.emit_raw(|e| e.mov_reg(Gpr::x(24), Gpr::x(30))).unwrap();
    emit(&mut asm).unwrap();
    asm.emit_raw(|e| {
        e.mov_reg(Gpr::x(30), Gpr::x(24))?;
        e.mov_reg(Gpr::x(0), Gpr::xzr())?;
        e.ret(Gpr::x(30))
    })
    .unwrap();
    let module: FinalizedModule = asm.finalize().unwrap();
    let mut area = [0u64; 128];
    let base = area.as_mut_ptr();
    let stop = base.wrapping_add(area.len());
    STACK_END.store(stop as usize, Ordering::SeqCst);
    let hend = base.wrapping_add(96);
    let mut process = TestProcess {
        header: ProcessHeader {
            htop: base,
            stop,
            heap: base,
            hend,
            fcalls: 100,
            ..ProcessHeader::default()
        },
        state: 0,
    };
    let mut regs = SchedulerRegisters::default();
    setup(&mut area, &mut process.header, &mut regs);
    let result = enter_native(&mut process.header, &mut regs, &module.entry(1).unwrap());
    assert_eq!(result, ExitReason::Returned);
    (
        process.header,
        rt::fixture_words(&regs.x_reg_array).try_into().unwrap(),
        area,
        base as usize,
    )
}

fn word_ptr(words: &mut [u64], index: usize) -> *mut u64 {
    words.as_mut_ptr().wrapping_add(index)
}

fn native_put_list() {
    let (_, regs, heap, base) = run_native(
        |m| m.emit_put_list(ArgVal::X(0), ArgVal::X(1), ArgVal::X(2)),
        |_, _, regs| {
            regs.x_reg_array[0] = arinsal_beamasm::rt::fixture_term(tagged_small(13));
            regs.x_reg_array[1] = arinsal_beamasm::rt::fixture_term(0x3b);
        },
    );
    assert_eq!(regs[2], base as u64 | 1);
    assert_eq!(&heap[..2], &[tagged_small(13), 0x3b]);
}

fn native_put_tuple2() {
    let (_, regs, heap, base) = run_native(
        |m| m.emit_put_tuple2(ArgVal::X(3), &[ArgVal::X(0), ArgVal::Immediate(0x3b)]),
        |_, _, regs| {
            regs.x_reg_array[0] = arinsal_beamasm::rt::fixture_term(tagged_small(4));
        },
    );
    assert_eq!(regs[3], base as u64 | 2);
    assert_eq!(&heap[..3], &[2 << 6, tagged_small(4), 0x3b]);
}

fn native_get_list() {
    let (_, regs, _, _) = run_native(
        |m| m.emit_get_list(ArgVal::X(0), ArgVal::X(1), ArgVal::X(2)),
        |heap, _, regs| {
            heap[..2].copy_from_slice(&[tagged_small(8), 0x3b]);
            regs.x_reg_array[0] = arinsal_beamasm::rt::fixture_term(heap.as_ptr() as u64 | 1);
        },
    );
    assert_eq!((regs[1], regs[2]), (tagged_small(8), 0x3b));
}

#[test]
fn native_get_list_alias_survives_y_frame_return() {
    let (header, regs, _, base) = run_native(
        |m| {
            // The function's own Erlang frame, which `return` pops: erts pushes it in the
            // entry prologue (beam_asm_module.cpp emit_i_breakpoint_trampoline,
            // `emit_enter_erlang_frame`).
            m.emit_enter_frame()?;
            m.emit_is_tuple(ArgVal::X(0), 100)?;
            m.emit_test_arity(ArgVal::X(0), ArgVal::Immediate(2 << 6), 101)?;
            m.emit_get_tuple_element(ArgVal::X(0), 8, ArgVal::X(1))?;
            m.emit_get_tuple_element(ArgVal::X(0), 16, ArgVal::X(2))?;
            m.emit_is_nonempty_list(ArgVal::X(1), 102)?;
            m.emit_get_list(ArgVal::X(1), ArgVal::X(3), ArgVal::X(4))?;
            m.emit_is_nil(ArgVal::X(4), 103)?;
            m.emit_is_nil(ArgVal::X(2), 39)?;
            m.emit_i_func_label(39)?;
            m.emit_is_nonempty_list(ArgVal::X(2), 105)?;
            m.emit_get_list(ArgVal::X(2), ArgVal::X(3), ArgVal::X(2))?;
            m.emit_is_nil(ArgVal::X(2), 106)?;
            m.emit_is_list(ArgVal::X(1), 107)?;
            m.allocate_checked(2, 4)?;
            m.init_yregs(0, 1)?;
            m.move_(ArgVal::X(3), ArgVal::Y(1))?;
            m.emit_is_nonempty_list(ArgVal::X(1), 108)?;
            m.emit_get_list(ArgVal::X(1), ArgVal::X(0), ArgVal::X(2))?;
            m.emit_is_nonempty_list(ArgVal::X(2), 40)?;
            m.emit_i_func_label(40)?;
            m.emit_is_nil(ArgVal::X(2), 110)?;
            m.emit_test_heap(3, 2)?;
            m.emit_put_tuple2(ArgVal::X(0), &[ArgVal::Immediate(0x3b), ArgVal::X(1)])?;
            m.emit_test_heap(6, 1)?;
            m.emit_put_tuple2(
                ArgVal::X(1),
                &[ArgVal::Immediate(tagged_small(99)), ArgVal::Y(1)],
            )?;
            m.emit_put_tuple2(ArgVal::X(0), &[ArgVal::X(1), ArgVal::X(0)])?;
            m.deallocate(2)?;
            m.return_()?;
            for label in [100, 101, 102, 103, 105, 106, 107, 108, 110] {
                m.emit_i_func_label(label)?;
                m.move_(
                    ArgVal::Immediate(tagged_small(i64::from(label))),
                    ArgVal::X(0),
                )?;
                m.emit_raw(|e| {
                    e.mov_reg(Gpr::x(0), Gpr::xzr())?;
                    e.ret(Gpr::x(30))
                })?;
            }
            Ok(())
        },
        |heap, header, regs| {
            let base = heap.as_mut_ptr();
            heap[..7].copy_from_slice(&[
                2 << 6,
                base.wrapping_add(3) as u64 | 1,
                base.wrapping_add(5) as u64 | 1,
                (1 << 6) | 0x0b,
                0x3b,
                (2 << 6) | 0x0b,
                0x3b,
            ]);
            header.htop = word_ptr(heap, 7);
            header.stop = word_ptr(heap, 126);
            // The stack bottom's CP (erts `beam_normal_exit`): the function returns through its
            // own frame, so it never returns there.
            heap[126] = 0x1_0000;
            regs.x_reg_array[0] = arinsal_beamasm::rt::fixture_term(base as u64 | 2);
        },
    );

    assert_eq!(regs[0], (base + 13 * 8) as u64 | 2);
    let outer = regs[0];
    let value_tuple = rt::read_heap_word(outer, 1);
    let queue_tuple = rt::read_heap_word(outer, 2);
    assert_eq!(rt::read_heap_word(value_tuple, 1), tagged_small(99));
    assert_eq!(rt::read_heap_word(value_tuple, 2), (2 << 6) | 0x0b);
    assert_eq!(rt::read_heap_word(queue_tuple, 1), 0x3b);
    assert_eq!(
        rt::read_heap_word(queue_tuple, 2),
        (base + 3 * 8) as u64 | 1
    );
    assert_eq!(header.htop as usize, base + 16 * 8);
    // `return` popped the function's own frame; the bottom CP stays.
    assert_eq!(header.stop as usize, base + 126 * 8);
}

fn native_list_tail_survives_tuple_field_loads() {
    let (_, regs, _, base) = run_native(
        |m| {
            m.emit_get_list(ArgVal::X(0), ArgVal::X(3), ArgVal::X(4))?;
            m.emit_load_tuple_ptr(ArgVal::X(3), ArgVal::X(3))?;
            m.emit_get_tuple_element(ArgVal::X(3), 8, ArgVal::X(0))?;
            m.emit_i_plus(
                TypedArg::new(ArgVal::X(1), ArgType::ANY),
                TypedArg::new(ArgVal::X(0), ArgType::ANY),
                ArgVal::X(0),
            )?;
            m.emit_load_tuple_ptr(ArgVal::X(3), ArgVal::X(3))?;
            m.emit_get_tuple_element(ArgVal::X(3), 16, ArgVal::X(1))?;
            m.emit_i_plus(
                TypedArg::new(ArgVal::X(1), ArgType::ANY),
                TypedArg::new(ArgVal::Immediate(tagged_small(0)), ArgType::ANY),
                ArgVal::X(2),
            )?;
            m.move_(ArgVal::X(0), ArgVal::X(1))?;
            m.move_(ArgVal::X(4), ArgVal::X(0))
        },
        |heap, _, regs| {
            let base = heap.as_mut_ptr();
            heap[..5].copy_from_slice(&[
                2 << 6,
                tagged_small(3),
                tagged_small(4),
                base as u64 | 2,
                base.wrapping_add(6) as u64 | 1,
            ]);
            regs.x_reg_array[0] =
                arinsal_beamasm::rt::fixture_term(base.wrapping_add(3) as u64 | 1);
            regs.x_reg_array[1] = arinsal_beamasm::rt::fixture_term(tagged_small(2));
            regs.x_reg_array[2] = arinsal_beamasm::rt::fixture_term(tagged_small(0));
        },
    );
    assert_eq!(regs[0], (base as u64 + 48) | 1);
    assert_eq!(regs[1], tagged_small(5));
    assert_eq!(regs[2], tagged_small(4));
}

fn native_get_hd() {
    let (_, regs, _, _) = run_native(
        |m| m.emit_get_hd(ArgVal::X(0), ArgVal::X(1)),
        |heap, _, regs| {
            heap[0] = tagged_small(21);
            regs.x_reg_array[0] = arinsal_beamasm::rt::fixture_term(heap.as_ptr() as u64 | 1);
        },
    );
    assert_eq!(regs[1], tagged_small(21));
}

fn native_get_tl() {
    let (_, regs, _, _) = run_native(
        |m| m.emit_get_tl(ArgVal::X(0), ArgVal::X(1)),
        |heap, _, regs| {
            heap[1] = tagged_small(22);
            regs.x_reg_array[0] = arinsal_beamasm::rt::fixture_term(heap.as_ptr() as u64 | 1);
        },
    );
    assert_eq!(regs[1], tagged_small(22));
}

fn native_get_tuple_element() {
    let (_, regs, _, _) = run_native(
        |m| {
            m.emit_load_tuple_ptr(ArgVal::X(0), ArgVal::X(0))?;
            m.emit_get_tuple_element(ArgVal::X(0), 16, ArgVal::X(1))
        },
        |heap, _, regs| {
            heap[..3].copy_from_slice(&[(2 << 6) | 2, tagged_small(3), tagged_small(9)]);
            regs.x_reg_array[0] = arinsal_beamasm::rt::fixture_term(heap.as_ptr() as u64 | 2);
        },
    );
    assert_eq!(regs[1], tagged_small(9));
}

fn native_i_get_tuple_element2() {
    let (_, regs, _, _) = run_native(
        |m| m.emit_i_get_tuple_element2(ArgVal::X(0), 8, ArgVal::X(1)),
        |heap, _, regs| {
            heap[1] = tagged_small(31);
            regs.x_reg_array[0] = arinsal_beamasm::rt::fixture_term(heap.as_ptr() as u64);
        },
    );
    assert_eq!(regs[1], tagged_small(31));
}

fn native_load_tuple_ptr() {
    let (_, regs, _, base) = run_native(
        |m| m.emit_load_tuple_ptr(ArgVal::X(0), ArgVal::X(1)),
        |heap, _, regs| {
            regs.x_reg_array[0] = arinsal_beamasm::rt::fixture_term(heap.as_ptr() as u64 | 2);
        },
    );
    // OTP leaves the tagged source register alone and parks the untagged
    // pointer in ARG1 (x0), not in an X register.
    assert_eq!(regs[0], base as u64 | 2);
    // X1 keeps its initial value.
    assert_eq!(regs[1], arinsal_term::Term::NIL.tagged_word());
}

#[test]
fn tuple_pointer_operation_preserves_y_root_across_moving_gc() {
    GC_CALLS.store(0, Ordering::SeqCst);
    let (_, regs, _, _) = run_native(
        |m| {
            m.move_(ArgVal::X(0), ArgVal::Y(0))?;
            m.emit_load_tuple_ptr(ArgVal::Y(0), ArgVal::Y(0))?;
            m.emit_test_heap(100, 1)?;
            m.move_(ArgVal::Y(0), ArgVal::X(1))
        },
        |area, header, regs| {
            area[..3].copy_from_slice(&[2 << 6, tagged_small(41), tagged_small(42)]);
            header.htop = word_ptr(area, 3);
            header.hend = word_ptr(area, 4);
            header.stop = word_ptr(area, 8);
            regs.x_reg_array[0] = arinsal_beamasm::rt::fixture_term(area.as_ptr() as u64 | 2);
        },
    );
    assert_eq!(GC_CALLS.load(Ordering::SeqCst), 1);
    assert_eq!(regs[0], regs[1]);
    assert_eq!(rt::read_heap_word(regs[1], 2), tagged_small(42));
}

fn native_set_tuple_element() {
    let (_, _, heap, _) = run_native(
        |m| m.emit_set_tuple_element(ArgVal::X(1), ArgVal::X(0), 16),
        |heap, _, regs| {
            heap[2] = tagged_small(1);
            regs.x_reg_array[0] = arinsal_beamasm::rt::fixture_term(heap.as_ptr() as u64 | 2);
            regs.x_reg_array[1] = arinsal_beamasm::rt::fixture_term(tagged_small(42));
        },
    );
    assert_eq!(heap[2], tagged_small(42));
}

fn native_update_record() {
    let (_, regs, heap, base) = run_native(
        |m| {
            m.emit_update_record(
                false,
                ArgVal::X(0),
                ArgVal::X(1),
                2,
                &[(2, ArgVal::Immediate(0x3b))],
            )
        },
        |heap, header, regs| {
            heap[..3].copy_from_slice(&[(2 << 6) | 2, tagged_small(5), tagged_small(6)]);
            header.htop = word_ptr(heap, 3);
            regs.x_reg_array[0] = arinsal_beamasm::rt::fixture_term(heap.as_ptr() as u64 | 2);
        },
    );
    assert_eq!(regs[1], (base + 24) as u64 | 2);
    assert_eq!(&heap[3..6], &[(2 << 6) | 2, tagged_small(5), 0x3b]);
}

fn native_update_record_reuse(value: u64) -> (u64, u64, usize, Vec<u64>) {
    let (header, regs, heap, base) = run_native(
        |m| m.emit_update_record(true, ArgVal::X(0), ArgVal::X(1), 2, &[(2, ArgVal::X(2))]),
        |heap, header, regs| {
            heap[..3].copy_from_slice(&[(2 << 6) | 2, tagged_small(5), tagged_small(6)]);
            header.htop = word_ptr(heap, 3);
            regs.x_reg_array[0] = arinsal_beamasm::rt::fixture_term(heap.as_ptr() as u64 | 2);
            regs.x_reg_array[1] = arinsal_beamasm::rt::fixture_term(0x1234);
            regs.x_reg_array[2] = arinsal_beamasm::rt::fixture_term(value);
        },
    );
    (
        regs[1],
        base as u64,
        header.htop as usize - base,
        heap[..6].to_vec(),
    )
}

fn native_update_record_reuse_same_value_returns_source() {
    let (result, base, used, heap) = native_update_record_reuse(tagged_small(6));
    assert_eq!(result, base | 2);
    assert_eq!(used, 24);
    assert_eq!(&heap[3..6], &[0; 3]);
}

fn native_update_record_reuse_other_value_copies() {
    let (result, base, used, heap) = native_update_record_reuse(tagged_small(7));
    assert_eq!(result, (base + 24) | 2);
    assert_eq!(used, 48);
    assert_eq!(
        &heap[3..6],
        &[(2 << 6) | 2, tagged_small(5), tagged_small(7)]
    );
}

fn native_update_record_large_copies_every_word() {
    const ARITY: usize = 25;
    let updates = [
        (3, ArgVal::X(2)),
        (4, ArgVal::X(3)),
        (20, ArgVal::Immediate(0x3b)),
        (25, ArgVal::X(2)),
    ];
    let (header, regs, heap, base) = run_native(
        |m| m.emit_update_record(false, ArgVal::X(0), ArgVal::X(1), ARITY as u32, &updates),
        |heap, header, regs| {
            heap[0] = ((ARITY as u64) << 6) | 2;
            for (index, word) in heap.iter_mut().enumerate().take(ARITY + 1).skip(1) {
                *word = tagged_small(index as i64);
            }
            header.htop = word_ptr(heap, ARITY + 1);
            regs.x_reg_array[0] = arinsal_beamasm::rt::fixture_term(heap.as_ptr() as u64 | 2);
            regs.x_reg_array[2] = arinsal_beamasm::rt::fixture_term(tagged_small(300));
            regs.x_reg_array[3] = arinsal_beamasm::rt::fixture_term(tagged_small(400));
        },
    );
    let copy = base + (ARITY + 1) * 8;
    assert_eq!(regs[1], copy as u64 | 2);
    assert_eq!(header.htop as usize, copy + (ARITY + 1) * 8);
    assert_eq!(
        &heap[..=ARITY],
        &{
            let mut original = vec![((ARITY as u64) << 6) | 2];
            original.extend((1..=ARITY).map(|index| tagged_small(index as i64)));
            original
        }[..]
    );
    let mut expected = heap[..=ARITY].to_vec();
    expected[3] = tagged_small(300);
    expected[4] = tagged_small(400);
    expected[20] = 0x3b;
    expected[25] = tagged_small(300);
    assert_eq!(&heap[ARITY + 1..2 * (ARITY + 1)], &expected[..]);
}

fn native_update_record_in_place_reuses_young_tuple() {
    let (header, regs, heap, base) = run_native(
        |m| m.emit_update_record_in_place(ArgVal::X(0), ArgVal::X(1), 2, &[(2, ArgVal::X(2))]),
        |heap, header, regs| {
            heap[..3].copy_from_slice(&[(2 << 6) | 2, tagged_small(5), tagged_small(6)]);
            header.htop = word_ptr(heap, 3);
            header.high_water = word_ptr(heap, 0);
            regs.x_reg_array[0] = arinsal_beamasm::rt::fixture_term(heap.as_ptr() as u64 | 2);
            regs.x_reg_array[2] = arinsal_beamasm::rt::fixture_term(tagged_small(42));
        },
    );
    assert_eq!(regs[1], base as u64 | 2);
    assert_eq!(
        &heap[..3],
        &[(2 << 6) | 2, tagged_small(5), tagged_small(42)]
    );
    assert_eq!(header.htop as usize, base + 24);
}

fn native_update_record_in_place_copies_old_tuple() {
    let (header, regs, heap, base) = run_native(
        |m| m.emit_update_record_in_place(ArgVal::X(0), ArgVal::X(1), 2, &[(2, ArgVal::X(2))]),
        |heap, header, regs| {
            heap[..3].copy_from_slice(&[(2 << 6) | 2, tagged_small(5), tagged_small(6)]);
            header.htop = word_ptr(heap, 3);
            header.high_water = word_ptr(heap, 3);
            regs.x_reg_array[0] = arinsal_beamasm::rt::fixture_term(heap.as_ptr() as u64 | 2);
            regs.x_reg_array[2] = arinsal_beamasm::rt::fixture_term(tagged_small(42));
        },
    );
    assert_eq!(regs[1], (base + 24) as u64 | 2);
    assert_eq!(
        &heap[..3],
        &[(2 << 6) | 2, tagged_small(5), tagged_small(6)]
    );
    assert_eq!(
        &heap[3..6],
        &[(2 << 6) | 2, tagged_small(5), tagged_small(42)]
    );
    assert_eq!(header.htop as usize, base + 48);
}

fn native_test_heap() {
    let before = GC_CALLS.load(Ordering::SeqCst);
    let (header, regs, _, base) = run_native(
        |m| m.emit_test_heap(1, 1),
        |heap, header, regs| {
            heap[..2].copy_from_slice(&[(1 << 6) | 2, tagged_small(77)]);
            header.htop = word_ptr(heap, 2);
            header.stop = word_ptr(heap, 2);
            header.hend = word_ptr(heap, 2);
            regs.x_reg_array[0] = arinsal_beamasm::rt::fixture_term(heap.as_ptr() as u64 | 2);
        },
    );
    assert!(GC_CALLS.load(Ordering::SeqCst) > before);
    assert_ne!(header.heap as usize, base);
    assert_eq!(header.heap as u64, regs[0] & !7);
    let moved_value = rt::read_heap_word(regs[0], 1);
    assert_eq!(moved_value, tagged_small(77));
}

fn native_allocate_heap() {
    let before = GC_CALLS.load(Ordering::SeqCst);
    let (header, _, _, _) = run_native(
        |m| m.emit_allocate_heap(1, 1, 1),
        |heap, header, _| {
            header.htop = word_ptr(heap, 2);
            header.stop = word_ptr(heap, 2);
            header.hend = word_ptr(heap, 2);
        },
    );
    assert!(GC_CALLS.load(Ordering::SeqCst) > before);
    assert_eq!(header.htop as usize - header.heap as usize, 16);
}

fn native_allocate_heap_zero() {
    let before = GC_CALLS.load(Ordering::SeqCst);
    let (header, _, area, _) = run_native(
        |m| m.emit_allocate_heap_zero(1, 1, 1),
        |heap, header, _| {
            header.htop = word_ptr(heap, 2);
            header.stop = word_ptr(heap, 2);
            header.hend = word_ptr(heap, 2);
        },
    );
    assert!(GC_CALLS.load(Ordering::SeqCst) > before);
    // Stack remains at the old test address; the slot below its original top is initialized.
    assert_eq!(area[1], 0x3b);
    let _ = header;
}

fn native_test_heap_with_more_than_six_live_registers() {
    let before = GC_CALLS.load(Ordering::SeqCst);
    let (_, _, _, _) = run_native(
        |m| m.emit_test_heap(1, 7),
        |heap, header, _| {
            header.htop = word_ptr(heap, 2);
            header.stop = word_ptr(heap, 2);
            header.hend = word_ptr(heap, 2);
        },
    );
    assert!(GC_CALLS.load(Ordering::SeqCst) > before);
    assert_eq!(LAST_GC_LIVE.load(Ordering::SeqCst), 7);
}

fn tagged_small(value: i64) -> u64 {
    ((value as u64) << 4) | 15
}

#[test]
fn native_construction_and_access_ops() {
    native_put_list();
    native_put_tuple2();
    native_get_list();
    native_list_tail_survives_tuple_field_loads();
    native_get_hd();
    native_get_tl();
    native_get_tuple_element();
    native_i_get_tuple_element2();
    native_load_tuple_ptr();
    native_set_tuple_element();
    native_update_record();
    native_update_record_reuse_same_value_returns_source();
    native_update_record_reuse_other_value_copies();
    native_update_record_large_copies_every_word();
    native_update_record_in_place_reuses_young_tuple();
    native_update_record_in_place_copies_old_tuple();
}

#[test]
fn native_heap_checks_collect_moving_live_roots() {
    native_test_heap();
    native_allocate_heap();
    native_allocate_heap_zero();
    native_test_heap_with_more_than_six_live_registers();
}

extern "C" fn small_counter() -> u64 {
    123_456_789
}

extern "C" fn big_counter() -> u64 {
    1 << 62
}

// `os:perf_counter/0` tags a small counter and boxes a larger one as a one-digit bignum.
#[cfg(target_arch = "aarch64")]
#[test]
fn native_perf_counter() {
    let (_, regs, _, _) = run_native(
        |m| m.emit_i_perf_counter(small_counter as *const () as usize),
        |_, _, _| {},
    );
    assert_eq!(regs[0], tagged_small(123_456_789));

    let (header, regs, heap, base) = run_native(
        |m| m.emit_i_perf_counter(big_counter as *const () as usize),
        |_, _, _| {},
    );
    assert_eq!(regs[0], base as u64 | 2);
    assert_eq!(heap[0], (1 << 6) | 0x08);
    assert_eq!(heap[1], 1 << 62);
    assert_eq!(header.htop as usize, base + 16);
}
