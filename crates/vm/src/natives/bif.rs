//! The process BIFs of bif.c.
//!
//! Port of erts/emulator/beam/bif.c (monitor_2, monitor_3, monitor, demonitor_1, demonitor_2,
//! demonitor, self_0, group_leader_0, erts_internal_group_leader_2, process_flag_2,
//! ebif_bang_2, send_2, send_3, erl_send, list_to_pid_1, erts_internal_garbage_collect_1,
//! dt_put_tag_1, dt_get_tag_0, dt_get_tag_data_0, dt_prepend_vm_tag_data_1,
//! dt_append_vm_tag_data_1, dt_spread_tag_1, dt_restore_tag_1, hibernate_3), OTP-29.1.1. Each BIF is
//! `bif_table[].f`, called by
//! `call_light_bif_shared` / `call_bif_shared` with `(c_p, reg, I)`; GC after the BIF is the
//! fragment's. The BIFs reach `esdp` through `erts_proc_sched_data(c_p)`.
//!
//! One module per subject (`monitor`, `link`, `send`, `spawn`, ...); this file declares them and
//! re-exports what the rest of the crate calls as `natives::bif::<name>`. The differential tests
//! of the `dt_*` and `list_to_*` table BIFs stay here, at the end.

mod atom;
mod bif_h;
#[cfg(test)]
mod bif_tests;
mod dirty_bif;
mod display;
mod dtrace;
mod error;
mod exit_signal;
mod export;
mod float;
mod group_leader;
mod hash_compare;
mod link;
mod list_tuple;
mod monitor;
mod pid_port_ref;
mod process;
mod process_flag;
mod raw;
mod send;
mod spawn;
mod system_flag;
mod trap;

pub(crate) use atom::{atom_to_list_1, list_to_atom_1, list_to_existing_atom_1};
pub(crate) use bif_h::{
    badarg_ext, bif_badarg, bif_badarg_with_cause, bif_error, bif_error_trapped, bif_system_limit,
    bif_trap_export, bif_yield, bump_all_reds, bump_reds, erts_bif_prep_error, erts_bif_prep_trap,
    erts_bif_prep_trap_export, erts_bif_prep_trap_ret, erts_bif_prep_yield_return,
    erts_bif_yield_ret,
};
pub(crate) use dirty_bif::{erts_call_dirty_bif, erts_reschedule_bif, erts_schedule_bif};
pub(crate) use display::{display_1, display_string_2, term_to_string_2};
pub(crate) use dtrace::{
    dt_append_vm_tag_data_1, dt_get_tag_0, dt_get_tag_data_0, dt_prepend_vm_tag_data_1,
    dt_put_tag_1, dt_restore_tag_1, dt_spread_tag_1,
};
pub(crate) use error::{
    error_1, error_2, error_3, exit_1, nif_error_1, nif_error_2, raise_3, throw_1,
};
pub(crate) use exit_signal::{exit_2, exit_3, exit_signal_2, exit_signal_3};
pub(crate) use export::{function_exported_3, is_builtin_3, make_fun_3};
pub(crate) use float::{
    binary_to_float, float_to_binary_1, float_to_binary_2, float_to_list_1, float_to_list_2,
    list_to_float, string_list_to_float_1,
};
pub(crate) use group_leader::{
    erts_internal_group_leader_2, erts_internal_group_leader_3, erts_set_group_leader,
    group_leader_0,
};
pub(crate) use hash_compare::{cmp_term_2, phash_2};
pub(crate) use link::{erts_link_opts, link_1, link_2, unlink_1};
use list_tuple::ERTS_MAX_TUPLE_SIZE;
pub(crate) use list_tuple::{
    append_element_2, delete_element_2, element_2, hd_1, insert_element_3, list_to_tuple_1,
    make_tuple_2, make_tuple_3, setelement_3, tl_1, tuple_size_1, tuple_to_list_1,
};
pub(crate) use monitor::{
    alias_1, demonitor_1, demonitor_2, erts_monitor_opts, monitor_2, monitor_3, unalias_1,
};
pub(crate) use pid_port_ref::{
    fun_to_list_1, list_to_pid_1, list_to_port_1, list_to_ref_1, pid_to_list_1, port_to_list_1,
    ref_to_list_1,
};
pub(crate) use process::{bump_reductions_1, erts_internal_garbage_collect_1, hibernate_3, self_0};
pub(crate) use process_flag::{erts_internal_process_flag_3, process_flag_2};
use send::dsend_continue_trap_1;
pub(crate) use send::{ebif_bang_2, send_2, send_3};
pub(crate) use spawn::{
    erts_internal_spawn_request_4, spawn_3, spawn_link_3, spawn_opt_4, spawn_request_abandon_1,
};
pub(crate) use system_flag::{scheduler_wall_time_1, system_flag_2};
use trap::{await_exit_trap_export, delay_trap_export};
pub(crate) use trap::{
    await_result_export, bif_return_trap_export, dsend_continue_export,
    erts_format_cpu_topology_trap, erts_init_trap_export, handle_signals_from_return,
    init_delay_trap, init_trap_export, init_trap_exports,
};

