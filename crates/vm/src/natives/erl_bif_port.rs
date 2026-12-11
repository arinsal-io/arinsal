//! The port BIFs of erl_bif_port.c.
//!
//! Port of erts/emulator/beam/erl_bif_port.c (erts_internal_open_port_2,
//! erts_internal_port_command_3 (`ERTS_BIF_YIELD3` on a busy port),
//! erts_internal_port_call_3, erts_internal_port_control_3, erts_internal_port_close_1,
//! erts_internal_port_connect_2, erts_internal_port_info_1, erts_internal_port_info_2,
//! port_set_data_2, port_get_data_1, decode_packet_3), OTP-29.1.1. Each BIF is
//! `bif_table[].f` with `(c_p, reg, I)`. `erts_internal:port_*` returns the reply
//! reference on `ERTS_PORT_OP_SCHEDULED`; erlang.erl receives.

use crate::Process;
use crate::natives::bif::{bif_badarg, bif_badarg_with_cause};
use arinsal_beamasm::ProcessHeader;
use arinsal_packet::{DecodePacketError, decode_packet_on};
use arinsal_term::ProcessHeapHandle;
use arinsal_term::{ErtsCodePtr, Identity, Term, atoms, exc};

/// How an erts_internal port BIF treats `ERTS_PSFLG_EXITING` after the op.
// Port of erts/emulator/beam/erl_bif_port.c (EXITING vs HAS_INCOMING_SIGNALS tails), OTP-29.1.1.
pub(crate) enum PortExiting {
    /// port_close / connect / info: no EXITING check.
    Ignore,
    /// port_call / control: `ERTS_BIF_EXITED`.
    Exited,
    /// port_command: `KILL_CATCHES` then `EXC_ERROR`.
    Error,
}

/// `from` of `ERTS_BIF_HANDLE_SIGNALS_FROM_RETURN` after a port op.
// Port of erts/emulator/beam/erl_bif_port.c:249-254 (and the copies at call/control/close/connect/info).
fn port_signal_from(arg: Term, prt: Option<Term>) -> Term {
    if arg.is_port() {
        arg
    } else if let Some(id) = prt {
        id
    } else {
        Term::NIL
    }
}

/// After a non-`BIF_RET(ref)` erts_internal port op: EXITING then `HAS_INCOMING_SIGNALS`.
// Port of erts/emulator/beam/erl_bif_port.c:238-258 (`erts_internal_port_command_3`) and the
// same tail on call/control/close/connect/info, OTP-29.1.1.
pub(crate) fn after_port_return(
    p: &mut crate::CP<'_>,
    arg: Term,
    prt: Option<Term>,
    retval: Term,
    exiting: PortExiting,
) -> Term {
    // `ERTS_PORT_OP_SCHEDULED`: `BIF_RET(ref)` before the handle-signals tail.
    if retval.local_ref_numbers().is_some() {
        return retval;
    }
    match exiting {
        PortExiting::Ignore => {}
        PortExiting::Exited if Process::erts_proc_is_exiting(p.process()) => {
            return p.erts_bif_exited();
        }
        PortExiting::Error if Process::erts_proc_is_exiting(p.process()) => {
            p.heap_mut().abi.catches = 0;
            p.heap_mut().abi.exc.freason = exc::EXC_ERROR;
            return Term::NON_VALUE;
        }
        _ => {}
    }
    if p.process().has_incoming_signals() {
        return crate::natives::bif::handle_signals_from_return(
            p,
            port_signal_from(arg, prt),
            retval,
        );
    }
    retval
}

