//! Native execution bridge. Catch unwinding ports erts/emulator/beam/beam_common.c (next_catch), OTP-29.1.1.

use super::*;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::OnceLock;

fn perf_map_file() -> &'static Mutex<Option<File>> {
    static FILE: OnceLock<Mutex<Option<File>>> = OnceLock::new();
    FILE.get_or_init(|| Mutex::new(open_perf_map()))
}

// Port of erts/emulator/beam/jit/beam_jit_metadata.cpp:470-501 (JitPerfMap), OTP-29.1.1.
fn open_perf_map() -> Option<File> {
    let flags = arinsal_args::active_emulator_flags();
    let mut enabled = false;
    let mut directory = PathBuf::from("/tmp");
    for flag in &flags.ignored {
        match (flag.name.as_str(), flag.value.as_deref()) {
            ("+JPperf", Some("true" | "map")) => enabled = true,
            ("+JPperf", Some("false")) => enabled = false,
            ("+JPperfdirectory", Some(path)) => directory = PathBuf::from(path),
            _ => {}
        }
    }
    if !enabled {
        return None;
    }
    let path = std::env::var_os("ERL_SYM_MAP_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| directory.join(format!("perf-{}.map", std::process::id())));
    match OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
    {
        Ok(file) => Some(file),
        Err(error) => {
            eprintln!("perf: Failed to open {} ({error})", path.display());
            None
        }
    }
}

/// Whether the perf map is being written.
fn perf_map_enabled() -> bool {
    perf_map_file()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_some()
}

// Port of erts/emulator/beam/jit/beam_jit_metadata.cpp:535-552 (JitPerfSupport::update), OTP-29.1.1:
// one line per function of the module's code header.
fn update_perf_map(code_hdr: usize, code_end: usize) {
    let mut file = perf_map_file()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(file) = file.as_mut() else {
        return;
    };
    let functions = crate::code_ix::raw::code_header_functions(code_hdr);
    let atoms = arinsal_term::global_atoms();
    for (index, &ci) in functions[..functions.len() - 1].iter().enumerate() {
        let start = ci + std::mem::size_of::<arinsal_term::ErtsCodeInfo>();
        let end = functions.get(index + 1).copied().unwrap_or(code_end);
        let mfa = crate::natives::raw::code_info(ci).mfa;
        let text = |word: u64| {
            crate::native_hooks::from_raw(word)
                .as_atom()
                .and_then(|atom| atoms.text(atom))
                .unwrap_or("?")
        };
        let _ = writeln!(
            file,
            "{start:#x} {:x} ${}:{}/{}",
            end - start,
            text(mfa.module),
            text(mfa.function),
            mfa.arity
        );
    }
    let _ = file.flush();
}

/// Decode the class register written by `handle_error` before the catch walk.
// Port of erts/emulator/beam/beam_common.c:541-544 (exception_tag), OTP-29.1.1.
fn exception_class_from_tag(tag: Term) -> arinsal_term::exc::Class {
    if tag == Term::atom(arinsal_term::atoms::THROW) {
        arinsal_term::exc::Class::Throw
    } else if tag == Term::atom(arinsal_term::atoms::EXIT) {
        arinsal_term::exc::Class::Exit
    } else {
        debug_assert_eq!(tag, Term::atom(arinsal_term::atoms::ERROR));
        arinsal_term::exc::Class::Error
    }
}

/// Find and commit the nearest native catch while processing trace frames in that same walk.
// Port of erts/emulator/beam/beam_common.c:581-678 (`next_catch`), OTP-29.1.1.
pub(crate) fn next_catch(process: &mut Process, reg: *mut u64) -> Result<usize, VmError> {
    use crate::beam_catches::{catch_pc, is_catch};
    use crate::beam_jit_main::{
        beam_call_trace_return, beam_exception_trace, beam_return_to_trace, beam_return_trace,
    };
    use crate::trace::{
        BEAM_RETURN_CALL_ACC_TRACE_FRAME_SZ, BEAM_RETURN_TO_TRACE_FRAME_SZ,
        BEAM_RETURN_TRACE_FRAME_SZ,
    };
    use arinsal_term::{CP_WORDS, is_cp};

    let mut ptr = process.heap.abi.stop;
    let stack_start = process.heap.abi.hend;
    let mut prev = ptr;
    let mut return_address = 0usize;
    let active_catches = process.heap.abi.catches > 0;
    let mut have_return_to_trace = false;

    while ptr < stack_start {
        let word = crate::raw::beam_common_ffi::read_word(ptr, 0);
        if is_catch(word) {
            if active_catches {
                break;
            }
            ptr = ptr.wrapping_add(1);
        } else if is_cp(word) {
            prev = ptr;
            return_address = word as usize;
            let frame = ptr.wrapping_add(CP_WORDS);
            if return_address == beam_return_trace() || return_address == beam_exception_trace() {
                if return_address == beam_exception_trace() {
                    let function_pc =
                        crate::trace::function_pc_from_mfa_word(crate::native_hooks::from_raw(
                            crate::raw::beam_common_ffi::read_word(frame, 0),
                        ));
                    let tracer = crate::native_hooks::from_raw(
                        crate::raw::beam_common_ffi::read_word(frame, 1),
                    );
                    let session = crate::native_hooks::from_raw(
                        crate::raw::beam_common_ffi::read_word(frame, 2),
                    );
                    let class = exception_class_from_tag(crate::native_hooks::from_raw(
                        crate::raw::beam_common_ffi::read_word(reg, 3),
                    ));
                    let reason = crate::native_hooks::from_raw(
                        crate::raw::beam_common_ffi::read_word(reg, 1),
                    );
                    let class_reason = exceptions::trace_class_reason(process, class, reason)
                        .inspect_err(|_| crate::trace::release_return_frame(process))?;
                    arinsal_sched::erts_proc_sched_data(process, |process, esdp| {
                        arinsal_sched::RunCtx::with_current(esdp, |ctx| {
                            crate::trace::native_return_event(
                                &mut Vm {},
                                process,
                                ctx,
                                function_pc,
                                tracer,
                                session,
                                class_reason,
                                true,
                            )
                        })
                    })
                    .flatten()
                    .expect("exception trace runs in the process's slice")?;
                } else {
                    crate::trace::release_return_frame(process);
                }
                ptr = ptr.wrapping_add(CP_WORDS + BEAM_RETURN_TRACE_FRAME_SZ);
            } else if return_address == beam_call_trace_return() {
                ptr = ptr.wrapping_add(CP_WORDS + BEAM_RETURN_CALL_ACC_TRACE_FRAME_SZ);
            } else if return_address == beam_return_to_trace() {
                let session =
                    crate::native_hooks::from_raw(crate::raw::beam_common_ffi::read_word(frame, 0));
                let weak_id = if session == Term::atom(arinsal_term::atoms::DEFAULT) {
                    Some(-1)
                } else {
                    session.as_small()
                };
                if let Some(weak_id) = weak_id {
                    have_return_to_trace |=
                        crate::trace::mark_return_to_ref(process, None, weak_id);
                }
                ptr = ptr.wrapping_add(CP_WORDS + BEAM_RETURN_TO_TRACE_FRAME_SZ);
            } else {
                ptr = ptr.wrapping_add(CP_WORDS);
            }
        } else {
            ptr = ptr.wrapping_add(1);
        }
    }

    if ptr >= stack_start {
        if have_return_to_trace {
            crate::trace::clear_return_to_marks(process, None);
        }
        return Ok(0);
    }

    process.heap.abi.stop = prev;
    if have_return_to_trace {
        let target = crate::beam_ranges::erts_find_function_from_pc(return_address).map(|mfa| {
            let (module, function, arity) = mfa_names(mfa);
            (module.to_owned(), function.to_owned(), arity as u8)
        });
        arinsal_sched::erts_proc_sched_data(process, |process, esdp| {
            arinsal_sched::RunCtx::with_current(esdp, |ctx| {
                let refs = crate::trace::tracee_ref_count(process, Some(ctx));
                for index in 0..refs {
                    let Some(session) =
                        crate::trace::marked_return_to_ref(process, Some(ctx), index)
                    else {
                        continue;
                    };
                    let result = crate::trace::native_return_to_event(
                        &mut Vm {},
                        process,
                        ctx,
                        session,
                        target.clone(),
                    );
                    crate::trace::clear_return_to_mark(process, Some(ctx), index);
                    result?;
                }
                Ok::<(), VmError>(())
            })
        })
        .flatten()
        .expect("return_to trace runs in the process's slice")?;
    }

    let target = catch_pc(crate::raw::beam_common_ffi::read_word(ptr, 0));
    crate::raw::beam_common_ffi::write_word(ptr, Term::NIL.word());
    Ok(target)
}

/// Installs one loaded module image: its range in the staging code index, which the
/// `BeamCodeHeader` at `code_hdr` describes.
// Port of erts/emulator/beam/jit/asm_load.c:1172 (`erts_update_ranges(inst_p->code_hdr,
// code_size)` in beam_load_finalize_code), OTP-29.1.1.
pub(crate) fn register_native_module(code_hdr: usize, code_end: usize) {
    if perf_map_enabled() {
        update_perf_map(code_hdr, code_end);
    }
    crate::beam_ranges::erts_update_ranges(code_hdr, code_end - code_hdr);
}

/// Removes a purged module's range from the active code index.
// Port of erts/emulator/beam/beam_bif_load.c:2274 (`erts_remove_from_ranges(modp->old.code_hdr)`),
// OTP-29.1.1.
pub(crate) fn unregister_native_module(code_hdr: usize) {
    crate::beam_ranges::erts_remove_from_ranges(code_hdr);
}

/// Runtime hook for native code to raise a BEAM exception through the scheduler.
/// Class values are 1 (`error`), 2 (`exit`), and 3 (`throw`).
///
/// # Safety
/// `header` must point to the active process header for the current native frame.
pub unsafe extern "C" fn arinsal_native_raise(header: *mut ProcessHeader, class: u64, reason: u64) {
    if header.is_null() || !(1..=3).contains(&class) {
        return;
    }
    // SAFETY: Native code passes the active ProcessHeader in x21 for this hook.
    let header = unsafe { &mut *header };
    // The hook's class numbers are its own ABI; the process holds the erts exit code.
    header.exc.freason = match class {
        1 => arinsal_beamasm::exc::EXC_ERROR,
        2 => arinsal_beamasm::exc::EXC_EXIT,
        _ => arinsal_beamasm::exc::EXC_THROWN,
    };
    header.exc.fvalue = reason;
}

/// `module:function/arity` texts of an `ErtsCodeMfa`, for diagnostics.
pub(crate) fn mfa_names(mfa: &arinsal_term::ErtsCodeMfa) -> (&'static str, &'static str, usize) {
    let atoms = arinsal_term::global_atoms();
    let text = |word: u64| {
        crate::native_hooks::from_raw(word)
            .as_atom()
            .and_then(|atom| atoms.text(atom))
            .unwrap_or("?")
    };
    (text(mfa.module), text(mfa.function), mfa.arity)
}

/// `erts_codemfa_to_code(mfa)`: the first instruction of the function.
// Port of erts/emulator/beam/code_ix.h (erts_codemfa_to_code), OTP-29.1.1.
pub(crate) fn erts_codemfa_to_code(mfa: &arinsal_term::ErtsCodeMfa) -> usize {
    std::ptr::from_ref(mfa) as usize + std::mem::size_of::<arinsal_term::ErtsCodeMfa>()
}

/// erts_schedule schedule-in: the process resumes at `c_p->i` with `c_p->arity` live
/// registers; the generated process_main does the `jmp c_p->i`.
// Port of erts/emulator/beam/jit/x86/process_main.cpp:265-312 (schedule_next after
// erts_schedule: copy_in_registers, REDS_IN, `jmp c_p->i`), OTP-29.1.1.
pub(crate) fn native_schedule_in(registers: &mut SchedulerRegisters) {
    registers.extra_tmp[1] = 0;
    registers.entry_return = 0;
}

/// Install a SIGSEGV dump when `ARINSAL_CRASH_DUMP=1`.
///
/// The dump records the faulting native function and whether the tuple in x25
/// sits in the live young heap, the free gap, or the stack. It is off unless
/// the variable is set, so ordinary runs do not install a handler.
pub fn install_crash_dump() {
    if std::env::var_os("ARINSAL_CRASH_DUMP").as_deref() != Some(std::ffi::OsStr::new("1")) {
        return;
    }
    // SAFETY: sigemptyset initializes the mask. sa_sigaction is the three-argument
    // handler selected by SA_SIGINFO (0x40, Darwin <signal.h>). The handler only
    // writes a file and reads the faulting thread's registers and the process header.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        if libc::sigemptyset(&mut action.sa_mask) != 0 {
            return;
        }
        action.sa_flags = 0x40;
        action.sa_sigaction = crash_dump_handler as *const () as libc::sighandler_t;
        libc::sigaction(libc::SIGSEGV, &action, std::ptr::null_mut());
    }
}

