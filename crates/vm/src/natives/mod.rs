//! Native functions (BIFs and NIF bindings that need the VM or the calling
//! process), grouped by erts family.

pub(crate) mod beam_bif_load;
pub(crate) mod beam_bp;
pub(crate) mod beam_debug;
pub(crate) mod bif;
pub(crate) mod bif_phash2;
pub(crate) mod binary;
pub(crate) mod erl_arith;
pub(crate) mod erl_bif_atomics;
pub(crate) mod erl_bif_binary;
pub(crate) mod erl_bif_chksum;
pub(crate) mod erl_bif_coverage;
pub(crate) mod erl_bif_ddll;
pub(crate) mod erl_bif_dist;
pub(crate) mod erl_bif_guard;
pub(crate) mod erl_bif_info;
pub(crate) mod erl_bif_lists;
pub(crate) mod erl_bif_op;
pub(crate) mod erl_bif_os;
pub(crate) mod erl_bif_persistent;
pub(crate) mod erl_bif_port;
pub(crate) mod erl_bif_re;
pub(crate) mod erl_bif_trace;
pub(crate) mod erl_bif_unique;
pub(crate) mod erl_cpu_topology;
pub(crate) mod erl_db;
pub(crate) mod erl_debugger;
pub(crate) mod erl_dirty_bif_wrap;
pub(crate) mod erl_hl_timer;
pub(crate) mod erl_init;
pub(crate) mod erl_iolist;
pub(crate) mod erl_iolist_generic;
pub(crate) mod erl_map;
pub(crate) mod erl_nif;
pub(crate) mod erl_proc_sig_queue;
pub(crate) mod erl_time_sup;
// Port of erts/emulator/beam/erl_math.c, OTP-29.1.1.
pub(crate) mod erl_math;
pub(crate) mod erl_process;
pub(crate) mod erl_process_dict;
pub(crate) mod erl_ptab;
pub(crate) mod erl_record;
pub(crate) mod erl_unicode;
pub(crate) mod erl_unicode_atom;
mod erl_unicode_normalize;
pub(crate) mod erts_debug;
pub(crate) mod external;
pub(crate) mod external_dec;
pub(crate) mod external_dist;
pub(crate) mod misc;
pub(crate) mod register;
pub(crate) mod sys;

pub(crate) mod code;
pub(crate) mod ets;
pub(crate) mod maps;
pub(crate) use erl_nif as nif;
pub(crate) mod tty;

pub(crate) mod node;
pub(crate) mod proc;
pub(crate) mod raw;

/// Initialize the static exports owned by erts modules before any process can trap to them.
// Port of the per-module init functions that call `erts_init_trap_export`, OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    sys::init_trap_exports();
    code::init_trap_exports();
    erl_bif_chksum::init_trap_exports();
    erl_bif_guard::init_trap_exports();
    erl_bif_info::init_trap_exports();
    erl_bif_persistent::init_trap_exports();
    erl_bif_dist::init_trap_exports();
    erl_bif_trace::init_trap_exports();
    sys::alloc_info::init_trap_exports();
    erl_bif_re::init_trap_exports();
    erl_ptab::init_trap_exports();
    external::init_trap_exports();
    binary::init_trap_exports();
    erl_bif_binary::init_trap_exports();
    erl_iolist::init_trap_exports();
    erl_unicode::init_trap_exports();
    erl_map::init_trap_exports();
    erl_db::init_trap_exports();
    ets::init_trap_exports();
    erl_time_sup::init_trap_exports();
    crate::signals::init_trap_exports();
}

#[cfg(test)]
mod tests {
    #[test]
    fn generated_bif_table_has_every_declared_body() {
        let mut body_count = 0;
        let mut missing = Vec::new();
        for bif in arinsal_spec::BIFS {
            let body = crate::bif_table::BIF_TABLE[usize::from(bif.index)].f as usize;
            if body != 0 {
                body_count += 1;
            } else {
                missing.push((bif.module, bif.name, bif.arity));
            }
        }
        similar_asserts::assert_eq!(body_count, arinsal_spec::BIFS.len());
        similar_asserts::assert_eq!(
            missing,
            Vec::<(&str, &str, u8)>::new(),
            "every OTP bif.tab row has a body in the static table"
        );
    }

    #[test]
    fn former_executor_bifs_are_direct_table_bodies() {
        let former_executor = [
            ("erts_debug", "breakpoint", 2),
            ("erl_debugger", "supported", 0),
            ("erl_debugger", "instrumentations", 0),
            ("erl_debugger", "toggle_instrumentations", 1),
            ("erl_debugger", "register", 1),
            ("erl_debugger", "unregister", 2),
            ("erl_debugger", "whereis", 0),
            ("erl_debugger", "breakpoint", 3),
            ("erl_debugger", "breakpoints", 1),
            ("erl_debugger", "breakpoints", 3),
            ("erl_debugger", "stack_frames", 2),
            ("erl_debugger", "peek_stack_frame_slot", 4),
            ("erl_debugger", "xregs_count", 1),
            ("erl_debugger", "peek_xreg", 3),
            ("erts_internal", "notify_breakpoint_hit", 3),
            ("erlang", "hibernate", 3),
            ("erlang", "call_on_load_function", 1),
            ("erts_internal", "dist_spawn_request", 4),
        ];
        let mut found = 0;
        for bif in arinsal_spec::BIFS {
            let mfa = (bif.module, bif.name, bif.arity);
            if former_executor.contains(&mfa) {
                found += 1;
                let body = crate::bif_table::BIF_TABLE[usize::from(bif.index)].f as usize;
                assert!(crate::bif_table::is_body(body), "{mfa:?}");
            }
        }
        similar_asserts::assert_eq!(
            found,
            former_executor.len(),
            "stale generated-BIF inventory"
        );
    }
}