/// Merge the global environment and the given `{Key, Value}` list into `env`, unsetting the keys
/// whose value is `false` or `[]`. `None` when the list or a pair is malformed.
// Port of erts/emulator/beam/erl_bif_port.c:1176 (merge_global_environment), OTP-29.1.1.
fn merge_global_environment(
    env: &mut crate::erl_osenv::ErlOsEnv,
    key_value_pairs: Term,
) -> Option<()> {
    {
        let global_env = crate::erl_osenv::read();
        env.merge(&global_env, false);
    }
    for entry in crate::port::list(key_value_pairs)? {
        let pair = crate::port::tuple(entry).filter(|pair| pair.len() == 2)?;
        let key = crate::erl_osenv::convert_to_native(pair[0], true)?;
        if pair[1] == Term::NIL || pair[1] == Term::atom(arinsal_term::atoms::FALSE) {
            env.unset(&key);
        } else {
            env.put(&key, &crate::erl_osenv::convert_to_native(pair[1], false)?);
        }
    }
    Some(())
}

/// The argument vector `[erts_default_arg0, Arg, ...]`; `None` is `erts_default_arg0`.
// Port of erts/emulator/beam/erl_bif_port.c:1214 (convert_args), OTP-29.1.1.
fn convert_args(l: Term) -> Option<Vec<Option<Vec<u8>>>> {
    let mut av = vec![None];
    for arg in crate::port::list(l)? {
        av.push(Some(crate::port::filename_bytes(arg, true, true)?));
    }
    Some(av)
}

/// `open_port`'s `*err_typep`: invalid port settings.
const OPEN_PORT_BAD_SETTINGS: (i32, i32) = (-4, 0);

