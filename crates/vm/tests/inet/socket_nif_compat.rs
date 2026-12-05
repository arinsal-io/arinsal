//! prim_socket (the `socket` NIF) on the real VM against OTP 29.1.1: open/close/finalize,
//! select and cancel, abort/close/registry messages, owner and requestor monitors,
//! send/recv queues, accept/connect, options, ioctl and support tables. Each case runs one
//! function of `socket_nif_compat.erl` under `erl` and under `arinsal` and compares the
//! printed (reference/pid-normalised) result. Every socket binds and connects on loopback.

use super::gen_tcp_socket_compat::compare_in;

const SOURCE: &str = include_str!("socket_nif_compat.erl");

fn compare(function: &str) {
    let _ = compare_in("socket_nif_compat", SOURCE, function);
}

#[test]
fn socket_close_protocol_matches_erts() {
    compare("close_protocol");
}

#[test]
fn socket_close_aborts_acceptors_matches_erts() {
    compare("close_aborts_acceptors");
}

#[test]
fn socket_close_with_pending_select_matches_erts() {
    compare("close_with_pending_select");
}

#[test]
fn socket_owner_exit_closes_matches_erts() {
    compare("owner_exit_closes");
}

#[test]
fn socket_controlling_process_matches_erts() {
    compare("controlling_process");
}

#[test]
fn socket_controlling_process_dead_matches_erts() {
    compare("controlling_process_dead");
}

#[test]
fn socket_acceptor_exit_replaced_matches_erts() {
    compare("acceptor_exit_replaced");
}

#[test]
fn socket_closer_exit_before_finalize_matches_erts() {
    compare("closer_exit_before_finalize");
}

#[test]
fn socket_cancel_requestors_matches_erts() {
    compare("cancel_requestors");
}

#[test]
fn socket_registry_matches_erts() {
    compare("registry");
}

#[test]
fn socket_otp_options_matches_erts() {
    compare("otp_options");
}

#[test]
fn socket_accepted_inherit_matches_erts() {
    compare("accepted_inherit");
}

#[test]
fn socket_info_and_counters_matches_erts() {
    compare("info_and_counters");
}

#[test]
fn socket_selected_socket_released_matches_erts() {
    compare("selected_socket_released");
}

#[test]
fn socket_socket_options_matches_erts() {
    compare("socket_options");
}

#[test]
fn socket_commands_matches_erts() {
    compare("commands");
}

#[test]
fn socket_connect_finalize_matches_erts() {
    compare("connect_finalize");
}

#[test]
fn socket_accept_queue_matches_erts() {
    compare("accept_queue");
}

#[test]
fn socket_send_writers_cancel_matches_erts() {
    compare("send_writers_cancel");
}

#[test]
fn socket_send_failure_aborts_writers_matches_erts() {
    compare("send_failure_aborts_writers");
}

#[test]
fn socket_sendv_iov_matches_erts() {
    compare("sendv_iov");
}

#[test]
fn socket_shutdown_closed_matches_erts() {
    compare("shutdown_closed");
}

#[test]
fn socket_closing_ops_matches_erts() {
    compare("closing_ops");
}

#[test]
fn socket_tcp_round_trip_matches_erts() {
    compare("tcp_round_trip");
}

#[test]
fn socket_udp_round_trip_matches_erts() {
    compare("udp_round_trip");
}

#[test]
fn socket_local_stream_matches_erts() {
    compare("local_stream");
}

#[test]
fn socket_partial_send_large_recv_matches_erts() {
    compare("partial_send_large_recv");
}

#[test]
fn socket_sendfile_loopback_matches_erts() {
    compare("sendfile_loopback");
}

#[test]
fn socket_sendfile_continuation_matches_erts() {
    compare("sendfile_continuation");
}

#[test]
fn socket_sendfile_closing_matches_erts() {
    compare("sendfile_closing");
}

#[test]
fn socket_supports_matches_erts() {
    compare("supports");
}

#[test]
fn socket_ioctl_reads_matches_erts() {
    compare("ioctl_reads");
}

#[test]
fn socket_ioctl_setters_matches_erts() {
    compare("ioctl_setters");
}

#[test]
fn socket_address_normalization_matches_erts() {
    compare("address_normalization");
}

#[test]
fn socket_invalid_options_matches_erts() {
    compare("invalid_options");
}

#[test]
fn socket_select_owner_death_matches_erts() {
    compare("select_owner_death");
}

#[test]
fn socket_short_stream_read_matches_erts() {
    compare("short_stream_read");
}

#[test]
fn socket_readers_queue_matches_erts() {
    compare("readers_queue");
}

#[test]
fn socket_eof_aborts_readers_matches_erts() {
    compare("eof_aborts_readers");
}

#[test]
fn socket_recv_buffer_options_matches_erts() {
    compare("recv_buffer_options");
}

#[test]
fn socket_recv_arguments_matches_erts() {
    compare("recv_arguments");
}

#[test]
fn socket_mmsg_matches_erts() {
    compare("mmsg");
}

#[test]
fn socket_option_table_matches_erts() {
    compare("option_table");
}

#[test]
fn socket_cmsg_matches_erts() {
    compare("cmsg");
}

#[test]
fn socket_fromfd_close_matches_erts() {
    compare("fromfd_close");
}