extern "C" fn crash_dump_handler(
    _sig: libc::c_int,
    _info: *mut libc::c_void,
    ctx: *mut libc::c_void,
) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static DUMPING: AtomicBool = AtomicBool::new(false);
    if DUMPING.swap(true, Ordering::Relaxed) || ctx.is_null() {
        return;
    }
    // SAFETY: SA_SIGINFO passes a ucontext_t. uc_mcontext is at byte 48 and points
    // at __darwin_mcontext64; the thread state x0 starts at byte 16 of that context
    // (Darwin <sys/ucontext.h> and <mach/arm/_structs.h>).
    let mcontext = unsafe { ctx.cast::<u8>().add(48).cast::<*const u8>().read() };
    if mcontext.is_null() {
        return;
    }
    let reg = |index: usize| {
        // SAFETY: `mcontext` is the faulting thread's __darwin_mcontext64; GPR `index`
        // is one u64 at byte 16 of that state.
        unsafe { mcontext.add(16 + index * 8).cast::<u64>().read() }
    };
    let pc = reg(32);
    let lr = reg(30);
    let x0 = reg(0);
    let x9 = reg(9);
    let x13 = reg(13);
    let x20 = reg(20);
    let x21 = reg(21);
    let x23 = reg(23);
    let x25 = reg(25);
    let mut path = *b"/tmp/arinsal-crash-00000000.txt\0";
    // SAFETY: getpid reads the calling process id and has no preconditions.
    let pid = unsafe { libc::getpid() } as u32;
    for i in 0..8 {
        let nibble = ((pid >> (28 - i * 4)) & 0xf) as usize;
        path[19 + i] = b"0123456789abcdef"[nibble];
    }
    // SAFETY: `path` is a NUL-terminated stack buffer. open creates that file.
    let fd = unsafe {
        libc::open(
            path.as_ptr().cast(),
            libc::O_CREAT | libc::O_TRUNC | libc::O_WRONLY,
            0o644,
        )
    };
    if fd < 0 {
        return;
    }
    let mut line = [0u8; 192];
    let mut write_line = |text: &str| {
        let n = text.len().min(line.len() - 1);
        line[..n].copy_from_slice(&text.as_bytes()[..n]);
        line[n] = b'\n';
        // SAFETY: `fd` is the dump file and `line` is a stack buffer of `n + 1` bytes.
        unsafe {
            libc::write(fd, line.as_ptr().cast(), n + 1);
        }
    };
    let hex = |value: u64| {
        let mut buf = [0u8; 18];
        buf[0] = b'0';
        buf[1] = b'x';
        for i in 0..16 {
            let nibble = ((value >> (60 - i * 4)) & 0xf) as u8;
            buf[2 + i] = b"0123456789abcdef"[nibble as usize];
        }
        buf
    };
    let mut scratch = [0u8; 160];
    let mut emit = |prefix: &str, value: u64| {
        let h = hex(value);
        let mut n = 0;
        for byte in prefix.bytes() {
            if n < scratch.len() {
                scratch[n] = byte;
                n += 1;
            }
        }
        if n + 18 < scratch.len() {
            scratch[n..n + 18].copy_from_slice(&h);
            n += 18;
        }
        scratch[n] = b'\n';
        // SAFETY: `fd` is the dump file and `scratch` is a stack buffer of `n + 1` bytes.
        unsafe {
            libc::write(fd, scratch.as_ptr().cast(), n + 1);
        }
    };
    emit("pc ", pc);
    emit("lr ", lr);
    emit("x0 ", x0);
    emit("x9 ", x9);
    emit("x13 ", x13);
    emit("x20 ", x20);
    emit("x21 ", x21);
    emit("x23 ", x23);
    emit("x25 ", x25);
    let word = |addr: u64| -> u64 {
        if addr == 0 || !addr.is_multiple_of(8) {
            return 0;
        }
        // SAFETY: `addr` is a non-null aligned word in the faulting process. The read is
        // volatile so a second fault is not elided; the handler then exits.
        unsafe { (addr as *const u64).read_volatile() }
    };
    let htop = word(x21);
    let stop = word(x21.wrapping_add(8));
    let heap = word(x21.wrapping_add(16));
    let hend = word(x21.wrapping_add(24));
    emit("htop ", htop);
    emit("stop ", stop);
    emit("heap ", heap);
    emit("hend ", hend);
    let tuple = x25 & !7;
    emit("tuple ", tuple);
    for index in 0..4 {
        emit("tw ", word(tuple.wrapping_add(index * 8)));
    }
    let place = if heap != 0 && heap <= tuple && tuple < htop {
        "place live-young"
    } else if htop != 0 && htop <= tuple && tuple < stop {
        "place free-gap"
    } else if stop != 0 && stop <= tuple && tuple < hend {
        "place stack"
    } else {
        "place outside"
    };
    write_line(place);
    let mut fi = std::mem::MaybeUninit::uninit();
    let fi = crate::beam_ranges::erts_lookup_function_info(&mut fi, pc as usize, true);
    if fi.present() {
        // The filename is a heap term; the dump names the line only.
        let (file, line_no) = ("?", crate::beam_ranges::loc_line(fi.loc()));
        let (module, function, arity) = mfa_names(fi.mfa());
        let mut text = [0u8; 240];
        let mut n = 0;
        for part in [module, ":", function, "/"] {
            for byte in part.bytes() {
                if n < text.len() {
                    text[n] = byte;
                    n += 1;
                }
            }
        }
        let mut value = arity as u32;
        let mut digits = [0u8; 3];
        let mut count = 0;
        if value == 0 {
            digits[0] = b'0';
            count = 1;
        }
        while value > 0 {
            digits[count] = b'0' + (value % 10) as u8;
            value /= 10;
            count += 1;
        }
        for i in (0..count).rev() {
            if n < text.len() {
                text[n] = digits[i];
                n += 1;
            }
        }
        for byte in b" " {
            if n < text.len() {
                text[n] = *byte;
                n += 1;
            }
        }
        for byte in file.bytes().take(80) {
            if n < text.len() {
                text[n] = byte;
                n += 1;
            }
        }
        if n < text.len() {
            text[n] = b':';
            n += 1;
        }
        let mut digits = [0u8; 8];
        let mut value = line_no;
        let mut count = 0;
        if value == 0 {
            digits[0] = b'0';
            count = 1;
        }
        while value > 0 && count < digits.len() {
            digits[count] = b'0' + (value % 10) as u8;
            value /= 10;
            count += 1;
        }
        for i in (0..count).rev() {
            if n < text.len() {
                text[n] = digits[i];
                n += 1;
            }
        }
        text[n] = b'\n';
        // SAFETY: `fd` is the dump file and `text` is a stack buffer of `n + 1` bytes.
        unsafe {
            libc::write(fd, text.as_ptr().cast(), n + 1);
        }
    }
    // SAFETY: `fd` is the dump file. _exit terminates this faulting process with the
    // conventional SIGSEGV status and does not unwind.
    unsafe {
        libc::close(fd);
        libc::_exit(139);
    }
}

/// `ARINSAL_BEAMASM_LIFETIME=1`: log native code memory lifetimes.
#[cfg(target_arch = "aarch64")]
#[inline]
pub(crate) fn lifetime_trace_enabled() -> bool {
    crate::debug_env::slice::get() & crate::debug_env::slice::LIFETIME_TRACE != 0
}