/// Parse the settings into one `SysDriverOpts` and the first argument into the driver, then
/// `erts_open_driver`. The port comes back locked; `erts_internal_open_port_2` releases it.
/// `Err((err_type, err_num))` as `*err_typep` and `*err_nump`.
// Port of erts/emulator/beam/erl_bif_port.c:795 (open_port), OTP-29.1.1.
pub(crate) fn open_port(
    p: &mut crate::CP<'_>,
    name: Term,
    settings: Term,
) -> Result<crate::drv::ports::raw::LockedPort, (i32, i32)> {
    use crate::spawn_drv::{
        DO_READ, DO_WRITE, ERTS_SPAWN_ANY, ERTS_SPAWN_DRIVER, ERTS_SPAWN_EXECUTABLE,
    };
    use arinsal_term::atoms;
    let badarg = (crate::port::ERR_TYPE_ARGS, crate::port::BADARG);
    let mut merged_environment = false;
    let mut edir = Term::NIL;
    let mut linebuf = 0usize;
    let mut sflgs = 0u32;
    // These are the defaults.
    let mut opts = crate::spawn_drv::SysDriverOpts {
        ifd: 0,
        ofd: 0,
        packet_bytes: 0,
        use_stdio: true,
        redir_stderr: false,
        read_write: 0,
        exit_status: false,
        hide_window: false,
        overlapped_io: false,
        envir: crate::erl_osenv::ErlOsEnv::new(),
        argv: None,
        wd: None,
        spawn_type: ERTS_SPAWN_ANY,
        parallelism: crate::port::ERTS_PORT_PARALLELISM.load(std::sync::atomic::Ordering::Relaxed),
        high_watermark: 8192,
        low_watermark: 8192 / 2,
        high_msgq_watermark: 0,
        low_msgq_watermark: 0,
        port_watermarks_set: false,
        msgq_watermarks_set: false,
    };
    // Parse the settings.
    let Some(settings) = crate::port::list(settings) else {
        return Err(OPEN_PORT_BAD_SETTINGS);
    };
    for item in settings {
        if let Some([option, value]) = crate::port::tuple(item).as_deref() {
            let (option, value) = (*option, *value);
            if option == Term::atom(atoms::PACKET) {
                let Some(bytes @ (1 | 2 | 4)) = value.as_small() else {
                    return Err(OPEN_PORT_BAD_SETTINGS);
                };
                opts.packet_bytes = bytes as usize;
            } else if option == Term::atom(atoms::LINE) {
                let Some(size) = value.as_small().filter(|size| *size > 0) else {
                    return Err(OPEN_PORT_BAD_SETTINGS);
                };
                linebuf = size as usize;
            } else if option == Term::atom(atoms::ENV) {
                if merged_environment {
                    // Ignore previous env option.
                    opts.envir.clear();
                }
                merged_environment = true;
                if merge_global_environment(&mut opts.envir, value).is_none() {
                    return Err(OPEN_PORT_BAD_SETTINGS);
                }
            } else if option == Term::atom(atoms::ARGS) {
                let Some(mut av) = convert_args(value) else {
                    return Err(OPEN_PORT_BAD_SETTINGS);
                };
                if let Some(mut oav) = opts.argv.take() {
                    av[0] = oav[0].take();
                }
                opts.argv = Some(av);
            } else if option == Term::atom(atoms::ARG0) {
                let Some(a0) = crate::port::filename_bytes(value, true, true) else {
                    return Err(OPEN_PORT_BAD_SETTINGS);
                };
                match opts.argv.as_mut() {
                    None => opts.argv = Some(vec![Some(a0)]),
                    Some(argv) => argv[0] = Some(a0),
                }
            } else if option == Term::atom(atoms::CD) {
                edir = value;
            } else if option == Term::atom(atoms::PARALLELISM) {
                if value == Term::atom(atoms::TRUE) {
                    opts.parallelism = true;
                } else if value == Term::atom(atoms::FALSE) {
                    opts.parallelism = false;
                } else {
                    return Err(OPEN_PORT_BAD_SETTINGS);
                }
            } else if option == Term::atom(atoms::BUSY_LIMITS_PORT) {
                let Some((low, high)) = busy_limits(value) else {
                    return Err(OPEN_PORT_BAD_SETTINGS);
                };
                opts.low_watermark = low;
                opts.high_watermark = high;
                opts.port_watermarks_set = true;
            } else if option == Term::atom(atoms::BUSY_LIMITS_MSGQ) {
                let Some((low, high)) = busy_limits(value) else {
                    return Err(OPEN_PORT_BAD_SETTINGS);
                };
                opts.low_msgq_watermark = low;
                opts.high_msgq_watermark = high;
                opts.msgq_watermarks_set = true;
            } else {
                return Err(OPEN_PORT_BAD_SETTINGS);
            }
        } else if item == Term::atom(atoms::STREAM) {
            opts.packet_bytes = 0;
        } else if item == Term::atom(atoms::USE_STDIO) {
            opts.use_stdio = true;
        } else if item == Term::atom(atoms::STDERR_TO_STDOUT) {
            opts.redir_stderr = true;
        } else if item == Term::atom(atoms::LINE) {
            linebuf = 512;
        } else if item == Term::atom(atoms::NOUSE_STDIO) {
            opts.use_stdio = false;
        } else if item == Term::atom(atoms::BINARY) {
            sflgs |= crate::drv::SFLG_BINARY_IO;
        } else if item == Term::atom(atoms::IN) {
            opts.read_write |= DO_READ;
        } else if item == Term::atom(atoms::OUT) {
            opts.read_write |= DO_WRITE;
        } else if item == Term::atom(atoms::EOF) {
            sflgs |= crate::drv::SFLG_SOFT_EOF;
        } else if item == Term::atom(atoms::EXIT_STATUS) {
            opts.exit_status = true;
        } else if item == Term::atom(atoms::HIDE) {
            opts.hide_window = true;
        } else if item == Term::atom(atoms::OVERLAPPED_IO) {
            opts.overlapped_io = true;
        } else {
            return Err(OPEN_PORT_BAD_SETTINGS);
        }
    }
    if opts.read_write == 0 {
        // Implement default.
        opts.read_write = DO_READ | DO_WRITE;
    }
    // Mutually exclusive arguments.
    if (linebuf != 0 && opts.packet_bytes != 0) || (opts.redir_stderr && !opts.use_stdio) {
        return Err(OPEN_PORT_BAD_SETTINGS);
    }
    // If we lacked an env option, fill in the global environment without changes.
    if !merged_environment {
        let _ = merge_global_environment(&mut opts.envir, Term::NIL);
    }
    // Parse the first argument and start the appropriate driver.
    let Some(spec) = crate::port::tuple(name) else {
        // Not a process or fd port.
        return Err(badarg);
    };
    let (driver, name) = match spec.as_slice() {
        [kind, cmd]
            if *kind == Term::atom(atoms::SPAWN)
                || *kind == Term::atom(atoms::SPAWN_DRIVER)
                || *kind == Term::atom(atoms::SPAWN_EXECUTABLE) =>
        {
            // erts_convert_filename_to_encoding: an atom or a list in the native encoding.
            let Some(name) = crate::port::filename_bytes(*cmd, false, true) else {
                return Err(badarg);
            };
            if *kind == Term::atom(atoms::SPAWN_DRIVER) {
                opts.spawn_type = ERTS_SPAWN_DRIVER;
            } else if *kind == Term::atom(atoms::SPAWN_EXECUTABLE) {
                opts.spawn_type = ERTS_SPAWN_EXECUTABLE;
            }
            (crate::drv::io::spawn_driver(), name)
        }
        [kind, input, output] if *kind == Term::atom(atoms::FD) => {
            let (Some(input), Some(output)) = (input.as_small(), output.as_small()) else {
                return Err(badarg);
            };
            // `unsigned_val` stored in an `int`.
            opts.ifd = input as std::os::fd::RawFd;
            opts.ofd = output as std::os::fd::RawFd;
            // Synthesize the name from the input and output descriptors.
            (
                crate::drv::io::fd_driver(),
                format!("{}/{}", opts.ifd, opts.ofd).into_bytes(),
            )
        }
        _ => return Err(badarg),
    };
    if opts.argv.is_some()
        && (driver != crate::drv::io::spawn_driver() || opts.spawn_type != ERTS_SPAWN_EXECUTABLE)
    {
        // Argument vector only if explicit spawn_executable.
        return Err(badarg);
    }
    if edir != Term::NIL {
        let Some(wd) = crate::port::filename_bytes(edir, false, true) else {
            return Err(badarg);
        };
        opts.wd = Some(wd);
    }
    if driver != crate::drv::io::spawn_driver() && opts.exit_status {
        return Err(badarg);
    }
    let caller = p.process().self_pid().expect("a port opener has a pid");
    // The opener is virtually scheduled out around erts_open_driver.
    crate::trace::trace_virtual_sched(p, arinsal_term::atoms::OUT);
    let port = crate::port::erts_open_driver(driver, caller, name, &mut opts);
    if let Ok(port) = &port
        && crate::trace::is_port_handle_traced_fl(port, crate::trace::PORTS)
        && let Some(caller) = caller.to_term()
    {
        crate::trace::emit_port_event_scoped(
            port,
            crate::trace::PORTS,
            arinsal_term::atoms::GETTING_LINKED,
            &[caller],
        );
    }
    crate::trace::trace_virtual_sched(p, arinsal_term::atoms::IN);
    let port = port?;
    if linebuf != 0 && port.allocate_linebuf(linebuf) {
        sflgs |= crate::drv::SFLG_LINEBUF_IO;
    }
    if sflgs != 0 {
        port.port_state_read_bor_relb(sflgs);
    }
    Ok(port)
}

