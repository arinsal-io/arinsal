//! Port of erts/emulator/beam/erl_proc_sig_queue.c (ErtsSigGroupLeader), OTP-29.1.1.

mod raw;

pub use raw::{GroupLeaderRequest, GroupLeaderSender, erts_sig_group_leader};
