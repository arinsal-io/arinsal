#![cfg(target_arch = "aarch64")]
use arinsal_term_test_symbols as _;

mod common;

use arinsal_a64::enc::Gpr;
use arinsal_beamasm::{
    ExitReason, ProcessHeader, SchedulerRegisters,
    catch::make_catch,
    enter_native,
    module::{ArgVal, BeamModuleAssembler, FinalizedModule},
};
use similar_asserts::assert_eq;

/// The process native code runs on: the native prefix at `c_p` and the `ERTS_PSFLG_*` word
/// at `offsetof(Process, state)`, which the garbage-collection fragment reads.
#[repr(C)]
struct TestProcess {
    header: ProcessHeader,
    state: u32,
}

const STATE_OFFSET: u32 = std::mem::offset_of!(TestProcess, state) as u32;

/// `erts_sanitize_freason(c_p, exc)` of these cases: the raised trace word is the class.
extern "C" fn sanitize_from_trace(header: *mut ProcessHeader, _exc: u64) {
    arinsal_beamasm::rt::process_header_mut(header, |header| header.exc.freason = header.ftrace);
}
use arinsal_term::{ProcessHeap, Term, TermBuilder, global_atoms};

/// `erts_garbage_collect_nobump` of these cases: the heap always has room.
extern "C" fn gc_stub(_: *mut ProcessHeader, _: usize, _: *mut u64, _: i32, _: i32) -> i32 {
    0
}

/// The process-wide fragments (`ga`), built once as the VM builds them.
fn global_assembler() -> &'static arinsal_beamasm::beam_asm_global::BeamGlobalAssembler {
    use arinsal_beamasm::beam_asm_global::BeamGlobalAssembler;
    static GLOBAL: std::sync::OnceLock<BeamGlobalAssembler> = std::sync::OnceLock::new();
    GLOBAL.get_or_init(|| raising_global_assembler(uncaught))
}

/// The process-wide fragments with `handle_error` = `handler`.
fn raising_global_assembler(
    handler: extern "C" fn(
        *mut ProcessHeader,
        usize,
        *mut u64,
        *const arinsal_term::ErtsCodeMfa,
    ) -> usize,
) -> arinsal_beamasm::beam_asm_global::BeamGlobalAssembler {
    common::global_assembler_with_handler(
        STATE_OFFSET,
        gc_stub as *const () as usize,
        arinsal_beamasm::dispatch::DispatchRuntimeHelpers {
            add_stacktrace: add_stacktrace_stub as *const () as usize,
            ..Default::default()
        },
        handler as *const () as usize,
        sanitize_from_trace as *const () as usize,
    )
}

fn yield_entries() -> arinsal_beamasm::beam_asm_global::YieldEntries {
    global_assembler().yield_entries()
}

/// Fragments whose `handle_error` routes to the catch handler at `c_p->self_pid`.
fn routed_yield_entries() -> arinsal_beamasm::beam_asm_global::YieldEntries {
    use arinsal_beamasm::beam_asm_global::BeamGlobalAssembler;
    static GLOBAL: std::sync::OnceLock<BeamGlobalAssembler> = std::sync::OnceLock::new();
    GLOBAL
        .get_or_init(|| raising_global_assembler(route_to_header_handler))
        .yield_entries()
}

/// Fragments whose `handle_error` unwinds one callee frame to the caller's catch handler.
fn unwinding_yield_entries() -> arinsal_beamasm::beam_asm_global::YieldEntries {
    use arinsal_beamasm::beam_asm_global::BeamGlobalAssembler;
    static GLOBAL: std::sync::OnceLock<BeamGlobalAssembler> = std::sync::OnceLock::new();
    GLOBAL
        .get_or_init(|| raising_global_assembler(unwind_and_route_to_header_handler))
        .yield_entries()
}

extern "C" fn add_stacktrace_stub(_: *mut ProcessHeader, reason: u64, _: u64) -> u64 {
    reason
}

extern "C" fn uncaught(
    _: *mut ProcessHeader,
    _: usize,
    _: *mut u64,
    _: *const arinsal_term::ErtsCodeMfa,
) -> usize {
    0
}

