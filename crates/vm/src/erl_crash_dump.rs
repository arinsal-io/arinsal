//! The crash dump `erts_exit_vv` writes for `ERTS_ERROR_EXIT` / `ERTS_DUMP_EXIT`.
//!
//! `arinsal_thr_progress::erl_init` declares `erl_crash_dump_v` and calls it directly, as
//! erl_init.c does; the definition lives here, beside the tables the dump reads, and the link
//! binds the two.
// Port of erts/emulator/beam/erl_crash_dump.c, OTP-29.1.1. `ENCRYPTED_CRASH_DUMPS` is a
// build option the reference release does not enable; it is not ported.

mod raw;
pub(crate) use raw::erts_thr_self;

use std::io::Write;

use crate::erl_printf::{erts_print, erts_printf_buf, erts_println, write_f_add_cr};

pub(crate) use arinsal_thr_progress::erl_init::erts_is_crash_dumping;

/// `WRITE_BUFFER_SIZE`: the explicit `setvbuf` buffer of the dump file.
const WRITE_BUFFER_SIZE: usize = 64 << 10;

/// `LayeredWriter` with `crash_dump_limited_write` / `crash_dump_limited_close` over `base`
/// when `ERL_CRASH_DUMP_BYTES` set a limit (`lwi`), else `base` itself.
struct LayeredWriter {
    base: Option<raw::CrashDumpFile>,
    /// `crash_dump_limit`; `i64::MAX` (`ERTS_SINT64_MAX`) when no limit is set.
    limit: i64,
    /// `crash_dump_written`.
    written: i64,
}

impl LayeredWriter {
    /// `write_layered` → `crash_dump_limited_write` → `erts_write_fp`.
    // Port of erts/emulator/beam/erl_crash_dump.c (crash_dump_limited_write), OTP-29.1.1.
    fn write_layered(&mut self, buf: &[u8]) -> libc::c_int {
        let base = self.base.as_mut().expect("open crash dump");
        if self.limit == i64::MAX {
            return base.write(buf);
        }
        const STOP_MSG: &[u8] = b"\n=abort:CRASH DUMP SIZE LIMIT REACHED\n";
        self.written = self.written.saturating_add(buf.len() as i64);
        if self.written <= self.limit {
            return base.write(buf);
        }
        let len = buf.len() - (self.written - self.limit) as usize;
        base.write(&buf[..len]);
        base.write(STOP_MSG);
        self.close();
        // "We assume that crash dump was called from erts_exit_vv()".
        arinsal_thr_progress::erl_init::erts_exit_epilogue()
    }

    /// `outer->close(outer->to_arg)`, which closes the stream or fd.
    fn close(&mut self) {
        drop(self.base.take());
    }
}

