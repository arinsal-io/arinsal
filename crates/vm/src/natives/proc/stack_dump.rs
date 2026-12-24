//! Printing of the program counter and the stack of a process, and `erts_internal:process_display/2`.
//! Port of erts/emulator/beam/erl_process.c (`erts_stack_dump`, `erts_program_counter_info`) and
//! erl_bif_info.c (`process_display`), OTP-29.1.1.

use super::proc_is_exiting;
use crate::erl_printf::{erts_print, erts_printf_buf, erts_println};
use crate::{Pid, Process};
use arinsal_term::{Term, TermKind};

// Port of erts/emulator/beam/erl_process.c:14938-14967 (print_function_from_pc and
// erts_internal_fun_description_from_pc), OTP-29.1.1.
pub(crate) fn print_function_from_pc(text: &mut impl std::io::Write, pc: usize) {
    if let Some(mfa) = crate::beam_ranges::erts_find_function_from_pc(pc) {
        let mut buf = Vec::new();
        arinsal_arith::printf_term::erts_printf_t(&mut buf, mfa.module, -1);
        buf.push(b':');
        arinsal_arith::printf_term::erts_printf_t(&mut buf, mfa.function, -1);
        let offset = pc as isize - std::ptr::from_ref(mfa) as isize;
        erts_printf_buf(text, &buf);
        erts_print!(text, "/{} + {offset}", mfa.arity);
    } else {
        let description = match arinsal_term::ErtsCodePtr::from_addr(pc) {
            cp if cp.is_null() => "invalid",
            cp if cp == crate::beam_jit_main::beam_exit() => "<terminate process>",
            cp if cp == crate::beam_jit_main::beam_continue_exit() => {
                "<continue terminate process>"
            }
            cp if cp == crate::beam_jit_main::beam_normal_exit() => "<terminate process normally>",
            cp if cp == crate::beam_jit_main::beam_i_line_breakpoint_cleanup() => "<breakpoint>",
            _ => "unknown function",
        };
        erts_printf_buf(text, description.as_bytes());
    }
}

/// `erts_stack_dump(to, to_arg, p)`: nothing for a sensitive process, else the program
/// counter and the stack.
// Port of erts/emulator/beam/erl_process.c (erts_stack_dump), OTP-29.1.1.
pub(crate) fn erts_stack_dump(to: &mut impl std::io::Write, process: &Process) {
    if crate::trace::is_sensitive(process) {
        return;
    }
    erts_program_counter_info(to, process);
    let base = process.heap.heap_cursor().1 as usize;
    let mut yreg = 0;
    for index in 0..process.heap.stack_words() {
        if let Some(word) = process.stack_get(index) {
            let slot = base.wrapping_add(index * 8);
            yreg = stack_element_dump(to, slot, word, yreg);
        }
    }
}

/// `erts_program_counter_info(to, to_arg, p)`: `p->i` and its function, then the arity and,
/// outside a crash dump, the arguments of a process that is not running.
// Port of erts/emulator/beam/erl_process.c (erts_program_counter_info), OTP-29.1.1.
pub(crate) fn erts_program_counter_info(to: &mut impl std::io::Write, process: &Process) {
    use crate::psflg;

    let pc = crate::beam_ranges::erts_tier2_code_pc(process.heap.abi.i.addr());
    erts_print!(to, "Program counter: {pc:#018x} (");
    print_function_from_pc(to, pc);
    erts_print!(to, ")\n");
    let state = process.proc_state().read_acqb();
    if !state.intersects(psflg::RUNNING | psflg::RUNNING_SYS | psflg::GC) {
        erts_println!(to, "arity = {}", process.heap.abi.arity);
        if !crate::erl_crash_dump::erts_is_crash_dumping() {
            for &arg in process.arg_reg() {
                let mut text = b"   ".to_vec();
                arinsal_arith::printf_term::erts_printf_t(&mut text, arg, i32::MAX);
                text.push(b'\n');
                erts_printf_buf(to, &text);
            }
        }
    }
}

/// `stack_element_dump(to, to_arg, sp, yreg)` of the word `word` at `slot`.
// Port of erts/emulator/beam/erl_process.c (stack_element_dump), OTP-29.1.1.
fn stack_element_dump(to: &mut impl std::io::Write, slot: usize, word: Term, yreg: usize) -> usize {
    let raw = word.tagged_word() as usize;
    let native_return = arinsal_term::is_cp(raw as u64);
    // `beam_normal_exit` is the return address of a process's first call.
    let normal_exit = raw == crate::beam_jit_main::beam_normal_exit().addr();
    let trace_frame = crate::trace::TraceFrameKind::of(raw).is_some();
    if native_return || normal_exit || trace_frame {
        erts_print!(to, "\n{slot:#018x} ");
        erts_print!(to, "Return addr {raw:#018x} (");
        print_function_from_pc(to, raw);
        erts_print!(to, ")\n");
        return 0;
    }

    erts_print!(to, "{:<8} ", format!("y({yreg})"));
    if word.classify() == TermKind::Catch {
        let pc = crate::stacktrace::native_catch_address(word).unwrap_or(0);
        erts_print!(to, "Catch {pc:#018x} (");
        print_function_from_pc(to, pc);
        erts_print!(to, ")\n");
    } else {
        let mut text = crate::erl_printf::printf_t(word, -1);
        text.push(b'\n');
        erts_printf_buf(to, &text);
    }
    yreg + 1
}

// Port of erts/emulator/beam/erl_bif_info.c:4133 (erts_internal_process_display_2),
// OTP-29.1.1.
pub(crate) fn process_display_call(c_p: *mut Process, target: Term, display: Term) -> Term {
    if display != Term::atom(arinsal_term::atoms::BACKTRACE) {
        return Term::atom(arinsal_term::atoms::BADOPT);
    }
    let Some(pid) = Pid::from_term(target) else {
        return Term::atom(arinsal_term::atoms::BADARG);
    };
    if pid == crate::CP::bif_p(c_p.cast()).pid() {
        return process_display(c_p, None, None, None);
    }
    crate::process::erts_proc_sig_send_rpc_request(c_p, pid, true, process_display, None)
        .unwrap_or(Term::atom(arinsal_term::atoms::BADARG))
}

// Port of erts/emulator/beam/erl_bif_info.c:4116 (process_display), OTP-29.1.1.
fn process_display(
    c_p: *mut Process,
    _arg: Option<crate::process::RpcArg>,
    redsp: Option<&mut i32>,
    _bpp: Option<&mut Option<arinsal_term::message::MessageHeapBlock>>,
) -> Term {
    if let Some(redsp) = redsp {
        *redsp = 1;
    }
    if proc_is_exiting(c_p) {
        return Term::atom(arinsal_term::atoms::BADARG);
    }
    crate::proc_create::raw::stack_dump_stderr(c_p);
    Term::atom(arinsal_term::atoms::TRUE)
}
