//! The `nif_info` and `nif_command` sections.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (nif_info, esock_global_info,
// esock_socket_info, esock_socket_info_state, nif_command, esock_command) and socket_util.c
// (esock_encode_domain, esock_encode_type), OTP-29.1.1.

use super::*;

/// `esock_encode_domain`.
// Port of erts/emulator/nifs/common/socket_util.c (esock_encode_domain), OTP-29.1.1.
#[cfg(target_os = "linux")]
pub(in crate::socket) fn esock_encode_domain(env: Env, domain: i32) -> Term {
    match domain {
        libc::AF_INET => atom(A::inet),
        libc::AF_INET6 => atom(A::inet6),
        libc::AF_UNIX => atom(A::local),
        libc::AF_UNSPEC => atom(A::unspec),
        _ => arinsal_nif::enif_make_int(env, domain),
    }
}

/// `esock_encode_type`.
// Port of erts/emulator/nifs/common/socket_util.c (esock_encode_type), OTP-29.1.1.
pub(in crate::socket) fn esock_encode_type(env: Env, type_: i32) -> Term {
    match type_ {
        libc::SOCK_STREAM => atom(A::stream),
        libc::SOCK_DGRAM => atom(A::dgram),
        libc::SOCK_RAW => atom(A::raw),
        libc::SOCK_SEQPACKET => atom(A::seqpacket),
        libc::SOCK_RDM => atom(A::rdm),
        _ => arinsal_nif::enif_make_int(env, type_),
    }
}

/// `esock_socket_info_state`: the state atoms in the order erts lists them.
pub(in crate::socket) fn esock_socket_info_state(env: Env, state: u32) -> Term {
    let names = [
        (state_bits::BOUND, A::bound),
        (state_bits::LISTENING, A::listening),
        (state_bits::ACCEPTING, A::accepting),
        (state_bits::CONNECTING, A::connecting),
        (state_bits::CONNECTED, A::connected),
        (state_bits::SELECTED, A::selected),
        (state_bits::CLOSING, A::closing),
        (state_bits::CLOSED, A::closed),
        (state_bits::DTOR, A::dtor),
    ];
    let atoms: Vec<Term> = names
        .into_iter()
        .filter(|(bit, _)| state & bit != 0)
        .map(|(_, text)| atom(text))
        .collect();
    arinsal_nif::enif_make_list_from_array(env, atoms.as_ptr(), atoms.len() as u32)
}

/// `nif_info()` and `nif_info(Sock)`.
pub(in crate::socket) fn nif_info(env: Env, argv: &[Term]) -> Term {
    if argv.is_empty() {
        return esock_global_info(env);
    }
    let Some(h) = raw::get_resource(env, argv[0]) else {
        return badarg(env);
    };
    let st = h.lock_both();
    esock_socket_info(env, h, &st)
}

/// `esock_socket_info`.
pub(in crate::socket) fn esock_socket_info(env: Env, h: &Handle, st: &State) -> Term {
    let owner = st
        .ctrl_pid()
        .map_or_else(|| atom(A::undefined), |pid| pid.pid);
    let requests = |kind: Kind| {
        let n = st.queue_len(kind) + usize::from(st.current(kind).is_some());
        arinsal_nif::enif_make_int64(env, n as i64)
    };
    mk_map(
        env,
        &[
            A::domain,
            A::r#type,
            A::protocol,
            A::owner,
            A::rstates,
            A::wstates,
            A::ctype,
            A::counters,
            A::num_readers,
            A::num_writers,
            A::num_acceptors,
        ],
        &[
            atom(h.domain_name()),
            atom(h.type_name()),
            arinsal_nif::enif_make_int(env, h.protocol),
            owner,
            esock_socket_info_state(env, st.read_state()),
            esock_socket_info_state(env, st.write_state()),
            h.ctype(env),
            st.counters_term(env),
            requests(Kind::Reader),
            requests(Kind::Writer),
            requests(Kind::Acceptor),
        ],
    )
}