#[cfg(test)]
mod process_bif_table_tests {
    use super::{
        dt_append_vm_tag_data_1, dt_get_tag_0, dt_get_tag_data_0, dt_prepend_vm_tag_data_1,
        dt_put_tag_1, dt_restore_tag_1, dt_spread_tag_1, list_to_pid_1, list_to_port_1,
        list_to_ref_1,
    };
    use arinsal_difftest::{CallResult, RefErl};
    use arinsal_etf::OwnedTerm;
    use arinsal_term::{ErtsCodePtr, to_owned};
    use arinsal_term::{Term, TermBuilder, atoms, global_atoms};
    use similar_asserts::assert_eq;

    type TableBif = crate::bif_table::Bif;

    fn table_ok(p: &mut crate::CP<'_>, f: TableBif, args: &[Term]) -> Term {
        let mut regs = [Term::NON_VALUE; 4];
        regs[..args.len()].copy_from_slice(args);
        let result = f(p.as_ptr().cast(), regs.as_mut_ptr(), ErtsCodePtr::NULL);
        assert_ne!(
            result,
            Term::NON_VALUE,
            "freason={}",
            p.heap().abi.exc.freason
        );
        result
    }

    fn table_badarg(p: &mut crate::CP<'_>, f: TableBif, args: &[Term]) {
        let mut regs = [Term::NON_VALUE; 4];
        regs[..args.len()].copy_from_slice(args);
        let result = f(p.as_ptr().cast(), regs.as_mut_ptr(), ErtsCodePtr::NULL);
        assert_eq!(result, Term::NON_VALUE);
        assert_eq!(p.heap().abi.exc.freason, arinsal_term::exc::EXC_BADARG);
    }

