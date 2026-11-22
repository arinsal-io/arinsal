# OTP 29.1.1 suite pilot results

| Suite | Cases | erl pass | Arinsal pass | erl-pass/Arinsal-not | Arinsal exit | First failure line / notes |
|---|---:|---:|---:|---:|---:|---|
| `a_SUITE` | 4 | 3/4 | 3/4 | 0 | 0 | none |
| `after_SUITE` | 9 | 9/9 | 9/9 | 0 | 0 | none |
| `alloc_SUITE` | 13 | 1/13 | 1/13 | 0 | 0 | none |
| `application_SUITE` | 0 | 0 | 0 | 0 | 0 | trace: [{ct_run,wait_for_idle,0,[{file,"ct_run.erl"},{line,2616}]}, {ct_run,add_jobs,4,[{file,"ct_run.erl"},{line,2494}]}, {ct_run,do_run_test,3,[{file,"ct_run.erl"},{line,2268}]}, {ct_run,possibly_spawn,4,[{file,"ct_run.erl"},{line,1816}]}, {ct_run,compile_and_run,4,[{file,"ct_run.erl"},{line,1785}]}, {ct_run,run_dir,2,[{file,"ct_run.erl"},{line,1334}]}, {ct_run,run_test1,1,[{file,"ct_run.erl"},{line,898}]}] ct_util_server got EXIT from <0.81.0>: not_alive OTP_SUITE_RESULT=not_alive ; no Arinsal testcase results |
| `argparse_SUITE` | 31 | 31/31 | 31/31 | 0 | 0 | none |
| `array_SUITE` | 52 | 27/52 | 26/52 | 1 | 0 | import_export: failed {{assert |
| `async_ports_SUITE` | 1 | 1/1 | 1/1 | 0 | 0 | none |
| `atomics_SUITE` | 6 | 6/6 | 6/6 | 0 | 0 | none |
| `base64_SUITE` | 19 | 19/19 | 19/19 | 0 | 0 | none |
| `base64_property_test_SUITE` | 24 | 0/24 | 0/24 | 0 | 0 | none |
| `beam_SUITE` | 12 | 12/12 | 12/12 | 0 | 0 | none |
| `beam_lib_SUITE` | 14 | 14/14 | 12/14 | 2 | 0 | md5: failed {badarg; strip_add_chunks: failed {badarg |
| `beam_literals_SUITE` | 14 | 14/14 | 14/14 | 0 | 0 | none |
| `bif_SUITE` | 34 | 29/34 | 28/34 | 1 | 0 | is_process_alive_signal_from: failed testcase_aborted |
| `big_SUITE` | 23 | 23/23 | 18/23 | 5 | 0 | borders: failed {test_case_failed,"failed"}; eq_28: failed {test_case_failed,"failed"}; eq_32: failed {test_case_failed,"failed"}; eq_big: failed {test_case_failed,"failed"}; eq_math: failed {test_case_failed,"failed"} |
| `binary_SUITE` | 55 | 42/55 | 17/55 | 25 | -11 | bad_size: missing; bad_term_to_binary: missing; bad_terms: missing; binary_to_term_trap_crash: missing; bit_sized_binary_sizes: missing; deep: missing; error_after_yield: missing; gc_test: missing; is_binary_test: missing; large: missing; local_ext: missing; more_bad_terms: missing; ordering: missing; otp_5484: missing; otp_5933: missing; otp_6817: missing; otp_8117: missing; otp_8180: missing; robustness: missing; sub_bin_copy: missing; t_hash: missing; term_to_iovec: missing; trapping: missing; unaligned_order: missing; unsorted_map_in_map: missing |
| `binary_module_SUITE` | 19 | 19/19 | 6/19 | 13 | -11 | badargs: missing; check_no_invalid_read_bug: missing; copy: missing; doctests: missing; encode_decode: missing; error_info: missing; guard: missing; hex_encoding: missing; join: missing; list_to_bin: missing; longest_common_trap: missing; random_ref_comp: failed {badarg; referenced: missing |
| `binary_property_test_SUITE` | 55 | 0/55 | 0/55 | 0 | 0 | none |
| `bs_bincomp_SUITE` | 6 | 6/6 | 5/6 | 1 | 0 | tracing: failed {badarg |
| `bs_bit_binaries_SUITE` | 11 | 11/11 | 10/11 | 1 | 0 | append: failed {{badmatch, <<16,31,249,9,1,0,0,0,36,1,0,0,0,0,0,0,226,97,237, 9,1,0,0,0,0,0,0,0,0,0,0,0,132,4,0,0,0,0,0,0,82, 31,249,9,1,0,0,0,36,1,0,0,0,0,0,0,226,97,237,9, 1,0,0,0,0,0,0,0,0,0,0… |
| `bs_construct_SUITE` | 31 | 30/31 | 30/31 | 0 | 0 | none |
| `bs_match_bin_SUITE` | 9 | 9/9 | 9/9 | 0 | 0 | none |
| `bs_match_int_SUITE` | 10 | 10/10 | 10/10 | 0 | 0 | none |
| `bs_match_misc_SUITE` | 20 | 20/20 | 20/20 | 0 | 0 | none |
| `bs_match_tail_SUITE` | 4 | 4/4 | 4/4 | 0 | 0 | none |
| `bs_utf_SUITE` | 8 | 8/8 | 7/8 | 1 | 0 | utf8_illegal_sequences: failed {badarg |
| `busy_port_SUITE` | 18 | 18/18 | 18/18 | 0 | 0 | none |
| `c_SUITE` | 14 | 14/14 | 14/14 | 0 | 0 | none |
| `calendar_SUITE` | 17 | 17/17 | 17/17 | 0 | 0 | none |
| `calendar_prop_SUITE` | 9 | 0/9 | 0/9 | 0 | 0 | none |
| `call_trace_SUITE` | 14 | 14/14 | 14/14 | 0 | 0 | none |
| `code_SUITE` | 29 | 27/29 | 21/29 | 6 | 0 | call_purged_fun_code_altered: failed {{badmatch,timeout}; call_purged_fun_code_gone: failed {{badmatch,timeout}; call_purged_fun_code_reload: failed {{badmatch,timeout}; call_purged_fun_code_there: failed {{badmatch,timeout}; check_process_code_signal_order: failed testcase_aborted; constant_pools: failed {{busy_literal_area_collecor_timout,5000} |
| `code_coverage_SUITE` | 3 | 2/3 | 2/3 | 0 | 0 | none |
| `code_parallel_load_SUITE` | 2 | 2/2 | 0/2 | 2 | 0 | many_load_distributed_only_once: failed {{badmatch,{error,not_purged}}; multiple_load_check_purge_repeat: failed {'EXIT',{badmatch,v1}}, unknown_location |
| `counters_SUITE` | 6 | 6/6 | 6/6 | 0 | 0 | none |
| `crypto_SUITE` | 6 | 6/6 | 4/6 | 2 | -6 | misc_errors: missing; random_lists: missing |
| `ddll_SUITE` | 26 | 26/26 | 26/26 | 0 | 0 | none |
| `decode_packet_SUITE` | 10 | 10/10 | 10/10 | 0 | 0 | none |
| `dets_SUITE` | 51 | 48/51 | 48/51 | 0 | 0 | none |
| `dict_SUITE` | 7 | 7/7 | 7/7 | 0 | 0 | none |
| `digraph_SUITE` | 11 | 11/11 | 11/11 | 0 | 0 | none |
| `digraph_utils_SUITE` | 9 | 9/9 | 9/9 | 0 | 0 | none |
| `dirty_bif_SUITE` | 13 | 8/13 | 7/13 | 1 | 0 | otp_15688: failed {{badmatch |
| `dirty_nif_SUITE` | 25 | 10/25 | 10/25 | 0 | 0 | none |
| `disk_log_SUITE` | 66 | 65/66 | 65/66 | 0 | 0 | none |
| `distribution_SUITE` | 56 | 11/56 | 10/56 | 1 | -9 | hopeful_export_fun_bug: missing |
| `driver_SUITE` | 50 | 41/50 | 39/50 | 2 | 0 | thr_free_drv: failed {{badmatch,false}; thread_mseg_alloc_cache_clean: skipped "No mseg_alloc" |
| `dump_SUITE` | 5 | 0/5 | 0/5 | 0 | 0 | none |
| `edlin_context_SUITE` | 1 | 1/1 | 1/1 | 0 | 0 | none |
| `edlin_expand_SUITE` | 17 | 17/17 | 4/17 | 13 | -11 | check_trailing: missing; erl_1152: missing; fun_completion: missing; function_parameter_completion: missing; invalid_module: missing; map_completion: missing; no_completion: missing; quoted_both: missing; quoted_fun: missing; quoted_module: missing; record_completion: missing; type_completion: missing; unicode: missing |
| `efile_SUITE` | 2 | 0/2 | 0/2 | 0 | 0 | none |
| `epp_SUITE` | 43 | 32/43 | 31/43 | 1 | 0 | encoding: failed {{badmatch, {ok |
| `erl_anno_SUITE` | 12 | 12/12 | 12/12 | 0 | 0 | none |
| `erl_boot_server_SUITE` | 6 | 2/6 | 2/6 | 0 | 0 | none |
| `erl_debugger_SUITE` | 28 | 27/28 | 26/28 | 1 | 0 | test_stack_frames_returns_y_regs_controlled_by_size: failed {{badkey,0} |
| `erl_distribution_SUITE` | 0 | 0 | 0 | 0 | 0 | trace: [{ct_run,wait_for_idle,0,[{file,"ct_run.erl"},{line,2616}]}, {ct_run,add_jobs,4,[{file,"ct_run.erl"},{line,2494}]}, {ct_run,do_run_test,3,[{file,"ct_run.erl"},{line,2268}]}, {ct_run,possibly_spawn,4,[{file,"ct_run.erl"},{line,1816}]}, {ct_run,compile_and_run,4,[{file,"ct_run.erl"},{line,1785}]}, {ct_run,run_dir,2,[{file,"ct_run.erl"},{line,1334}]}, {ct_run,run_test1,1,[{file,"ct_run.erl"},{line,898}]}] ct_util_server got EXIT from <0.81.0>: not_alive OTP_SUITE_RESULT=not_alive ; no Arinsal testcase results |
| `erl_distribution_wb_SUITE` | 4 | 1/4 | 1/4 | 0 | 0 | none |
| `erl_drv_thread_SUITE` | 3 | 0/3 | 0/3 | 0 | 0 | none |
| `erl_eval_SUITE` | 46 | 46/46 | 46/46 | 0 | 0 | none |
| `erl_expand_records_SUITE` | 15 | 15/15 | 15/15 | 0 | 0 | none |
| `erl_internal_SUITE` | 1 | 1/1 | 1/1 | 0 | 0 | none |
| `erl_link_SUITE` | 16 | 6/16 | 6/16 | 0 | 0 | none |
| `erl_lint_SUITE` | 93 | 93/93 | 93/93 | 0 | 0 | none |
| `erl_pp_SUITE` | 47 | 46/47 | 46/47 | 0 | 0 | none |
| `erl_prim_loader_SUITE` | 14 | 6/14 | 6/14 | 0 | 0 | none |
| `erl_scan_SUITE` | 13 | 13/13 | 13/13 | 0 | 0 | none |
| `erpc_SUITE` | 24 | 3/24 | 3/24 | 0 | 0 | none |
| `error_handler_SUITE` | 1 | 1/1 | 1/1 | 0 | 0 | none |
| `error_logger_SUITE` | 13 | 11/13 | 11/13 | 0 | 0 | none |
| `error_logger_h_SUITE` | 4 | 0/4 | 0/4 | 0 | 0 | none |
| `error_logger_warn_SUITE` | 0 | 0 | 0 | 0 | 0 | trace: [{ct_run,wait_for_idle,0,[{file,"ct_run.erl"},{line,2616}]}, {ct_run,add_jobs,4,[{file,"ct_run.erl"},{line,2494}]}, {ct_run,do_run_test,3,[{file,"ct_run.erl"},{line,2268}]}, {ct_run,possibly_spawn,4,[{file,"ct_run.erl"},{line,1816}]}, {ct_run,compile_and_run,4,[{file,"ct_run.erl"},{line,1785}]}, {ct_run,run_dir,2,[{file,"ct_run.erl"},{line,1334}]}, {ct_run,run_test1,1,[{file,"ct_run.erl"},{line,898}]}] ct_util_server got EXIT from <0.81.0>: not_alive OTP_SUITE_RESULT=not_alive ; no Arinsal testcase results |
| `erts_debug_SUITE` | 8 | 7/8 | 6/8 | 1 | 0 | t_copy_shared: failed {test_case_failed,"FAILED MATCH"} |
| `escript_SUITE` | 17 | 17/17 | 17/17 | 0 | 0 | none |
| `estone_SUITE` | 1 | 1/1 | 1/1 | 0 | 0 | none |
| `ets_SUITE` | 162 | 159/162 | 154/162 | 6 | 0 | delete_large_tab: failed {test_case_failed,"Failed memory check"}; doctests: failed {badarg; evil_delete: failed {test_case_failed,"Failed memory check"}; fixtable_iter_bag: failed {test_case_failed,"Failed memory check"}; update_element: failed {badarg; update_element_default: failed {badarg |
| `ets_property_test_SUITE` | 4 | 0/4 | 0/4 | 0 | 0 | none |
| `ets_tough_SUITE` | 1 | 1/1 | 1/1 | 0 | 0 | none |
| `evil_SUITE` | 9 | 9/9 | 9/9 | 0 | 0 | none |
| `exception_SUITE` | 16 | 14/16 | 14/16 | 0 | 0 | none |
| `file_SUITE` | 91 | 83/91 | 75/91 | 8 | 0 | append: failed {{badmatch, {ok,<<0,0,0,0,116,32,108,105,110,101,10,83,101, 99,111,110,100,32,108,105,110,101,115,32, 99,111,109,101,115,32,104,101,114,101,10, 65,110,100,32,104,101,114,101,32,105…; new_modes: failed {{badmatch, {error, {1,erl_parse, ["syntax error before: ","']'"]}}}; old_modes: failed {{badmatch, {error, {1,erl_parse, ["syntax error before: ","']'"]}}}; path_script: failed {{badmatch, {error, {2,file, {error, {unbound_var,'A'}; read_line_1: failed {{bad_generator,{error,badarg}}; read_line_3: failed {badarg; read_line_4: failed {badarg; script1: failed {{badmatch, {error, {1,erl_parse, ["syntax error before: ","'='"]}}} |
| `file_name_SUITE` | 4 | 2/4 | 2/4 | 0 | 0 | none |
| `file_sorter_SUITE` | 19 | 19/19 | 13/19 | 6 | 0 | many: failed {{badmatch, {error, {bad_term, "/private/var/folders/v5/w846m1655ylfpfnhmtgfbnvm0000gn/T/otp-file_sorter-arinsal-albacvna/ct_run.nonode@nohost.2026-11-09_16.47.36/T.otp-file_sorter…; term_check: failed {{badmatch, {error, {bad_term, "/private/var/folders/v5/w846m1655ylfpfnhmtgfbnvm0000gn/T/otp-file_sorter-arinsal-albacvna/ct_run.nonode@nohost.2026-11-09_16.47.36/T.otp-file_sorter…; term_keymerge: failed {{case_clause, {error, {1,erl_parse, ["syntax error before: ","'¢'"]}}}; term_keysort: failed {{badmatch, {error, {bad_term, "/private/var/folders/v5/w846m1655ylfpfnhmtgfbnvm0000gn/T/otp-file_sorter-arinsal-albacvna/ct_run.nonode@nohost.2026-11-09_16.47.36/T.otp-file_sorter…; term_merge: failed {{case_clause, {error, {1,erl_parse, ["syntax error before: ","'@'"]}}}; term_sort: failed {{case_clause,{error,{1,erl_parse,"bad term"}}} |
| `filelib_SUITE` | 22 | 21/22 | 21/22 | 0 | 0 | none |
| `filename_SUITE` | 25 | 25/25 | 25/25 | 0 | 0 | none |
| `fixtable_SUITE` | 7 | 7/7 | 7/7 | 0 | 0 | none |
| `float_SUITE` | 15 | 14/15 | 14/15 | 0 | 0 | none |
| `format_SUITE` | 1 | 1/1 | 1/1 | 0 | 0 | none |
| `fun_SUITE` | 18 | 17/18 | 17/18 | 0 | 0 | none |
| `gb_sets_property_test_SUITE` | 18 | 0/18 | 0/18 | 0 | 0 | none |
| `gc_SUITE` | 10 | 10/10 | 9/10 | 1 | 0 | alias_signals_in_gc: failed testcase_aborted |
| `gen_event_SUITE` | 31 | 31/31 | 30/31 | 1 | 0 | auto_hibernate: failed {test_case_failed,not_in_erlang_hibernate_3} |
| `gen_fsm_SUITE` | 37 | 37/37 | 37/37 | 0 | 0 | none |
| `gen_sctp_SUITE` | 35 | 0/35 | 0/35 | 0 | 0 | none |
| `gen_server_SUITE` | 74 | 57/74 | 56/74 | 1 | 0 | handle_event_timeout_infinity: failed testcase_aborted_or_killed, unknown_location |
| `gen_statem_SUITE` | 62 | 59/62 | 59/62 | 0 | 0 | none |
| `gen_tcp_api_SUITE` | 30 | 26/30 | 6/30 | 20 | 0 | s_accept_with_explicit_socket_backend: failed testcase_aborted_or_killed, unknown_location; t_accept_inet6_tclass: failed {{not_ok,{error,einval}}; t_fdconnect: failed {test_case_failed, {unexpected_connect_error,exbadport; t_fdopen: failed testcase_aborted_or_killed, unknown_location; t_implicit_inet6: skipped "Accept failed: einval"; t_local_basic: skipped AF_LOCAL not supported; t_local_fdopen: skipped AF_LOCAL not supported; t_local_fdopen_connect: skipped AF_LOCAL not supported; t_local_fdopen_connect_unbound: skipped AF_LOCAL not supported; t_local_fdopen_listen: skipped AF_LOCAL not supported; t_local_fdopen_listen_unbound: skipped AF_LOCAL not supported; t_local_unbound: skipped AF_LOCAL not supported; t_module_connect: failed testcase_aborted_or_killed, unknown_location; t_recv_delim: failed testcase_aborted_or_killed, unknown_location; t_recv_eof: failed testcase_aborted_or_killed, unknown_location; t_recv_timeout: failed testcase_aborted_or_killed, unknown_location; t_shutdown_async: failed testcase_aborted_or_killed, unknown_location; t_shutdown_both: failed testcase_aborted_or_killed, unknown_location; t_shutdown_write: failed testcase_aborted_or_killed, unknown_location; t_simple_local_sockaddr_in_send_recv: failed testcase_aborted_or_killed, unknown_location |
| `gen_tcp_echo_SUITE` | 9 | 9/9 | 4/9 | 5 | -9 | active_echo: failed testcase_aborted; active_once_echo: failed testcase_aborted; passive_echo: failed testcase_aborted; slow_active_echo: failed testcase_aborted; slow_passive_echo: failed testcase_aborted |
| `gen_tcp_misc_SUITE` | 68 | 51/68 | 5/68 | 46 | -9 | accept_system_limit: missing; accept_timeout: missing; accept_timeouts_in_order: missing; accept_timeouts_in_order2: missing; accept_timeouts_in_order3: missing; accept_timeouts_in_order4: missing; accept_timeouts_in_order5: missing; accept_timeouts_in_order6: missing; accept_timeouts_in_order7: missing; accept_timeouts_mixed: missing; active_n: failed testcase_aborted_or_killed, unknown_location; active_n_closed: failed testcase_aborted_or_killed, unknown_location; busy_disconnect_active: failed testcase_aborted_or_killed, unknown_location; busy_disconnect_passive: failed testcase_aborted_or_killed, unknown_location; busy_send: failed testcase_aborted_or_killed, unknown_location; data_before_close: failed testcase_aborted_or_killed, unknown_location; econnreset_after_async_send_active: failed testcase_aborted_or_killed, unknown_location; econnreset_after_async_send_active_once: failed testcase_aborted_or_killed, unknown_location; econnreset_after_async_send_passive: failed testcase_aborted_or_killed, unknown_location; econnreset_after_sync_send: failed testcase_aborted_or_killed, unknown_location; fill_sendq: missing; http_bad_packet: failed testcase_aborted_or_killed, unknown_location; killing_acceptor: missing; killing_multi_acceptors: missing; killing_multi_acceptors2: missing; linger_zero: failed testcase_aborted_or_killed, unknown_location; linger_zero_sndbuf: failed testcase_aborted_or_killed, unknown_location; multi_accept_close_listen: missing; otp_7731: missing; otp_7816: missing; otp_8102: missing; otp_9389: missing; partial_recv_and_close: missing; partial_recv_and_close_2: missing; partial_recv_and_close_3: missing; passive_sockets: failed {test_case_failed, {"Did not get {error, closed} before other error", {error,timeout}}}; primitive_accept: missing; several_accepts_in_one_go: missing; show_econnreset_active: failed testcase_aborted_or_killed, unknown_location; show_econnreset_active_once: failed testcase_aborted_or_killed, unknown_location; show_econnreset_passive: failed testcase_aborted_or_killed, unknown_location; shutdown_active: failed testcase_aborted_or_killed, unknown_location; shutdown_passive: failed testcase_aborted_or_killed, unknown_location; shutdown_pending: failed testcase_aborted_or_killed, unknown_location; wrapping_oct: missing; zombie_sockets: missing |
| `gen_tcp_socket_SUITE` | 11 | 11/11 | 0/11 | 11 | 0 | active_1: failed testcase_aborted; active_20: failed testcase_aborted; active_5: failed testcase_aborted; active_false: failed testcase_aborted; active_once: failed testcase_aborted; active_raw: failed testcase_aborted; active_true: failed testcase_aborted; socket_packet: failed testcase_aborted; socket_packet_buf: failed testcase_aborted; socket_packet_cheat: failed testcase_aborted; socket_raw: failed testcase_aborted |
| `gen_udp_SUITE` | 47 | 36/47 | 21/47 | 15 | 0 | active_n: failed {error,udp_passive_failure}; binary_passive_recv: failed {{badmatch,{error,einval}}; buffer_size: failed {test_case_failed, {reply_mismatch,2, {timeout,[]}, [correct], 8448, {ok,[{sndbuf,9728},{recbuf,9216}]}}}; local_fdopen: failed {{not_ok,{error,exbadport}}; local_fdopen_unbound: failed {{not_ok,{error,exbadport}}; max_buffer_size: failed {test_case_failed,{unexpected_buffer_size,9216}}; open_fd: failed {{badmatch,{error,exbadport}}; otp_18323_open: failed {{badmatch,{error,einval}}; otp_20102: failed {{badmatch,{error,timeout}}; reconnect: skipped "Failed open initial port: einval"; recv_poll_after_active_once: failed testcase_aborted; recvtclass: failed {{badmatch,{error,einval}}; sendtclass: failed {{badmatch,{error,einval}}; t_module_open: failed {listen,einval}; t_simple_local_sockaddr_in_send_recv: failed {test_case_failed,receive_timeout} |
| `global_SUITE` | 0 | 0 | 0 | 0 | 0 | trace: [{ct_run,wait_for_idle,0,[{file,"ct_run.erl"},{line,2616}]}, {ct_run,add_jobs,4,[{file,"ct_run.erl"},{line,2494}]}, {ct_run,do_run_test,3,[{file,"ct_run.erl"},{line,2268}]}, {ct_run,possibly_spawn,4,[{file,"ct_run.erl"},{line,1816}]}, {ct_run,compile_and_run,4,[{file,"ct_run.erl"},{line,1785}]}, {ct_run,run_dir,2,[{file,"ct_run.erl"},{line,1334}]}, {ct_run,run_test1,1,[{file,"ct_run.erl"},{line,898}]}] ct_util_server got EXIT from <0.81.0>: not_alive OTP_SUITE_RESULT=not_alive ; no Arinsal testcase results |
| `global_group_SUITE` | 10 | 0/10 | 0/10 | 0 | 0 | none |
| `graph_SUITE` | 20 | 20/20 | 20/20 | 0 | 0 | none |
| `group_SUITE` | 1 | 1/1 | 1/1 | 0 | 0 | none |
| `guard_SUITE` | 6 | 6/6 | 6/6 | 0 | 0 | none |
| `hash_SUITE` | 29 | 27/29 | 26/29 | 1 | 0 | test_phash2_binary_aligned_and_unaligned_equal: failed {badarg |
| `hash_property_test_SUITE` | 3 | 0/3 | 0/3 | 0 | 0 | none |
| `heart_SUITE` | 12 | 0/12 | 0/12 | 0 | 0 | none |
| `hello_SUITE` | 1 | 1/1 | 1/1 | 0 | 0 | none |
| `hibernate_SUITE` | 10 | 10/10 | 10/10 | 0 | 0 | none |
| `id_transform_SUITE` | 1 | 0/1 | 0/1 | 0 | 0 | none |
| `inet_SUITE` | 36 | 19/36 | 14/36 | 5 | 0 | getif: failed {'EXIT',error}, unknown_location; getifaddrs: failed {{badmatch,{error,einval}}; getservbyname_overflow: failed {{badmatch,{error,exbadport}}; socknames_tcp: skipped {listen_socket,exbadport}; socknames_udp: skipped {listen_socket,exbadport} |
| `inet_res_SUITE` | 0 | 0 | 0 | 0 | 1 | suite/helper compile failed (1): /var/folders/v5/w846m1655ylfpfnhmtgfbnvm0000gn/T/otp-inet_res-source-mb7au8vi/test/code_a_test.beam: Module name 'code_b_test' does not match file name 'code_a_test' ; suite/helper compile failed (1): /var/folders/v5/w846m1655ylfpfnhmtgfbnvm0000gn/T/otp-inet_res-source-mb7au8vi/test/code_a_test.beam: Module name 'code_b_test' does not match file name 'code_a_test' |
| `inet_sockopt_SUITE` | 18 | 14/18 | 9/18 | 5 | 0 | large_raw: failed {test_case_failed, {unexpected, {ok,[{raw,65535,128,<<1,0,0,0,10,0,0,0>>}]}}}; large_raw_getbin: failed {test_case_failed, {unexpected, {ok,[{raw,65535,128,<<1,0,0,0,10,0,0,0>>}]}}}; loop_all: failed {listen,einval}; multiple_raw: failed {{badmatch,{error,einval}}; multiple_raw_getbin: failed {{badmatch,{error,einval}} |
| `init_SUITE` | 20 | 10/20 | 10/20 | 0 | 0 | none |
| `interactive_shell_SUITE` | 60 | 3/60 | 3/60 | 0 | 0 | none |
| `io_SUITE` | 57 | 54/57 | 50/57 | 4 | 0 | io_fread_newlines: failed {{case_clause,{error,{fread,integer}}}; limit_term: failed {function_clause; otp_14175: failed {function_clause; otp_6708: failed {fail,<<"{dskljsadfkjsdlkjflksdjflksdjfklsdjklfjsdklfjlsdjfkl,jksd,\n lkjsdf,kljsdf,kljsf,kljsdf,kljsdf,jkldf,jklsdf,kljsdf,\n … |
| `io_ansi_SUITE` | 6 | 0/6 | 0/6 | 0 | 0 | none |
| `io_proto_SUITE` | 28 | 0/28 | 0/28 | 0 | 0 | none |
| `iovec_SUITE` | 13 | 13/13 | 13/13 | 0 | 0 | none |
| `jit_SUITE` | 6 | 2/6 | 2/6 | 0 | 0 | none |
| `json_SUITE` | 28 | 23/28 | 23/28 | 0 | 0 | none |
| `kernel_SUITE` | 3 | 2/3 | 2/3 | 0 | 0 | none |
| `kernel_config_SUITE` | 2 | 1/2 | 1/2 | 0 | 0 | none |
| `lcnt_SUITE` | 5 | 0/5 | 0/5 | 0 | 0 | none |
| `list_bif_SUITE` | 9 | 8/9 | 8/9 | 0 | 0 | none |
| `lists_SUITE` | 78 | 78/78 | 78/78 | 0 | 0 | none |
| `lists_property_test_SUITE` | 107 | 0/107 | 0/107 | 0 | 0 | none |
| `log_mf_h_SUITE` | 1 | 1/1 | 1/1 | 0 | 0 | none |
| `logger_SUITE` | 30 | 26/30 | 26/30 | 0 | 0 | none |
| `logger_disk_log_h_SUITE` | 29 | 27/29 | 24/29 | 3 | 0 | disk_log_wrap: failed {{case_clause,{error,enoent}}; limit_burst_disabled: auto_skipped {failed, {ct_framework,init_tc, {testcase_aborted, {arinsal_case_timeout,sync_failure,20000}}}}; op_switch_to_flush: failed testcase_aborted |
| `logger_env_var_SUITE` | 34 | 3/34 | 3/34 | 0 | 0 | none |
| `logger_filters_SUITE` | 3 | 3/3 | 3/3 | 0 | 0 | none |
| `logger_formatter_SUITE` | 18 | 18/18 | 18/18 | 0 | 0 | none |
| `logger_legacy_SUITE` | 6 | 6/6 | 6/6 | 0 | 0 | none |
| `logger_olp_SUITE` | 1 | 1/1 | 1/1 | 0 | 0 | none |
| `logger_proxy_SUITE` | 8 | 6/8 | 5/8 | 1 | 0 | remote_emulator: failed timeout |
| `logger_simple_h_SUITE` | 6 | 3/6 | 3/6 | 0 | 0 | none |
| `logger_std_h_SUITE` | 46 | 39/46 | 36/46 | 3 | 0 | limit_burst_disabled: auto_skipped {failed, {ct_framework,init_tc, {testcase_aborted, {arinsal_case_timeout,sync_failure,20000}}}}; op_switch_to_flush_tty: failed testcase_aborted; sync: failed {test_case_failed,{timeout,tracer}} |
| `logger_stress_SUITE` | 13 | 0/13 | 0/13 | 0 | 0 | none |
| `lttng_SUITE` | 9 | 0/9 | 0/9 | 0 | 0 | none |
| `map_SUITE` | 64 | 63/64 | 62/64 | 1 | 0 | t_tracing: failed testcase_aborted |
| `maps_SUITE` | 32 | 32/32 | 32/32 | 0 | 0 | none |
| `match_spec_SUITE` | 30 | 28/30 | 27/30 | 1 | 0 | ms_trace3: failed {test_case_failed, {got_unexpected, {trace,<0.381.0>,'receive', {<0.380.0>,#Ref<0.26943.4005822465.261235>, started}}}} |
| `math_SUITE` | 4 | 4/4 | 4/4 | 0 | 0 | none |
| `message_queue_data_SUITE` | 5 | 4/5 | 4/5 | 0 | 0 | none |
| `module_info_SUITE` | 6 | 6/6 | 6/6 | 0 | 0 | none |
| `monitor_SUITE` | 25 | 16/25 | 14/25 | 2 | 0 | down_on_alias_gh5310: failed testcase_aborted; monitor_3_noproc_gh6185: failed {test_case_failed,missing_alias_message} |
| `ms_transform_SUITE` | 28 | 28/28 | 28/28 | 0 | 0 | none |
| `mtx_SUITE` | 22 | 22/22 | 21/22 | 1 | 0 | hammer_sched_freqread_tryrwlock: failed testcase_aborted |
| `multi_load_SUITE` | 3 | 3/3 | 1/3 | 2 | 0 | errors: failed {badarg; on_load: failed {badarg |
| `native_record_SUITE` | 10 | 9/10 | 9/10 | 0 | 0 | none |
| `nested_SUITE` | 4 | 4/4 | 4/4 | 0 | 0 | none |
| `net_SUITE` | 11 | 0/11 | 0/11 | 0 | 0 | none |
| `nif_SUITE` | 80 | 78/80 | 63/80 | 15 | -6 | match_state_arg: missing; nif_atom_out_cache_index: missing; nif_exception: failed {{badmatch; nif_internal_hash: missing; nif_internal_hash_salted: missing; nif_ioq: missing; nif_phash2: missing; nif_schedule: failed {{badmatch; nif_term_size: missing; nif_term_type: missing; nif_whereis: missing; nif_whereis_parallel: missing; nif_whereis_threaded: missing; otp_9828: failed {badarg; pid: missing |
| `node_container_SUITE` | 20 | 12/20 | 10/20 | 2 | 0 | magic_ref: failed {{badmatch,{32740942672,2,true}}; match_spec_refc: failed {{badmatch,0} |
| `nofrag_SUITE` | 5 | 5/5 | 5/5 | 0 | 0 | none |
| `num_bif_SUITE` | 11 | 11/11 | 11/11 | 0 | 0 | none |
| `op_SUITE` | 12 | 12/12 | 12/12 | 0 | 0 | none |
| `os_SUITE` | 21 | 19/21 | 19/21 | 0 | 0 | none |
| `os_signal_SUITE` | 10 | 10/10 | 10/10 | 0 | 0 | none |
| `pdict_SUITE` | 8 | 8/8 | 8/8 | 0 | 0 | none |
| `peer_SUITE` | 31 | 15/31 | 12/31 | 3 | 0 | basic: failed {timeout, {gen_server,call, [<0.407.0>, {call,erlang,spawn, [#Fun<peer_SUITE.1.29913306>]}, 5000]}}; detached: failed {timeout, {gen_server,call, [<0.422.0>, {call,erlang,spawn, [#Fun<peer_SUITE.2.29913306>]}, 5000]}}; io_redirect: failed {timeout, {gen_server,call, [<0.438.0>, {call,erlang,apply,[io,format,["second."]]}, 5000]}} |
| `persistent_term_SUITE` | 22 | 22/22 | 22/22 | 0 | 0 | none |
| `pg_SUITE` | 28 | 8/28 | 8/28 | 0 | 0 | none |
| `pool_SUITE` | 2 | 0/2 | 0/2 | 0 | 0 | none |
| `port_SUITE` | 74 | 68/74 | 68/74 | 0 | 0 | none |
| `port_bif_SUITE` | 9 | 9/9 | 9/9 | 0 | 0 | none |
| `port_trace_SUITE` | 21 | 21/21 | 21/21 | 0 | 0 | none |
| `prim_eval_SUITE` | 1 | 1/1 | 1/1 | 0 | 0 | none |
| `prim_file_SUITE` | 41 | 40/41 | 40/41 | 0 | 0 | none |
| `prim_net_SUITE` | 6 | 0/6 | 0/6 | 0 | 0 | none |
| `proc_lib_SUITE` | 17 | 16/17 | 16/17 | 0 | 0 | none |
| `process_SUITE` | 104 | 70/104 | 68/104 | 2 | 0 | process_info_other_message_queue_len_signal_race: failed testcase_aborted; processes_this_tab: failed {test_case_failed,unexpected_result} |
| `process_max_heap_size_SUITE` | 1 | 1/1 | 1/1 | 0 | 0 | none |
| `proplists_SUITE` | 4 | 4/4 | 4/4 | 0 | 0 | none |
| `pseudoknot_SUITE` | 1 | 1/1 | 1/1 | 0 | 0 | none |
| `qlc_SUITE` | 65 | 64/65 | 64/65 | 0 | 0 | none |
| `queue_SUITE` | 7 | 7/7 | 7/7 | 0 | 0 | none |
| `queue_property_test_SUITE` | 72 | 0/72 | 0/72 | 0 | 0 | none |
| `ram_file_SUITE` | 9 | 8/9 | 8/9 | 0 | 0 | none |
| `rand_SUITE` | 29 | 29/29 | 8/29 | 21 | -6 | api_eq: failed {{badmatch, {<<96,181,130,10,1,0,0,0,50,144,128,10,1,0,0,0,18, 178,228,3,1,0,0,0,0,0,0,0,0,0,0,0,224,0,0,0,0,0, 0,0,218,183,130,10,1,0,0,0,239,226,247,228,55, 28,26,21,22,189,230,1…; basic_stats_bytes: missing; basic_stats_shuffle: missing; basic_stats_standard_normal: missing; basic_stats_uniform_1: missing; basic_stats_uniform_2: missing; bytes_count: failed {{85, <<137,175,174,211,206,43,165,34,3,84,204,224,8,163,48, 68,86,68,177,252,128,189,220,117,41,197,8,79,220, 103,191,210,149,226,81,61,3,47,107,164,219,212,141, 167,179,168,173,1…; doctests: missing; initial_jump: missing; measure: missing; measure_shuffle: missing; plugin: missing; reference_jump_procdict: missing; reference_jump_state: missing; short_jump: missing; shuffle_elements: missing; shuffle_reference: missing; stats_standard_normal: missing; stats_standard_normal_box_muller: missing; stats_standard_normal_box_muller_2: missing; uniform_real_conv: missing |
| `random_SUITE` | 3 | 3/3 | 3/3 | 0 | 0 | none |
| `re_SUITE` | 37 | 36/37 | 33/37 | 3 | 0 | old_pcre1: failed {badarg; pattern_is_sub_binary: failed {badarg; pcre2: failed {badarg |
| `receive_SUITE` | 14 | 12/14 | 10/14 | 2 | 0 | call_with_huge_message_queue: failed testcase_aborted; multi_recv_opt_clear: failed testcase_aborted |
| `records_SUITE` | 2 | 1/2 | 1/2 | 0 | 0 | none |
| `ref_SUITE` | 5 | 4/5 | 4/5 | 0 | 0 | none |
| `register_SUITE` | 1 | 1/1 | 1/1 | 0 | 0 | none |
| `rpc_SUITE` | 19 | 3/19 | 3/19 | 0 | 0 | none |
| `save_calls_SUITE` | 2 | 2/2 | 2/2 | 0 | 0 | none |
| `scheduler_SUITE` | 25 | 14/25 | 13/25 | 1 | 0 | bound_process: failed testcase_aborted |
| `select_SUITE` | 2 | 2/2 | 2/2 | 0 | 0 | none |
| `send_term_SUITE` | 1 | 1/1 | 1/1 | 0 | 0 | none |
| `sendfile_SUITE` | 14 | 14/14 | 14/14 | 0 | 0 | none |
| `sensitive_SUITE` | 12 | 12/12 | 12/12 | 0 | 0 | none |
| `seq_trace_SUITE` | 20 | 13/20 | 13/20 | 0 | 0 | none |
| `sets_SUITE` | 21 | 21/21 | 21/21 | 0 | 0 | none |
| `sets_property_test_SUITE` | 21 | 0/21 | 0/21 | 0 | 0 | none |
| `shell_SUITE` | 37 | 30/37 | 28/37 | 2 | -11 | records: missing; typed_records: missing |
| `shell_docs_SUITE` | 12 | 11/12 | 0/12 | 11 | -11 | ansi: missing; columns: missing; doctests: missing; links: missing; normalize: missing; render: missing; render_callback: missing; render_function: missing; render_man: missing; render_non_native: missing; render_type: missing |
| `shell_docs_markdown_SUITE` | 99 | 99/99 | 99/99 | 0 | 0 | none |
| `sigils_SUITE` | 3 | 3/3 | 3/3 | 0 | 0 | none |
| `signal_SUITE` | 39 | 22/39 | 22/39 | 0 | 0 | none |
| `slave_SUITE` | 4 | 0/4 | 0/4 | 0 | 0 | none |
| `small_SUITE` | 13 | 13/13 | 13/13 | 0 | 0 | none |
| `smoke_test_SUITE` | 3 | 2/3 | 2/3 | 0 | 0 | none |
| `socket_SUITE` | 98 | 0/98 | 0/98 | 0 | 0 | none |
| `socket_api_SUITE` | 150 | 0/150 | 0/150 | 0 | 0 | none |
| `socket_sctp_SUITE` | 0 | 0 | 0 | 0 | 1 | suite/helper compile failed (1): /var/folders/v5/w846m1655ylfpfnhmtgfbnvm0000gn/T/otp-socket_sctp-source-_jbql0_o/test/code_a_test.beam: Module name 'code_b_test' does not match file name 'code_a_test' ; suite/helper compile failed (1): /var/folders/v5/w846m1655ylfpfnhmtgfbnvm0000gn/T/otp-socket_sctp-source-_jbql0_o/test/code_a_test.beam: Module name 'code_b_test' does not match file name 'code_a_test' |
| `socket_sctp_example_SUITE` | 2 | 0/2 | 0/2 | 0 | 0 | none |
| `socket_traffic_SUITE` | 69 | 0/69 | 0/69 | 0 | 0 | none |
| `socket_ttest_SUITE` | 228 | 0/228 | 0/228 | 0 | 0 | none |
| `sofs_SUITE` | 60 | 60/60 | 60/60 | 0 | 0 | none |
| `standard_error_SUITE` | 4 | 4/4 | 4/4 | 0 | 0 | none |
| `statistics_SUITE` | 18 | 18/18 | 17/18 | 1 | 0 | reductions: failed {if_clause |
| `stdlib_SUITE` | 3 | 2/3 | 2/3 | 0 | 0 | none |
| `stdlib_bench_SUITE` | 47 | 47/47 | 19/47 | 28 | -9 | double_random_to_list: missing; double_random_to_list_array: missing; generic: missing; generic_fsm: missing; generic_fsm_transit: missing; generic_log: missing; generic_log100: missing; generic_statem: missing; generic_statem_complex: missing; generic_statem_log: missing; generic_statem_log100: missing; generic_statem_transit: missing; generic_timer: missing; matches_single_pattern_eventual_match: missing; matches_single_pattern_frequent_match: missing; multi_big: missing; multi_medium: missing; multi_small: missing; sched_big: missing; sched_medium: missing; sched_small: missing; simple: missing; simple_mon: missing; simple_timer: missing; simple_timer_mon: missing; single_big: missing; single_medium: missing; single_small: missing |
| `string_SUITE` | 46 | 46/46 | 46/46 | 0 | 0 | none |
| `supervisor_SUITE` | 96 | 96/96 | 96/96 | 0 | 0 | none |
| `supervisor_bridge_SUITE` | 7 | 7/7 | 7/7 | 0 | 0 | none |
| `sys_SUITE` | 7 | 7/7 | 7/7 | 0 | 0 | none |
| `system_info_SUITE` | 12 | 10/12 | 10/12 | 0 | 0 | none |
| `system_profile_SUITE` | 6 | 6/6 | 6/6 | 0 | 0 | none |
| `tar_SUITE` | 28 | 27/28 | 27/28 | 0 | 0 | none |
| `time_SUITE` | 18 | 16/18 | 16/18 | 0 | 0 | none |
| `timer_SUITE` | 1 | 1/1 | 1/1 | 0 | 0 | none |
| `timer_bif_SUITE` | 23 | 20/23 | 19/23 | 1 | 0 | huge_timeout: failed testcase_aborted_or_killed, unknown_location |
| `timer_simple_SUITE` | 48 | 48/48 | 48/48 | 0 | 0 | none |
| `trace_SUITE` | 39 | 34/39 | 31/39 | 3 | 0 | suspend: failed {badarg; suspend_opts: failed {badarg; suspender_exit: failed {{badmatch, {badarg |
| `trace_bif_SUITE` | 7 | 7/7 | 6/7 | 1 | -9 | trace_bif_return: failed {test_case_failed, "Expected: {trace_ts, <0.157.0>, return_to, {trace_bif_SUITE, bif_process, 0}, TimeStamp}},\nGot: {trace_ts,<0.157.0>,return_to,{erlang,apply,3},{1794,84061,3667… |
| `trace_call_count_SUITE` | 5 | 5/5 | 5/5 | 0 | 0 | none |
| `trace_call_memory_SUITE` | 12 | 12/12 | 6/12 | 6 | -6 | big_words: missing; conflict_traces: missing; delayed_gc: missing; spawn_memory: missing; spawn_memory_lambda: missing; trace_all: missing |
| `trace_call_time_SUITE` | 17 | 17/17 | 13/17 | 4 | -6 | catch_crash: missing; combo: failed {{badmatch,time_error}; dead_tracer: failed testcase_aborted; trace_info_killed: missing |
| `trace_local_SUITE` | 25 | 25/25 | 25/25 | 0 | 0 | none |
| `trace_meta_SUITE` | 8 | 8/8 | 8/8 | 0 | 0 | none |
| `trace_nif_SUITE` | 6 | 6/6 | 6/6 | 0 | 0 | none |
| `trace_port_SUITE` | 10 | 10/10 | 10/10 | 0 | 0 | none |
| `trace_session_SUITE` | 20 | 19/20 | 19/20 | 0 | 0 | none |
| `tracer_SUITE` | 21 | 21/21 | 21/21 | 0 | 0 | none |
| `tuple_SUITE` | 20 | 20/20 | 20/20 | 0 | 0 | none |
| `unicode_SUITE` | 20 | 18/20 | 1/20 | 17 | -11 | bin_is_7bit: missing; binaries_errors_limit: missing; category: missing; error_info: missing; ex_binaries_errors_utf16_big: missing; ex_binaries_errors_utf16_little: missing; ex_binaries_errors_utf32_big: missing; ex_binaries_errors_utf32_little: missing; ex_binaries_errors_utf8: missing; exceptions: missing; huge_illegal_code_points: missing; incomplete_utf32_to_latin1: missing; latin1: missing; normalize: missing; random_lists: missing; roundtrips: missing; utf8_illegal_sequences_bif: failed {{badmatch, {badarg |
| `unicode_util_SUITE` | 17 | 17/17 | 15/17 | 2 | -11 | count: missing; lookup: missing |
| `unique_SUITE` | 2 | 1/2 | 1/2 | 0 | 0 | none |
| `uri_string_SUITE` | 73 | 72/73 | 72/73 | 0 | 0 | none |
| `uri_string_property_test_SUITE` | 2 | 0/2 | 0/2 | 0 | 0 | none |
| `win32reg_SUITE` | 6 | 0/6 | 0/6 | 0 | 0 | none |
| `wrap_log_reader_SUITE` | 9 | 9/9 | 9/9 | 0 | 0 | none |
| `y2k_SUITE` | 8 | 8/8 | 8/8 | 0 | 0 | none |
| `z_SUITE` | 9 | 5/9 | 5/9 | 0 | 0 | none |
| `zip_SUITE` | 30 | 26/30 | 26/30 | 0 | 0 | none |
| `zlib_SUITE` | 36 | 36/36 | 34/36 | 2 | 0 | api_deflateSetDictionary: failed {test_case_failed, "Failed to match \"? EXIT ( badarg )\", actual result was 27000995"}; api_inflateSetDictionary: failed {test_case_failed, "Failed to match \"? EXIT ( badarg )\", actual result was {'EXIT',\n {stream_error,\n … |
| `zstd_SUITE` | 10 | 10/10 | 10/10 | 0 | 0 | none |
| `zzz_SUITE` | 1 | 1/1 | 1/1 | 0 | 0 | none |