/// `esock_global_info`.
pub(in crate::socket) fn esock_global_info(env: Env) -> Term {
    let mku =
        |cnt: &AtomicU64| arinsal_nif::enif_make_uint(env, cnt.load(Ordering::Relaxed) as u32);
    let cnt = DATA.lock_cnt();
    let num_bits = arinsal_nif::enif_make_uint(env, 64);
    let num_sockets = mku(&DATA.num_sockets);
    let num_type_dgrams = mku(&DATA.num_type_dgrams);
    let num_type_streams = mku(&DATA.num_type_streams);
    let num_type_seq_pkgs = mku(&DATA.num_type_seq_pkgs);
    let num_dom_local = mku(&DATA.num_domain_local);
    let num_dom_inet = mku(&DATA.num_domain_inet);
    let num_dom_inet6 = mku(&DATA.num_domain_inet6);
    let num_proto_ip = mku(&DATA.num_proto_ip);
    let num_proto_tcp = mku(&DATA.num_proto_tcp);
    let num_proto_udp = mku(&DATA.num_proto_udp);
    let num_proto_sctp = mku(&DATA.num_proto_sctp);
    let sock_dbg = bool_atom(DATA.sock_dbg.load(Ordering::Relaxed));
    let eei = bool_atom(DATA.eei.load(Ordering::Relaxed));
    drop(cnt);
    let iov_max = arinsal_nif::enif_make_int(env, DATA.iov_max.load(Ordering::Relaxed));
    let dbg = bool_atom(DATA.dbg.load(Ordering::Relaxed));
    let use_reg = bool_atom(DATA.use_reg.load(Ordering::Relaxed));
    let iow = bool_atom(DATA.iow.load(Ordering::Relaxed));
    let counters = mk_map(
        env,
        &[
            A::num_cnt_bits,
            A::num_sockets,
            A::num_dinet,
            A::num_dinet6,
            A::num_dlocal,
            A::num_tstreams,
            A::num_tdgrams,
            A::num_tseqpkgs,
            A::num_ptcp,
            A::num_pudp,
            A::num_pip,
            A::num_psctp,
        ],
        &[
            num_bits,
            num_sockets,
            num_dom_inet,
            num_dom_inet6,
            num_dom_local,
            num_type_streams,
            num_type_dgrams,
            num_type_seq_pkgs,
            num_proto_tcp,
            num_proto_udp,
            num_proto_ip,
            num_proto_sctp,
        ],
    );
    let io_backend = mk_map(
        env,
        &[A::name, A::sctp],
        &[mk_atom(env, "unix_essio"), atom(A::undefined)],
    );
    mk_map(
        env,
        &[
            A::counters,
            A::debug,
            A::socket_debug,
            A::use_registry,
            A::iow,
            A::eei,
            A::iov_max,
            A::io_backend,
        ],
        &[
            counters, dbg, sock_dbg, use_reg, iow, eei, iov_max, io_backend,
        ],
    )
}

/// `nif_command(#{command := Cmd, data := Data})` / `esock_command`: `debug`,
/// `socket_debug` and `use_registry` take a boolean.
pub(in crate::socket) fn nif_command(env: Env, argv: &[Term]) -> Term {
    let ecmd = argv[0];
    if !is_map(env, ecmd) {
        return badarg(env);
    }
    let (Some(command), Some(data)) = (
        map_value(env, ecmd, A::command),
        map_value(env, ecmd, A::data),
    ) else {
        return badarg(env);
    };
    let target = if is(command, A::debug) {
        &DATA.dbg
    } else if is(command, A::socket_debug) {
        &DATA.sock_dbg
    } else if is(command, A::use_registry) {
        &DATA.use_reg
    } else {
        let what = mk_tuple(env, &[atom(A::command), command]);
        let reason = mk_tuple(env, &[atom(A::invalid), what]);
        return arinsal_nif::enif_raise_exception(env, reason);
    };
    let Some(flag) = decode_bool(data) else {
        let what = mk_tuple(env, &[atom(A::data), data]);
        let reason = mk_tuple(env, &[atom(A::invalid), what]);
        return arinsal_nif::enif_raise_exception(env, reason);
    };
    // `esock_command_debug` stores `data.dbg` unlocked; `socket_debug` and `use_registry`
    // store under `data.cntMtx`.
    let _cnt = (!std::ptr::eq(target, &DATA.dbg)).then(|| DATA.lock_cnt());
    target.store(flag, Ordering::Relaxed);
    atom(A::ok)
}