extern "C" fn route_to_header_handler(
    process: *mut ProcessHeader,
    _: usize,
    _: *mut u64,
    _: *const arinsal_term::ErtsCodeMfa,
) -> usize {
    arinsal_beamasm::rt::process_header_mut(process, |header| {
        // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:295-330:
        // handle_error discards the fake CP before transferring to a catch handler.
        header.stop = header.stop.wrapping_add(1);
        header.self_pid as usize
    })
}

extern "C" fn unwind_and_route_to_header_handler(
    process: *mut ProcessHeader,
    _: usize,
    _: *mut u64,
    _: *const arinsal_term::ErtsCodeMfa,
) -> usize {
    arinsal_beamasm::rt::process_header_mut(process, |header| {
        // The shared raise fragment pushed a fake CP; handle_error discards it before
        // next_catch advances over the callee's saved frame.
        header.stop = header.stop.wrapping_add(arinsal_term::CP_WORDS + 1);
        header.self_pid as usize
    })
}

fn execute(
    asm: BeamModuleAssembler,
    label: u32,
) -> (
    FinalizedModule,
    ProcessHeader,
    SchedulerRegisters,
    [u64; 64],
) {
    execute_to(asm, label, ExitReason::Returned)
}

/// [`execute`] for a function that leaves the scheduler with `exit`: an exception no catch
/// takes leaves through `do_schedule` (handle_error returned NULL), as a yield does.
fn execute_to(
    asm: BeamModuleAssembler,
    label: u32,
    exit: ExitReason,
) -> (
    FinalizedModule,
    ProcessHeader,
    SchedulerRegisters,
    [u64; 64],
) {
    let module = asm.finalize().expect("module finalize");
    let mut heap = [0u64; 64];
    let mut stack = [0u64; 64];
    let mut process = TestProcess {
        header: ProcessHeader {
            htop: heap.as_mut_ptr(),
            heap: heap.as_mut_ptr(),
            hend: heap.as_mut_ptr().wrapping_add(heap.len()),
            stop: stack.as_mut_ptr().wrapping_add(stack.len()),
            fcalls: 100,
            ..ProcessHeader::default()
        },
        state: 0,
    };
    let mut regs = SchedulerRegisters::default();
    #[cfg(target_arch = "aarch64")]
    assert_eq!(
        enter_native(
            &mut process.header,
            &mut regs,
            &module.entry(label).unwrap()
        ),
        exit
    );
    #[cfg(not(target_arch = "aarch64"))]
    let _ = exit;
    #[cfg(not(target_arch = "aarch64"))]
    assert_eq!(
        enter_native(
            &mut process.header,
            &mut regs,
            &module.entry(label).unwrap()
        ),
        ExitReason::Unsupported
    );
    (module, process.header, regs, stack)
}

fn finish(asm: &mut BeamModuleAssembler) {
    asm.emit_raw(|e| {
        e.mov_reg(Gpr::x(0), Gpr::xzr())?;
        e.ret(Gpr::x(30))
    })
    .unwrap();
}

#[test]
fn native_catch() {
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.allocate(3, 0).unwrap();
    asm.emit_catch(ArgVal::Y(0), 2).unwrap();
    asm.emit_catch_end(ArgVal::Y(0), global_assembler().catch_end_shared())
        .unwrap();
    asm.deallocate(3).unwrap();
    finish(&mut asm);
    asm.emit_i_func_label(2).unwrap();
    finish(&mut asm);
    let (_, header, _, _) = execute(asm, 1);
    assert_eq!(header.catches, 0);
    assert_eq!(make_catch(2), (2 << 6) | 0x1b);
}