/// `{busy_limits_port, Limits}` and `{busy_limits_msgq, Limits}`: `disabled` or `{Low, High}`.
/// The `(low, high)` limits, `None` for bad settings.
// Port of erts/emulator/beam/erl_bif_port.c:920-975 (open_port, busy_limits_port and
// busy_limits_msgq), OTP-29.1.1.
fn busy_limits(value: Term) -> Option<(usize, usize)> {
    use crate::drv::{BUSY_MSGQ_DISABLED, BUSY_MSGQ_LIM_MAX, BUSY_MSGQ_LIM_MIN};
    if value == Term::atom(arinsal_term::atoms::DISABLED) {
        return Some((BUSY_MSGQ_DISABLED, BUSY_MSGQ_DISABLED));
    }
    let [low, high] = crate::port::tuple(value)?.try_into().ok()?;
    let mut low = usize::try_from(crate::port::unsigned_term(low)?).ok()?;
    let high = usize::try_from(crate::port::unsigned_term(high)?).ok()?;
    if !(BUSY_MSGQ_LIM_MIN..=BUSY_MSGQ_LIM_MAX).contains(&high)
        || !(BUSY_MSGQ_LIM_MIN..=BUSY_MSGQ_LIM_MAX).contains(&low)
    {
        return None;
    }
    if low > high {
        low = high;
    }
    Some((low, high))
}