    #[test]
    fn dt_tag_bifs_match_erts_without_vm_probes() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping dt_* table differential");
            return;
        };
        let undefined = CallResult::Ok(OwnedTerm::atom("undefined"));
        similar_asserts::assert_eq!(reference.call("erlang", "dt_get_tag", &[]), undefined);
        similar_asserts::assert_eq!(reference.call("erlang", "dt_get_tag_data", &[]), undefined);
        similar_asserts::assert_eq!(
            reference.call("erlang", "dt_put_tag", &[OwnedTerm::Int(42)]),
            undefined
        );
        similar_asserts::assert_eq!(
            reference.call("erlang", "dt_spread_tag", &[OwnedTerm::atom("true")]),
            CallResult::Ok(OwnedTerm::atom("true"))
        );
        similar_asserts::assert_eq!(
            reference.call(
                "erlang",
                "dt_prepend_vm_tag_data",
                &[OwnedTerm::atom("foo")]
            ),
            CallResult::Ok(OwnedTerm::atom("foo"))
        );
        let mut process = crate::boot::test_empty_process();
        let p = &mut process.c_p();
        similar_asserts::assert_eq!(
            to_owned(table_ok(p, dt_get_tag_0, &[])).unwrap(),
            OwnedTerm::atom("undefined")
        );
        similar_asserts::assert_eq!(
            to_owned(table_ok(p, dt_get_tag_data_0, &[])).unwrap(),
            OwnedTerm::atom("undefined")
        );
        similar_asserts::assert_eq!(
            to_owned(table_ok(p, dt_put_tag_1, &[Term::small(42).unwrap()])).unwrap(),
            OwnedTerm::atom("undefined")
        );
        similar_asserts::assert_eq!(
            to_owned(table_ok(p, dt_spread_tag_1, &[Term::atom(atoms::TRUE)])).unwrap(),
            OwnedTerm::atom("true")
        );
        similar_asserts::assert_eq!(
            to_owned(table_ok(p, dt_spread_tag_1, &[Term::atom(atoms::FALSE)])).unwrap(),
            OwnedTerm::atom("true")
        );
        similar_asserts::assert_eq!(
            to_owned(table_ok(p, dt_restore_tag_1, &[Term::atom(atoms::TRUE)])).unwrap(),
            OwnedTerm::atom("true")
        );
        let foo = Term::atom(global_atoms().intern("foo").unwrap());
        similar_asserts::assert_eq!(
            to_owned(table_ok(p, dt_prepend_vm_tag_data_1, &[foo])).unwrap(),
            OwnedTerm::atom("foo")
        );
        similar_asserts::assert_eq!(
            to_owned(table_ok(p, dt_append_vm_tag_data_1, &[foo])).unwrap(),
            OwnedTerm::atom("foo")
        );
        table_badarg(p, dt_spread_tag_1, &[Term::atom(atoms::UNDEFINED)]);
        table_badarg(p, dt_restore_tag_1, &[Term::atom(atoms::FALSE)]);
    }

    #[test]
    fn list_to_pid_matches_erts() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping list_to_pid table differential");
            return;
        };
        let mut process = crate::boot::test_empty_process();
        let p = &mut process.c_p();
        let nope = {
            let mut heap = crate::ProcessHeapHandle(p.heap_mut());
            TermBuilder::new(&mut heap).bytes_to_list(b"nope")
        };
        table_badarg(p, list_to_pid_1, &[nope]);
        let remote = {
            let mut heap = crate::ProcessHeapHandle(p.heap_mut());
            TermBuilder::new(&mut heap).bytes_to_list(b"<1.0.0>")
        };
        table_badarg(p, list_to_pid_1, &[remote]);
        let expected_bad = reference.call("erlang", "list_to_pid", &[OwnedTerm::charlist("nope")]);
        assert!(
            matches!(expected_bad, CallResult::Exception { .. }),
            "{expected_bad:?}"
        );
        let local = {
            let mut heap = crate::ProcessHeapHandle(p.heap_mut());
            TermBuilder::new(&mut heap).bytes_to_list(b"<0.0.0>")
        };
        let actual = to_owned(table_ok(p, list_to_pid_1, &[local])).unwrap();
        let expected = reference.call("erlang", "list_to_pid", &[OwnedTerm::charlist("<0.0.0>")]);
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
    }

    /// `list_to_port/1` and `list_to_ref/1` accept and reject the same strings as erts.
    #[test]
    fn list_to_port_and_ref_accept_set_matches_erts() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping list_to_port/list_to_ref differential");
            return;
        };
        let mut process = crate::boot::test_empty_process();
        let p = &mut process.c_p();
        let cases: &[(&str, &[u8])] = &[
            ("list_to_port", b"#Port<0.0>"),
            ("list_to_port", b"#Port<0.12345>"),
            ("list_to_port", b"#Port<1.0>"),
            ("list_to_port", b"#Port<4294967296.0>"),
            ("list_to_port", b"#Port<0.0"),
            ("list_to_port", b"#Port<0.123456789012345678901>"),
            ("list_to_ref", b"#Ref<0.1.2.3>"),
            ("list_to_ref", b"#Ref<0.1.2>"),
            ("list_to_ref", b"#Ref<0.1>"),
            ("list_to_ref", b"#Ref<0.1.2.3.4>"),
            ("list_to_ref", b"#Ref<0.1.2.3.4.5>"),
            ("list_to_ref", b"#Ref<0.1.2.3.4.5.6>"),
            ("list_to_ref", b"#Ref<0.0.0.0>"),
            ("list_to_ref", b"#Ref<0.4294967296.0.0>"),
            ("list_to_ref", b"#Ref<0.1.2.262144>"),
            ("list_to_ref", b"#Ref<0.1.2.262143>"),
            ("list_to_ref", b"#Ref<0.1.3.2>"),
            ("list_to_ref", b"#Ref<1.1.2.3>"),
            ("list_to_ref", b"#Ref<0>"),
        ];
        for &(name, text) in cases {
            let list = {
                let mut heap = crate::ProcessHeapHandle(p.heap_mut());
                TermBuilder::new(&mut heap).bytes_to_list(text)
            };
            let bif = if name == "list_to_port" {
                list_to_port_1
            } else {
                list_to_ref_1
            };
            let mut regs = [list];
            let actual =
                bif(p.as_ptr().cast(), regs.as_mut_ptr(), ErtsCodePtr::NULL) != Term::NON_VALUE;
            let expected = reference.call(
                "erlang",
                name,
                &[OwnedTerm::charlist(std::str::from_utf8(text).unwrap())],
            );
            assert_eq!(
                actual,
                matches!(expected, CallResult::Ok(_)),
                "{name}({}) erl={expected:?}",
                String::from_utf8_lossy(text)
            );
        }
    }
}