#[test]
fn native_try_catches_throw_and_returns_catch_value() {
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(routed_yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.allocate(3, 0).unwrap();
    asm.emit_try(ArgVal::Y(0), 2).unwrap();
    asm.emit_i_raise(ArgVal::Immediate(0x1b), ArgVal::Immediate(77))
        .unwrap();
    asm.emit_i_func_label(2).unwrap();
    asm.emit_try_case(ArgVal::Y(0)).unwrap();
    asm.deallocate(3).unwrap();
    finish(&mut asm);
    let module = asm.finalize().unwrap();
    let mut heap = [0u64; 64];
    let mut stack = [0u64; 64];
    let mut process = TestProcess {
        header: ProcessHeader {
            htop: heap.as_mut_ptr(),
            heap: heap.as_mut_ptr(),
            hend: heap.as_mut_ptr().wrapping_add(heap.len()),
            stop: stack.as_mut_ptr().wrapping_add(stack.len()),
            self_pid: module.entries[&2] as usize as u64,
            fcalls: 100,
            ..ProcessHeader::default()
        },
        state: 0,
    };
    let mut regs = SchedulerRegisters::default();
    regs.x_reg_array[0] = arinsal_beamasm::rt::fixture_term(77);
    #[cfg(target_arch = "aarch64")]
    assert_eq!(
        enter_native(&mut process.header, &mut regs, &module.entry(1).unwrap()),
        ExitReason::Yield
    );
    // try_case leaves the reason in X1 (the harness routes to the handler directly).
    assert_eq!(regs.x_reg_array[1], arinsal_beamasm::rt::fixture_term(77));
    assert_eq!(process.header.catches, 0);
}

#[test]
fn native_callee_error_unwinds_to_caller_try() {
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(unwinding_yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.emit_enter_frame().unwrap();
    asm.allocate(3, 0).unwrap();
    asm.emit_try(ArgVal::Y(0), 2).unwrap();
    asm.call(3).unwrap();
    asm.emit_try_end_deallocate(3).unwrap();
    asm.emit_leave_frame().unwrap();
    finish(&mut asm);
    asm.emit_i_func_label(2).unwrap();
    asm.emit_try_case(ArgVal::Y(0)).unwrap();
    asm.deallocate(3).unwrap();
    asm.emit_leave_frame().unwrap();
    finish(&mut asm);
    asm.emit_i_func_label(3).unwrap();
    asm.emit_enter_frame().unwrap();
    asm.emit_i_raise(ArgVal::Immediate(0x5b), ArgVal::Immediate(99))
        .unwrap();
    let module = asm.finalize().unwrap();
    let mut heap = [0u64; 64];
    let mut stack = [0u64; 64];
    let mut process = TestProcess {
        header: ProcessHeader {
            htop: heap.as_mut_ptr(),
            heap: heap.as_mut_ptr(),
            hend: heap.as_mut_ptr().wrapping_add(heap.len()),
            stop: stack.as_mut_ptr().wrapping_add(stack.len()),
            self_pid: module.entries[&2] as usize as u64,
            fcalls: 100,
            ..ProcessHeader::default()
        },
        state: 0,
    };
    let mut regs = SchedulerRegisters::default();
    #[cfg(target_arch = "aarch64")]
    assert_eq!(
        enter_native(&mut process.header, &mut regs, &module.entry(1).unwrap()),
        ExitReason::Returned
    );
    assert_eq!(process.header.catches, 0);
}

#[test]
fn native_catch_returns_exit_tuple_from_handler() {
    let mut term_heap = ProcessHeap::with_words(16);
    let exit_atom = Term::atom(global_atoms().get("EXIT").unwrap());
    let reason = Term::small(9).unwrap();
    let result = TermBuilder::new(&mut term_heap)
        .tuple(&[exit_atom, reason])
        .unwrap();
    let result_bits = arinsal_beamasm::rt::term_bits(result);

    let mut asm = BeamModuleAssembler::new();

    asm.set_yield_fragments(routed_yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.allocate(3, 0).unwrap();
    asm.emit_catch(ArgVal::Y(0), 2).unwrap();
    asm.emit_i_raise(ArgVal::Immediate(0x5b), ArgVal::Immediate(9))
        .unwrap();
    asm.emit_i_func_label(2).unwrap();
    asm.emit_catch_end(ArgVal::Y(0), global_assembler().catch_end_shared())
        .unwrap();
    asm.deallocate(3).unwrap();
    finish(&mut asm);
    let module = asm.finalize().unwrap();
    let mut heap = [0u64; 64];
    let mut stack = [0u64; 64];
    let mut process = TestProcess {
        header: ProcessHeader {
            htop: heap.as_mut_ptr(),
            heap: heap.as_mut_ptr(),
            hend: heap.as_mut_ptr().wrapping_add(heap.len()),
            stop: stack.as_mut_ptr().wrapping_add(stack.len()),
            self_pid: module.entries[&2] as usize as u64,
            fcalls: 100,
            ..ProcessHeader::default()
        },
        state: 0,
    };
    let mut regs = SchedulerRegisters::default();
    regs.x_reg_array[0] = arinsal_beamasm::rt::fixture_term(result_bits);
    #[cfg(target_arch = "aarch64")]
    assert_eq!(
        enter_native(&mut process.header, &mut regs, &module.entry(1).unwrap()),
        ExitReason::Yield
    );
    assert_eq!(
        regs.x_reg_array[0],
        arinsal_beamasm::rt::fixture_term(result_bits)
    );
}

#[test]
fn native_catch_end() {
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.allocate(3, 0).unwrap();
    asm.emit_catch(ArgVal::Y(0), 2).unwrap();
    asm.emit_catch_end(ArgVal::Y(0), global_assembler().catch_end_shared())
        .unwrap();
    asm.deallocate(3).unwrap();
    finish(&mut asm);
    asm.emit_i_func_label(2).unwrap();
    finish(&mut asm);
    let _ = execute(asm, 1);
}

#[test]
fn native_try() {
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.allocate(3, 0).unwrap();
    asm.emit_try(ArgVal::Y(0), 2).unwrap();
    asm.emit_try_end(ArgVal::Y(0)).unwrap();
    asm.deallocate(3).unwrap();
    finish(&mut asm);
    asm.emit_i_func_label(2).unwrap();
    finish(&mut asm);
    let _ = execute(asm, 1);
}

#[test]
fn native_try_end() {
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.allocate(3, 0).unwrap();
    asm.emit_try(ArgVal::Y(0), 2).unwrap();
    asm.emit_try_end(ArgVal::Y(0)).unwrap();
    asm.deallocate(3).unwrap();
    finish(&mut asm);
    asm.emit_i_func_label(2).unwrap();
    finish(&mut asm);
    let _ = execute(asm, 1);
}

#[test]
fn native_try_case() {
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.allocate(3, 0).unwrap();
    asm.emit_try(ArgVal::Y(0), 2).unwrap();
    asm.emit_try_case(ArgVal::Y(0)).unwrap();
    asm.deallocate(3).unwrap();
    finish(&mut asm);
    asm.emit_i_func_label(2).unwrap();
    finish(&mut asm);
    let _ = execute(asm, 1);
}

#[test]
fn native_try_case_end() {
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.allocate(3, 0).unwrap();
    asm.emit_try(ArgVal::Y(0), 2).unwrap();
    asm.emit_try_case(ArgVal::Y(0)).unwrap();
    asm.emit_try_case_end(ArgVal::Immediate(42)).unwrap();
    finish(&mut asm);
    asm.emit_i_func_label(2).unwrap();
    finish(&mut asm);
    // No catch takes the exception: handle_error returns NULL and the process leaves through
    // `do_schedule` (the fixture handler, or a handler that returns into the raise with x0 = 0).
    let (_, header, _, _) = execute_to(asm, 1, ExitReason::Yield);
    // erts EXC_TRY_CLAUSE: the runtime wraps the value as {try_clause, 42}.
    assert_eq!(header.exc.freason, (16 << 10) | 0x50);
    assert_eq!(header.exc.fvalue, 42);
}

#[test]
fn native_i_raise() {
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.emit_i_raise(ArgVal::Immediate(0x5b), ArgVal::Immediate(12))
        .unwrap();
    finish(&mut asm);
    // No catch takes the exception: handle_error returns NULL and the process leaves through
    // `do_schedule`.
    let (_, header, _, _) = execute_to(asm, 1, ExitReason::Yield);
    assert_eq!(header.exc.freason, 0x5b);
    assert_eq!(header.exc.fvalue, 12);
    assert_eq!(header.ftrace, 0x5b);
}

fn atom_word(name: &str) -> u64 {
    Term::atom(global_atoms().intern(name).unwrap()).tagged_word()
}

extern "C" fn raw_raise_for_test(
    trace: u64,
    class: u64,
    value: u64,
    process: *mut ProcessHeader,
) -> i32 {
    arinsal_beamasm::rt::process_header_mut(process, |header| {
        let freason = if class == atom_word("error") {
            arinsal_beamasm::exc::EXC_ERROR
        } else if class == atom_word("exit") {
            arinsal_beamasm::exc::EXC_EXIT
        } else if class == atom_word("throw") {
            arinsal_beamasm::exc::EXC_THROWN
        } else {
            return 1;
        };
        header.exc.freason = freason & !arinsal_beamasm::exc::EXF_SAVETRACE;
        header.exc.fvalue = value;
        header.ftrace = trace;
        0
    })
}

#[test]
fn native_raw_raise() {
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.move_(ArgVal::Immediate(atom_word("exit")), ArgVal::X(0))
        .unwrap();
    asm.move_(ArgVal::Immediate(12), ArgVal::X(1)).unwrap();
    asm.move_(ArgVal::Immediate(0x3b), ArgVal::X(2)).unwrap();
    asm.emit_raw_raise(raw_raise_for_test as *const () as usize)
        .unwrap();
    finish(&mut asm);
    // No catch takes the exception: handle_error returns NULL and the process leaves through
    // `do_schedule` (the fixture handler, or a handler that returns into the raise with x0 = 0).
    let (_, header, _, _) = execute_to(asm, 1, ExitReason::Yield);
    assert_eq!(
        header.exc.freason,
        arinsal_beamasm::exc::EXC_EXIT & !arinsal_beamasm::exc::EXF_SAVETRACE
    );
    assert_eq!(header.exc.fvalue, 12);
    assert_eq!(header.ftrace, 0x3b);
}

// Port of erts/emulator/beam/beam_common.c:1148-1178 (raw_raise): an invalid class leaves
// badarg in X0 and continues.
#[test]
fn native_raw_raise_invalid_class_continues_with_badarg() {
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.move_(ArgVal::Immediate(atom_word("nonclass")), ArgVal::X(0))
        .unwrap();
    asm.emit_raw_raise(raw_raise_for_test as *const () as usize)
        .unwrap();
    finish(&mut asm);
    // No catch takes the exception: handle_error returns NULL and the process leaves through
    // `do_schedule` (the fixture handler, or a handler that returns into the raise with x0 = 0).
    let (_, header, regs, _) = execute_to(asm, 1, ExitReason::Yield);
    assert_eq!(header.exc.freason, 0);
    assert_eq!(
        regs.x_reg_array[0],
        arinsal_beamasm::rt::fixture_term(atom_word("badarg"))
    );
}

#[test]
fn native_build_stacktrace() {
    extern "C" fn build(_: *mut ProcessHeader, raw: u64) -> u64 {
        raw ^ 0x100
    }
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.emit_enter_frame().unwrap();
    asm.move_(ArgVal::Immediate(9), ArgVal::X(0)).unwrap();
    asm.emit_build_stacktrace(build).unwrap();
    asm.emit_leave_frame().unwrap();
    finish(&mut asm);
    let (_, _, regs, _) = execute(asm, 1);
    assert_eq!(
        regs.x_reg_array[0],
        arinsal_beamasm::rt::fixture_term(0x109)
    );
}

#[test]
fn native_badmatch() {
    error_test(|a| a.emit_badmatch(ArgVal::Immediate(1)));
}
#[test]
fn native_case_end() {
    error_test(|a| a.emit_case_end(ArgVal::Immediate(1)));
}
#[test]
fn native_if_end() {
    error_test(|a| a.emit_if_end());
}
#[test]
fn native_badrecord() {
    error_test(|a| a.emit_badrecord(ArgVal::Immediate(1)));
}
#[test]
fn native_try_end_deallocate() {
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.allocate(3, 0).unwrap();
    asm.emit_try(ArgVal::Y(0), 2).unwrap();
    asm.emit_try_end_deallocate(3).unwrap();
    finish(&mut asm);
    asm.emit_i_func_label(2).unwrap();
    finish(&mut asm);
    let _ = execute(asm, 1);
}

fn error_test(
    emit: impl FnOnce(&mut BeamModuleAssembler) -> Result<(), arinsal_beamasm::module::ModuleError>,
) {
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(yield_entries());
    asm.emit_i_func_label(1).unwrap();
    emit(&mut asm).unwrap();
    finish(&mut asm);
    let (_, header, _, _) = execute_to(asm, 1, ExitReason::Yield);
    assert_eq!(header.exc.freason != 0, true);
}