/// `erts_internal:open_port/2`.
// Port of erts/emulator/beam/erl_bif_port.c:60 (erts_internal_open_port_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_open_port_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [spec, opts] = crate::bif_table::bif_args::<2>(reg);
    let port = match open_port(p, spec, opts) {
        Ok(port) => port,
        Err((err_type, err_num)) => {
            let res = if err_type == -4 {
                // Invalid settings arguments.
                atoms::BADOPT
            } else if err_type == -3 {
                if err_num == crate::port::BADARG {
                    atoms::BADARG
                } else {
                    debug_assert_eq!(err_num, crate::port::SYSTEM_LIMIT);
                    atoms::SYSTEM_LIMIT
                }
            } else if err_type == -2 {
                return crate::native_hooks::from_raw(
                    crate::port::atom_dyn(&arinsal_drv::errno_id(err_num)).word(),
                );
            } else {
                atoms::EINVAL
            };
            return crate::native_hooks::from_raw(Term::atom(res).word());
        }
    };
    let port_id = port.id();
    let owner = p.process().self_pid().expect("c_p has a pid");
    // This link should not already be present, but can potentially due to id wrapping.
    let _ = p
        .links_mut()
        .lookup_insert(crate::proc_create::port_link(port_id));
    port.add_owner_link(owner);
    let res = if port.drv_ptr().flags() & crate::port::ERL_DRV_FLAG_USE_INIT_ACK != 0 {
        // Copied from erl_port_task.c.
        let mut refn = [0; 3];
        crate::unique::erts_make_ref_in_array(&mut refn);
        port.with_cold(|cold| cold.async_open = Some((refn, owner)));
        // We unconditionally *must* do a receive on a message containing the reference
        // after this.
        crate::port::set_save_end(p);
        let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
        Term::local_ref(&mut heap, refn)
    } else {
        port_id
    };
    crate::trace::trace_proc(p.process(), atoms::LINK, &[port_id]);
    // `erts_port_release(port)`.
    drop(port);
    crate::native_hooks::from_raw(res.word())
}

/// `erts_internal:port_command/3`.
// Port of erts/emulator/beam/erl_bif_port.c (erts_internal_port_command_3), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_port_command_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<3>(reg);
    crate::native_hooks::from_raw(crate::port::port_command(p, args[0], args[1], &args).word())
}

/// `erts_internal:port_call/3`.
// Port of erts/emulator/beam/erl_bif_port.c:263 (erts_internal_port_call_3), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_port_call_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [port, op, data] = crate::bif_table::bif_args::<3>(reg);
    let prt = crate::port::resolved_port_term(p.process(), port);
    let retval = crate::port::port_call(p, port, op, data);
    crate::native_hooks::from_raw(
        after_port_return(p, port, prt, retval, PortExiting::Exited).word(),
    )
}

/// `erts_internal:port_control/3`.
// Port of erts/emulator/beam/erl_bif_port.c:322 (erts_internal_port_control_3), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_port_control_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [port, op, data] = crate::bif_table::bif_args::<3>(reg);
    let prt = crate::port::resolved_port_term(p.process(), port);
    let retval = crate::port::port_control(p, port, op, data);
    crate::native_hooks::from_raw(
        after_port_return(p, port, prt, retval, PortExiting::Exited).word(),
    )
}

