//! `group_leader/0`, `erts_internal:group_leader/2,3` and `erts_set_group_leader`.
//!
//! Port of erts/emulator/beam/bif.c (group_leader_0, erts_internal_group_leader_2,
//! erts_internal_group_leader_3, erts_set_group_leader), OTP-29.1.1.

use super::bif_h::bif_badarg;
use super::bif_h::erts_bif_prep_error;
use super::bif_h::erts_bif_prep_yield_return;
use crate::Pid;
use crate::bif_table::bif_args;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ErtsCodePtr;
use arinsal_term::Term;
use arinsal_term::atoms;

/// `group_leader/0`: `BIF_RET(BIF_P->group_leader)`.
// Port of erts/emulator/beam/bif.c (group_leader_0), OTP-29.1.1.
pub(crate) extern "C" fn group_leader_0(
    c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    p.heap().abi.group_leader
}

/// `erts_internal:group_leader/2`: set a local leader or send a distribution signal.
// Port of erts/emulator/beam/bif.c (erts_internal_group_leader_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_group_leader_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [leader, target] = crate::bif_table::bif_args::<2>(reg);
    group_leader_2(p, leader, target)
}

// Port of erts/emulator/beam/bif.c (erts_internal_group_leader_2), OTP-29.1.1.
fn group_leader_2(p: &mut crate::CP<'_>, leader: Term, target: Term) -> Term {
    if leader.classify() != arinsal_term::TermKind::Pid {
        return Term::atom(atoms::BADARG);
    }
    if let Some(pid) = Pid::from_term(target) {
        use crate::erl_process::process_lock::{
            ERTS_PROC_LOCK_BUSY, ERTS_PROC_LOCK_MAIN, erts_try_lock_sig_free_proc,
        };
        let set = if Some(pid) == p.process().self_pid() {
            erts_set_group_leader(p, leader)
        } else {
            let Some(rp) = erts_try_lock_sig_free_proc(pid, ERTS_PROC_LOCK_MAIN, None) else {
                return Term::atom(atoms::BADARG);
            };
            if rp == ERTS_PROC_LOCK_BUSY {
                return Term::atom(atoms::FALSE);
            }
            let mut main = crate::MainLock::from_held(rp.native_abi());
            erts_set_group_leader(&mut crate::CP::new(&rp, &mut main), leader)
        };
        return Term::atom(if set { atoms::TRUE } else { atoms::BADARG });
    }
    if target.classify() == arinsal_term::TermKind::Pid {
        let dep = crate::node_tables::external_dist_entry(target).expect("external pid node");
        if dep.is_this() {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        }
        use crate::dist::{DsigPrep, DsigSendRes, DspLock, ErtsDSigSendContext};
        let mut ctx = ErtsDSigSendContext::default();
        let (code, _) = crate::dist::erts_dsig_prepare(
            &mut ctx,
            &dep,
            Some(&mut *p),
            DspLock::NoLock,
            false,
            true,
            true,
        );
        match code {
            DsigPrep::NotAlive | DsigPrep::NotConnected => {}
            DsigPrep::Pending | DsigPrep::Connected => {
                // erts_dsig_send_group_leader: {DOP_GROUP_LEADER, Leader, Remote}.
                ctx.set_ctl(7, &[leader, target]);
                if crate::dist::dsig_send_ctl(&mut ctx, Some(&mut *p)) == DsigSendRes::Yield {
                    return erts_bif_prep_yield_return(p, Term::atom(atoms::TRUE));
                }
            }
            DsigPrep::WouldSuspend => unreachable!("group_leader allows suspension"),
        }
        return Term::atom(atoms::TRUE);
    }
    Term::atom(atoms::BADARG)
}

/// Store the leader with MAIN held; the dirty scheduler may still own the young heap.
// Port of erts/emulator/beam/bif.c:4861 (erts_set_group_leader), OTP-29.1.1.
pub(crate) fn erts_set_group_leader(p: &mut crate::CP<'_>, leader: Term) -> bool {
    use crate::psflg;
    let state = p.heap_mut().abi.state.read_nob();
    if state.intersects(psflg::EXITING) {
        return false;
    }
    let leader = if !state.intersects(psflg::DIRTY_RUNNING) {
        if leader.is_immed() {
            leader
        } else {
            arinsal_term::copy_struct(
                leader,
                &mut arinsal_term::ProcessHeapHandle(p.heap_mut()),
                arinsal_term::size_object(leader),
            )
        }
    } else {
        let words = arinsal_term::size_object(leader);
        let mut fragment = arinsal_term::message::NodeFragment::new_message_buffer(words);
        let leader = arinsal_term::copy_struct(leader, &mut fragment.fragment_mut(), words);
        p.heap_mut().link_message_buffer(fragment);
        leader
    };
    p.heap_mut().abi.group_leader = leader;
    true
}

/// `erts_internal:group_leader/3`.
// Port of erts/emulator/beam/bif.c (erts_internal_group_leader_3), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_group_leader_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [leader, pid, reference] = bif_args::<3>(reg);
    if !crate::dist::ctl_is_pid(leader) {
        return bif_badarg(c_p);
    }
    let Some(pid) = Pid::from_term(pid) else {
        return bif_badarg(c_p);
    };
    if !crate::dist::ctl_is_internal_ref(reference) {
        return bif_badarg(c_p);
    }
    crate::erl_proc_sig_queue::erts_proc_sig_send_group_leader(Some(p), pid, leader, reference);
    Term::atom(atoms::OK)
}