impl Write for LayeredWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let result = self.write_layered(buf);
        if result < 0 {
            Err(std::io::Error::from_raw_os_error(-result))
        } else {
            Ok(result as usize)
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// `erl_crash_dump_v(NULL, 0, fmt, args)`: order every managed thread to block, write the dump
/// named by `ERL_CRASH_DUMP` (`erl_crash.dump`), and wait up to a minute for the managed
/// threads to block. The blocks are never released: the node exits next.
// Port of erts/emulator/beam/erl_crash_dump.c (erl_crash_dump_v), OTP-29.1.1.
#[unsafe(no_mangle)]
extern "Rust" fn erl_crash_dump_v(slogan: &[u8]) {
    // "Order all managed threads to block, this has to be done first to guarantee that this is
    // the only thread to generate crash dump."
    let mut tpd_buf = arinsal_thr_progress::ErtsThrPrgrDataBuf::new();
    arinsal_thr_progress::erts_thr_progress_fatal_error_block(&mut tpd_buf);

    // "Allow us to pass certain places without locking..."
    arinsal_thr_progress::erl_init::erts_set_writing_erl_crash_dump();

    // ERL_CRASH_DUMP_SECONDS unset: no alarm, and with a heart port no dump. 0: no dump.
    // Negative: no alarm, dump until done. Positive: the alarm erts_sys_prepare_crash_dump
    // sets bounds the dump.
    let (secs, env_erl_crash_dump_seconds_set) =
        match crate::erl_osenv::get(b"ERL_CRASH_DUMP_SECONDS") {
            Some(env) => (
                crate::erl_init::c_scan::atoi(&String::from_utf8_lossy(&env)),
                true,
            ),
            None => (-1, false),
        };
    if secs == 0 {
        return;
    }

    // erts_sys_prepare_crash_dump returns true when it found a heart port.
    if crate::sys_signals::erts_sys_prepare_crash_dump(secs) && !env_erl_crash_dump_seconds_set {
        return;
    }

    let mut crash_dump_limit = i64::MAX;
    if let Some(env) = crate::erl_osenv::get(b"ERL_CRASH_DUMP_BYTES") {
        // ErtsStrToSint64(env, &endptr, 10) with errno == 0, limit >= 0 and the whole string
        // consumed: a decimal with an optional sign and leading whitespace.
        if let Ok(limit) = String::from_utf8_lossy(&env).trim_start().parse::<i64>()
            && limit >= 0
        {
            if limit == 0 {
                return;
            }
            crash_dump_limit = limit;
        }
    }

    let dumpname =
        crate::erl_osenv::get(b"ERL_CRASH_DUMP").unwrap_or_else(|| b"erl_crash.dump".to_vec());

    // erts_fprintf to stderr: `\n` is written as `\r\n` on this platform.
    {
        let mut stderr = std::io::stderr().lock();
        write_f_add_cr(&mut stderr, b"\nCrash dump is being written to: ");
        write_f_add_cr(&mut stderr, &dumpname);
        write_f_add_cr(&mut stderr, b"...");
    }

    // open(dumpname, O_WRONLY | O_CREAT | O_TRUNC, 0640)
    let path = std::path::PathBuf::from(std::ffi::OsString::from(
        <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(&dumpname),
    ));
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o640)
            .open(&path)
    };
    let Ok(file) = file else {
        // "Can't create the crash dump, skip it".
        return;
    };
    let mut to = LayeredWriter {
        base: Some(raw::CrashDumpFile::new(file, WRITE_BUFFER_SIZE)),
        limit: crash_dump_limit,
        written: 0,
    };

    erts_print!(&mut to, "=erl_crash_dump:0.5\n{}", raw::ctime_now());

    // "We suspend all scheduler threads so that we can dump some data about the currently
    // running processes and scheduler data. We have to be very very careful when doing this as
    // the schedulers could be anywhere. It may happen that scheduler thread is suspended while
    // holding malloc lock. Therefore code running in this thread must not use it, or it will
    // deadlock. ctime and fdopen calls both use malloc internally and must be executed prior
    // to." The global allocator of Rust is malloc, so until the resume below nothing may use a
    // `Vec`, a `String` or `format!`, nor take a lock a scheduler takes.
    let self_tid = raw::erts_thr_self();
    crate::sys_signals::sys_init_suspend_handler();
    for esdp in crate::erl_process::sched_data_key::erts_normal_schedulers() {
        let tid = esdp.tid.get();
        if tid != self_tid {
            crate::sys_signals::sys_thr_suspend(tid);
        }
    }

    if !slogan.is_empty() {
        erts_printf_buf(&mut to, b"Slogan: ");
        erts_printf_buf(&mut to, slogan);
        // The `"%s\n"` of the caller's format.
        erts_printf_buf(&mut to, b"\n");
    }

    erts_printf_buf(&mut to, b"System version: ");
    crate::natives::erl_bif_info::erts_print_system_version(&mut to);

    erts_printf_buf(&mut to, b"Taints: ");
    erts_print_nif_taints(&mut to);
    erts_println!(&mut to, "Atoms: {}", arinsal_term::global_atoms().len());

    // "We want to note which thread it was that called erts_exit".
    match crate::erl_process::sched_data_key::erts_get_scheduler_data(|esdp| esdp.no()) {
        Some(no) => {
            erts_println!(&mut to, "Calling Thread: scheduler:{no}");
        }
        None => {
            let mut namebuf = [0; libc::PATH_MAX as usize];
            match raw::erts_thr_getname(&mut namebuf) {
                Some(name) => {
                    erts_printf_buf(&mut to, b"Calling Thread: ");
                    erts_printf_buf(&mut to, name.to_bytes());
                    erts_printf_buf(&mut to, b"\n");
                }
                None => {
                    erts_println!(&mut to, "Calling Thread: {:#x}", raw::erts_thr_self());
                }
            }
        }
    }

    // ERTS_HAVE_TRY_CATCH (every unix but Darwin): "erts_print_scheduler_info is not
    // guaranteed to be safe to call here for all schedulers as we may have suspended a
    // scheduler in the middle of updating the STACK_TOP and STACK_START variables and thus
    // when scanning the stack we could get segmentation faults." Each block's stack reads run
    // under ERTS_SYS_TRY_CATCH; a fault ends the block with the catch text.
    #[cfg(not(target_vendor = "apple"))]
    {
        use crate::erl_process::sched_data_key::{
            erts_dirty_cpu_schedulers, erts_dirty_io_schedulers, erts_normal_schedulers,
        };
        use crate::erl_process::sched_info::{
            erts_dirty_runq, erts_print_run_queue_info, erts_print_scheduler_info,
        };
        for esdp in erts_normal_schedulers() {
            if erts_print_scheduler_info(&mut to, esdp).is_err() {
                erts_printf_buf(&mut to, b"** crashed **\n");
            }
        }
        for esdp in erts_dirty_cpu_schedulers() {
            if erts_print_scheduler_info(&mut to, esdp).is_err() {
                erts_printf_buf(&mut to, b"** crashed **\n");
            }
        }
        erts_printf_buf(&mut to, b"=dirty_cpu_run_queue\n");
        erts_print_run_queue_info(&mut to, erts_dirty_runq(crate::erl_process::DirtyKind::Cpu));
        for esdp in erts_dirty_io_schedulers() {
            if erts_print_scheduler_info(&mut to, esdp).is_err() {
                erts_printf_buf(&mut to, b"** crashed **\n");
            }
        }
        erts_printf_buf(&mut to, b"=dirty_io_run_queue\n");
        erts_print_run_queue_info(&mut to, erts_dirty_runq(crate::erl_process::DirtyKind::Io));
    }

    // "We resume all schedulers so that we are in a known safe state when we write the rest
    // of the crash dump".
    for esdp in crate::erl_process::sched_data_key::erts_normal_schedulers() {
        let tid = esdp.tid.get();
        if tid != self_tid {
            crate::sys_signals::sys_thr_resume(tid);
        }
    }

    // "Wait for all managed threads to block. If all threads haven't blocked after a minute,
    // we go anyway and hope for the best..." The system is never released again.
    arinsal_thr_progress::erts_thr_progress_fatal_error_wait(60000);

    // "This is safe to call here, as all schedulers are blocked".
    #[cfg(target_vendor = "apple")]
    for esdp in crate::erl_process::sched_data_key::erts_normal_schedulers() {
        let Ok(()) = crate::erl_process::sched_info::erts_print_scheduler_info(&mut to, esdp);
    }

    crate::r#break::info(&mut to); // General system info
    if crate::erl_process::erts_proc_ptab_initialized() {
        crate::r#break::process_info(&mut to); // Info about each process and port
    }

    crate::db::db_info(&mut to, false);
    crate::erl_process::timer::erts_print_bif_timer_info(&mut to);
    crate::dist::distribution_info(&mut to);
    erts_printf_buf(&mut to, b"=loaded_modules\n");
    crate::r#break::loaded(&mut to);
    crate::erl_fun::erts_dump_fun_entries(&mut to);
    crate::erl_process_dump::erts_deep_process_dump(&mut to);

    erts_printf_buf(&mut to, b"=atoms\n");
    dump_atoms(&mut to);

    erts_printf_buf(&mut to, b"=end\n");

    to.close();

    write_f_add_cr(&mut std::io::stderr().lock(), b"done\n");
}
const _: arinsal_thr_progress::raw::ErlCrashDumpVFn = erl_crash_dump_v;