/// `erts_internal:port_close/1`.
// Port of erts/emulator/beam/erl_bif_port.c:384 (erts_internal_port_close_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_port_close_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [port] = crate::bif_table::bif_args::<1>(reg);
    let prt = crate::port::resolved_port_term(p.process(), port);
    let caller = p.process().self_pid().expect("a port caller has a pid");
    let retval = crate::port::port_close(p, caller, port);
    crate::native_hooks::from_raw(
        after_port_return(p, port, prt, retval, PortExiting::Ignore).word(),
    )
}

/// `erts_internal:port_connect/2`.
// Port of erts/emulator/beam/erl_bif_port.c:438 (erts_internal_port_connect_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_port_connect_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [port, pid] = crate::bif_table::bif_args::<2>(reg);
    let prt = crate::port::resolved_port_term(p.process(), port);
    let retval = crate::port::connect(p, port, pid);
    crate::native_hooks::from_raw(
        after_port_return(p, port, prt, retval, PortExiting::Ignore).word(),
    )
}

/// `erts_internal:port_info/1`.
// Port of erts/emulator/beam/erl_bif_port.c:486 (erts_internal_port_info_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_port_info_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [port] = crate::bif_table::bif_args::<1>(reg);
    let prt = crate::port::resolved_port_term(p.process(), port);
    let retval = port_info_reply(p, port, None, false);
    crate::native_hooks::from_raw(
        after_port_return(p, port, prt, retval, PortExiting::Ignore).word(),
    )
}

/// `erts_internal:port_info/2`.
// Port of erts/emulator/beam/erl_bif_port.c:543 (erts_internal_port_info_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_port_info_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [port, item] = crate::bif_table::bif_args::<2>(reg);
    let prt = crate::port::resolved_port_term(p.process(), port);
    let retval = port_info_reply(p, port, Some(item), true);
    crate::native_hooks::from_raw(
        after_port_return(p, port, prt, retval, PortExiting::Ignore).word(),
    )
}

fn port_info_reply(p: &mut crate::CP<'_>, port: Term, item: Option<Term>, info_2: bool) -> Term {
    if port.is_port() || port.as_atom().is_some() {
        return crate::port::port_info(p, port, item);
    }
    if let Some(Identity::Port { node, creation, .. }) = port.identity()
        && !port.is_port()
    {
        let this = arinsal_term::this_node();
        if node == this.0 && creation == this.1 {
            return Term::atom(atoms::UNDEFINED);
        }
        return Term::atom(if info_2 {
            atoms::BADTYPE
        } else {
            atoms::BADARG
        });
    }
    Term::atom(if info_2 {
        atoms::BADTYPE
    } else {
        atoms::BADARG
    })
}

/// `erlang:port_set_data/2`.
// Port of erts/emulator/beam/erl_bif_port.c:687 (port_set_data_2), OTP-29.1.1.
pub(crate) extern "C" fn port_set_data_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [port, data] = crate::bif_table::bif_args::<2>(reg);
    crate::native_hooks::from_raw(crate::port::port_set_data(p, port, data).word())
}

/// `erlang:port_get_data/1`.
// Port of erts/emulator/beam/erl_bif_port.c:734 (port_get_data_1), OTP-29.1.1.
pub(crate) extern "C" fn port_get_data_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [port] = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::from_raw(crate::port::port_get_data(p, port).word())
}

/// `erlang:decode_packet/3`.
// Port of erts/emulator/beam/erl_bif_port.c:1476 (decode_packet_3), OTP-29.1.1.
pub(crate) extern "C" fn decode_packet_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [ty, data, opts] = crate::bif_table::bif_args::<3>(reg);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    crate::native_hooks::from_raw(match decode_packet_on(&mut heap, ty, data, opts) {
        Ok(value) => crate::native_hooks::raw(value),
        Err(DecodePacketError::Badopt) => {
            bif_badarg_with_cause(c_p, Term::atom(atoms::BADOPT)).tagged_word()
        }
        Err(DecodePacketError::Badarg) => bif_badarg(c_p).tagged_word(),
    })
}