/// `erts_print_nif_taints(to, to_arg)`: the tainting NIF and driver modules, comma separated.
// Port of erts/emulator/beam/erl_nif.c (erts_print_nif_taints), OTP-29.1.1.
fn erts_print_nif_taints(to: &mut LayeredWriter) {
    let mut delim: &[u8] = b"";
    crate::natives::erl_nif::for_each_taint(|module_atom| {
        erts_printf_buf(to, delim);
        let name = module_atom
            .as_atom()
            .map(|atom| arinsal_term::global_atoms().text(atom))
            .expect("taint entries are atoms");
        erts_printf_buf(to, name.as_bytes());
        delim = b",";
    });
    erts_printf_buf(to, b"\n");
}

/// `dump_atoms(to, to_arg)`: the atom table from its last entry to its first, one `%T` per
/// line.
// Port of erts/emulator/beam/atom.c (dump_atoms), OTP-29.1.1.
fn dump_atoms(to: &mut LayeredWriter) {
    let atoms = arinsal_term::global_atoms();
    for ix in (0..atoms.len()).rev() {
        // `if (erts_index_lookup(&erts_atom_table, i))` holds for every published index.
        let atom = arinsal_term::Atom(ix as u32);
        crate::erl_printf::erts_print_term(to, arinsal_term::Term::atom(atom), -1);
        erts_printf_buf(to, b"\n");
    }
}
