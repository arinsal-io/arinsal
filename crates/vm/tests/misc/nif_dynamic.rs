//! Dynamic `load_nif`, OTP `crypto.so`, and `erl_tracer` against erl 29.1.1.

use arinsal_difftest::child::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use arinsal_difftest::{CallOptions, CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use similar_asserts::assert_eq;

fn otp_include() -> PathBuf {
    let root = std::env::var_os("ARINSAL_OTP_ROOT")
        .map(PathBuf::from)
        .or_else(|| {
            let output = Command::new("erl")
                .args([
                    "-noshell",
                    "-eval",
                    "io:format(\"~s\",[code:root_dir()]),halt().",
                ])
                .output_polled()
                .ok()?;
            output
                .status
                .success()
                .then(|| String::from_utf8(output.stdout).ok())
                .flatten()
                .map(PathBuf::from)
        })
        .expect("OTP root: set ARINSAL_OTP_ROOT or put erl on PATH");
    root.join("usr/include")
}

pub(crate) fn work_dir(name: &str) -> arinsal_difftest::ScratchDir {
    arinsal_difftest::ScratchDir::new(&format!("arinsal-nifdyn-{name}"))
}

pub(crate) fn compile_so(dir: &Path, name: &str, source: &str) -> PathBuf {
    let source_path = dir.join(format!("{name}.c"));
    let object = dir.join(name);
    std::fs::write(&source_path, source).unwrap();
    let status = Command::new("cc")
        .args([
            "-shared",
            "-fPIC",
            #[cfg(target_os = "macos")]
            "-undefined",
            #[cfg(target_os = "macos")]
            "dynamic_lookup",
            "-I",
        ])
        .arg(otp_include())
        .arg(&source_path)
        .arg("-o")
        .arg(object.with_extension("so"))
        .status_polled()
        .expect("cc");
    assert!(status.success(), "compile {name}.so");
    object
}

fn compile_beam(erl: &RefErl, dir: &Path, module: &str, source: &str) {
    let bytes = erl
        .compile_named(module, source, &[])
        .unwrap_or_else(|error| panic!("compile {module}: {error}"));
    std::fs::write(dir.join(format!("{module}.beam")), &bytes).unwrap();
    erl.load(module, &bytes).unwrap();
}

#[test]
fn nif_ddll_open_and_symbol_diagnostics_match_erts() {
    let erl = RefErl::start().expect("start OTP reference node");
    let dir = work_dir("ddll-diagnostics");
    let helper = compile_so(
        &dir,
        "nif_ddll_helper",
        r#"
        #include <erl_nif.h>

        static int initialized;

        ErlNifEntry *_nif_init(void) {
            initialized++;
            return NULL;
        }

        int nif_ddll_initialized(void) {
            return initialized;
        }
        "#,
    );
    let module = "nif_ddll_probe";
    let library = compile_so(
        &dir,
        module,
        r#"
        #include <dlfcn.h>
        #include <erl_nif.h>

        struct diagnostic {
            ErlNifEnv *env;
            ERL_NIF_TERM text;
            int calls;
        };

        static void report(void *arg, const char *text) {
            struct diagnostic *diag = arg;
            diag->calls++;
            diag->text = enif_make_string(diag->env, text, ERL_NIF_LATIN1);
        }

        static ERL_NIF_TERM probe(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
            (void)argc;
            char base[4096], suffixed[4096];
            if (!enif_get_string(env, argv[0], base, sizeof(base), ERL_NIF_LATIN1) ||
                !enif_get_string(env, argv[1], suffixed, sizeof(suffixed), ERL_NIF_LATIN1))
                return enif_make_badarg(env);

            struct diagnostic success = {env, enif_make_list(env, 0), 0};
            struct diagnostic open_error = success, symbol_error = success;
            void *handle = enif_dlopen(base, report, &success);
            if (!handle) return enif_make_badarg(env);

            int (*initialized)(void) = enif_dlsym(handle, "nif_ddll_initialized", report, &success);
            int init_calls = initialized ? initialized() : 0;
            /* dyld includes the process-local handle in this diagnostic. */
            dlerror();
            dlsym(handle, "nif_ddll_missing_symbol");
            ERL_NIF_TERM native_error = enif_make_string(env, dlerror(), ERL_NIF_LATIN1);
            void *missing = enif_dlsym(handle, "nif_ddll_missing_symbol", report, &symbol_error);
            dlclose(handle);

            void *bad_path = enif_dlopen(suffixed, report, &open_error);
            if (bad_path) dlclose(bad_path);

            return enif_make_tuple7(env, enif_make_int(env, init_calls),
                enif_make_int(env, success.calls),
                enif_make_int(env, bad_path == NULL ? open_error.calls : -1), open_error.text,
                enif_make_int(env, missing == NULL ? symbol_error.calls : -1), symbol_error.text,
                native_error);
        }

        static ErlNifFunc funcs[] = {{"probe", 2, probe, 0}};
        ERL_NIF_INIT(nif_ddll_probe, funcs, NULL, NULL, NULL, NULL)
        "#,
    );
    let source = format!(
        r#"
        -module(nif_ddll_probe).
        -export([run/0]).
        run() ->
            ok = erlang:load_nif("{library}", 0),
            {{1, 0, 1, [_|_] = Open, 1, [_|_] = Symbol, Symbol}} =
                probe("{helper}", "{helper}.so"),
            Open.
        probe(_, _) -> erlang:nif_error(nif_not_loaded).
        "#,
        library = library.display(),
        helper = helper.display(),
    );
    compile_beam(&erl, &dir, module, &source);
    let expected = reference(&erl, module);
    assert_eq!(scheduled_cli(&dir, module), expected);
}

#[test]
fn binary_alloc_byte_sizes_match_erts() {
    let flags = ["+S", "1:1", "+MBsbct", "4", "+MBrsbcmt", "0"];
    let erl = RefErl::start_with_erl_args(&flags).expect("start OTP reference node");
    let dir = work_dir("binary-alloc-byte-sizes");
    let module = "binary_alloc_byte_sizes";
    compile_so(
        &dir,
        module,
        r#"
        #include <erl_nif.h>
        #include <string.h>

        static ERL_NIF_TERM driver_binary(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
            unsigned initial, size;
            ErlNifBinary bin;
            if (!enif_get_uint(env, argv[0], &initial) || !enif_get_uint(env, argv[1], &size) ||
                initial == 0 || initial > size || !enif_alloc_binary(initial, &bin)) {
                return enif_make_badarg(env);
            }
            memset(bin.data, 1, initial);
            if (initial != size && !enif_realloc_binary(&bin, size)) {
                enif_release_binary(&bin);
                return enif_make_badarg(env);
            }
            memset(bin.data + initial, 1, size - initial);
            return enif_make_binary(env, &bin);
        }

        static ErlNifFunc funcs[] = {{"driver_binary", 2, driver_binary, 0}};
        ERL_NIF_INIT(binary_alloc_byte_sizes, funcs, NULL, NULL, NULL, NULL)
        "#,
    );
    let source = r#"
        -module(binary_alloc_byte_sizes).
        -export([run/0]).

        run() ->
            ok = erlang:load_nif("LIBRARY", 0),
            {CopyBelow, B} = sample(fun() -> binary:copy(<<1>>, 4063) end),
            {CopyAt, C} = sample(fun() -> binary:copy(<<1>>, 4064) end),
            {DrvBelow, D} = sample(fun() -> driver_binary(4056, 4056) end),
            {DrvAt, E} = sample(fun() -> driver_binary(4057, 4057) end),
            {DrvGrowBelow, F} = sample(fun() -> driver_binary(64, 4056) end),
            {DrvGrowAt, G} = sample(fun() -> driver_binary(64, 4057) end),
            W = append(<<>>, B),
            BeforePin = carriers(),
            1 = first(W),
            AfterPin = carriers(),
            {CopyBelow, CopyAt, DrvBelow, DrvAt, DrvGrowBelow, DrvGrowAt,
             delta(BeforePin, AfterPin),
             [{byte_size(Bin), binary:first(Bin), binary:last(Bin)} || Bin <- [B,C,D,E,F,G,W]]}.

        driver_binary(_, _) -> erlang:nif_error(nif_not_loaded).
        append(Acc, Data) -> <<Acc/binary, Data/binary>>.
        first(<<First, _/binary>>) -> First.

        sample(Make) ->
            Before = carriers(),
            Bin = Make(),
            {delta(Before, carriers()), Bin}.

        delta({M0, S0}, {M1, S1}) -> {M1 - M0, S1 - S0}.

        carriers() ->
            {instance, 1, Info} = lists:keyfind(1, 2, erlang:system_info({allocator, binary_alloc})),
            {mbcs, MBC} = lists:keyfind(mbcs, 1, Info),
            {blocks, Blocks} = lists:keyfind(blocks, 1, MBC),
            {binary_alloc, Stats} = lists:keyfind(binary_alloc, 1, Blocks),
            {count, M, _, _} = lists:keyfind(count, 1, Stats),
            {sbcs, SBC} = lists:keyfind(sbcs, 1, Info),
            {carriers, S, _, _} = lists:keyfind(carriers, 1, SBC),
            {M, S}.
    "#
    .replace("LIBRARY", &dir.join(module).display().to_string());
    compile_beam(&erl, &dir, module, &source);
    let expected = reference(&erl, module);
    let actual = crate::common::peer_eval_dir(&flags, &dir, &format!("{module}:run()"));
    assert_eq!(actual, expected);
}

/// Hang detector for the `timeout`-wrapped CLI children, not a speed limit. The arm gate runs
/// the debug binary under qemu-user: measured there, Arinsal boot takes 6-25 s, the 300 purge
/// cycles of `raise_stacktrace_block_tail_is_walkable_by_purge_scan` ~260 s and
/// `nifdyn_tracer_reload` ~85 s, all with results identical to erl (natively: under 10 s).
/// Below the gate profile's 600 s kill, so a real hang still reports the child's output.
const CHILD_HANG_LIMIT_SECS: &str = "540";

/// The tracer and NIF callbacks are node-global: each case runs in a node of its own.
fn scheduled(dir: &Path, module: &str) -> OwnedTerm {
    crate::common::peer_eval_dir(&[], dir, &format!("{module}:run()"))
}

fn scheduled_cli(dir: &Path, module: &str) -> OwnedTerm {
    let output = dir.join(format!("{module}.etf"));
    let arinsal = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/arinsal");
    let eval = format!(
        "ok=file:write_file(\"{}\",term_to_binary({module}:run())), halt().",
        output.display()
    );
    let result = arinsal_difftest::child::timeout()
        .arg(CHILD_HANG_LIMIT_SECS)
        .arg(arinsal)
        .args(["-noshell", "-pa"])
        .arg(dir)
        .args(["-eval", &eval])
        .output_polled()
        .expect("timeout arinsal");
    assert!(
        result.status.success(),
        "{module}:run/0 on Arinsal CLI failed: {}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    arinsal_etf::decode(&std::fs::read(&output).expect("Arinsal ETF output")).unwrap()
}

/// The reference `erl` is the cross-built aarch64 OTP under qemu-user on the arm gate, where the
/// 100 load/purge cycles of `nifdyn_tracer_reload` exceed the 5 s default call timeout (hang
/// detector of the difftest server, not a speed limit; natively under 1 s).
fn reference(erl: &RefErl, module: &str) -> OwnedTerm {
    let options = CallOptions {
        timeout_ms: Some(120_000),
        ..CallOptions::default()
    };
    match erl.call_opts(module, "run", &[], &options).result {
        CallResult::Ok(term) => term,
        other => panic!("{module}:run/0 on erl: {other:?}"),
    }
}

fn charlist_string(term: &OwnedTerm) -> Option<String> {
    let OwnedTerm::List { elems, tail } = term else {
        return None;
    };
    if !matches!(tail.as_ref(), OwnedTerm::Nil) {
        return None;
    }
    let mut text = String::new();
    for elem in elems {
        let OwnedTerm::Int(value) = elem else {
            return None;
        };
        text.push(char::from_u32(u32::try_from(*value).ok()?)?);
    }
    Some(text)
}

fn normalize_message(text: &str) -> String {
    let mut text = text.to_owned();
    if let Some(start) = text.find("dlsym(0x")
        && let Some(relative) = text[start..].find(',')
    {
        text.replace_range(start..start + relative, "dlsym(HANDLE");
    }
    if let Some(open) = text.find("dlopen(")
        && let Some(relative) = text[open..].find("):")
    {
        text.truncate(open + relative + "):".len());
    }
    text
}

fn normalize(term: &OwnedTerm) -> OwnedTerm {
    match term {
        OwnedTerm::List { elems, tail } => {
            let list = OwnedTerm::List {
                elems: elems.clone(),
                tail: tail.clone(),
            };
            if let Some(text) = charlist_string(&list)
                && (text.contains("dlopen(") || text.contains("dlsym("))
            {
                return OwnedTerm::charlist(&normalize_message(&text));
            }
            OwnedTerm::List {
                elems: elems.iter().map(normalize).collect(),
                tail: Box::new(normalize(tail)),
            }
        }
        OwnedTerm::Tuple(items) => OwnedTerm::Tuple(items.iter().map(normalize).collect()),
        other => other.clone(),
    }
}

fn assert_same(dir: &Path, erl: &RefErl, module: &str) {
    let expected = normalize(&reference(erl, module));
    let actual = normalize(&scheduled(dir, module));
    similar_asserts::assert_eq!(actual, expected, "{module}:run/0");
}

fn assert_crypto_same(erl: &RefErl, name: &str, body: &str) {
    let dir = work_dir(name);
    let source = format!(
        "-module({name}).\n-export([run/0]).\nrun() ->\n    {{module, crypto}} = code:ensure_loaded(crypto),\n    {body}.\n"
    );
    compile_beam(erl, &dir, name, &source);
    similar_asserts::assert_eq!(
        scheduled_cli(&dir, name),
        reference(erl, name),
        "{name}:run/0"
    );
    drop(std::fs::remove_dir_all(&dir));
}

fn tracer_module_case(mode: &str, test_name: &str) {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping module tracer differential test");
        return;
    };
    let dir = work_dir(test_name);
    let module = test_name.to_owned();
    let library = compile_so(
        &dir,
        &module,
        &format!(
            r#"
            #include "erl_nif.h"
            static ERL_NIF_TERM enabled(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {{
                const ERL_NIF_TERM *state;
                int arity;
                (void)argc;
                if (enif_is_identical(argv[0], enif_make_atom(env, "trace_status")))
                    return enif_make_atom(env, "trace");
                if (!enif_is_identical(argv[0], enif_make_atom(env, "send")) &&
                    !enif_is_identical(argv[0], enif_make_atom(env, "seq_trace")))
                    return enif_make_atom(env, "discard");
                if (enif_get_tuple(env, argv[1], &arity, &state) && arity == 2 &&
                    enif_is_identical(state[1], enif_make_atom(env, "{mode}")))
                    return enif_make_atom(env, "{mode}");
                return enif_make_atom(env, "trace");
            }}
            static ERL_NIF_TERM trace(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {{
                const ERL_NIF_TERM *state;
                ERL_NIF_TERM message;
                ErlNifPid pid;
                int arity;
                (void)argc;
                if (enif_get_tuple(env, argv[1], &arity, &state) && arity == 2 &&
                    enif_get_local_pid(env, state[0], &pid)) {{
                    message = enif_make_tuple4(env, enif_make_atom(env, "module_trace"),
                                               argv[2], argv[0], argv[3]);
                    enif_send(env, &pid, NULL, message);
                }}
                return enif_make_atom(env, "ok");
            }}
            static ErlNifFunc funcs[] = {{
                {{"enabled", 3, enabled, 0}}, {{"trace", 5, trace, 0}}
            }};
            ERL_NIF_INIT({module}, funcs, NULL, NULL, NULL, NULL)
            "#
        ),
    );
    let source = if test_name.contains("seq_trace") {
        format!(
            r#"
            -module({test_name}).
            -export([run/0, enabled/3, trace/5]).
            -nifs([enabled/3, trace/5]).
            enabled(_, _, _) -> erlang:nif_error(undef).
            trace(_, _, _, _, _) -> erlang:nif_error(undef).
            run() ->
                ok = erlang:load_nif("{}", []),
                Parent = self(),
                false = seq_trace:set_system_tracer({{{module}, {{Parent, {mode}}}}}),
                seq_trace:set_token(label, label),
                seq_trace:set_token(send, true),
                Child = spawn(fun() -> receive go -> Parent ! payload end end),
                Child ! go,
                Seen = receive
                    {{module_trace, Child, seq_trace, {{send, _, _, _, payload}}}} -> true
                after 1000 -> false
                end,
                seq_trace:set_system_tracer(false),
                {{Seen, is_pid(Child)}}.
            "#,
            library.display()
        )
    } else {
        format!(
            r#"
        -module({test_name}).
        -export([run/0, enabled/3, trace/5]).
        -nifs([enabled/3, trace/5]).
        enabled(_, _, _) -> erlang:nif_error(undef).
        trace(_, _, _, _, _) -> erlang:nif_error(undef).
        run() ->
            ok = erlang:load_nif("{}", []),
            Parent = self(),
            Session = trace:session_create(module_tracer, {{{module}, {{Parent, {mode}}}}}, []),
            Child = spawn(fun() -> receive go -> Parent ! payload end end),
            1 = trace:process(Session, Child, true, [send]),
            Child ! go,
            Seen = receive
                {{module_trace, Child, send, payload}} -> true
            after 1000 -> false
            end,
            trace:session_destroy(Session),
            {{Seen, is_pid(Child)}}.
        "#,
            library.display()
        )
    };
    compile_beam(&erl, &dir, test_name, &source);
    let expected = reference(&erl, test_name);
    let actual = scheduled(&dir, test_name);
    similar_asserts::assert_eq!(actual, expected, "{test_name}:run/0");
    drop(std::fs::remove_dir_all(&dir));
}

#[test]
fn tracer_mod_nif_trace_matches_erts() {
    tracer_module_case("trace", "nifdyn_tracer_mod_trace");
}

// erl_nif.c:998-1012: trace_send may call C code on the real sender while the sending
// NIF still has an environment and, on a dirty scheduler, a shadow heap.
#[test]
fn nif_tracer_reentry_keeps_sender_and_shadow_terms() {
    let erl = RefErl::start().expect("OTP 29.1.1 reference");
    let dir = work_dir("nif_tracer_reentry");
    let module = "nifdyn_tracer_reentry";
    let library = compile_so(
        &dir,
        module,
        r#"
        #include "erl_nif.h"
        static ERL_NIF_TERM send(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {
            ErlNifPid to;
            ERL_NIF_TERM payload = enif_make_list(env, 0);
            (void)argc;
            if (!enif_get_local_pid(env, argv[0], &to)) return enif_make_badarg(env);
            for (int i = 4095; i >= 0; --i) {
                payload = enif_make_list_cell(env, enif_make_int(env, i), payload);
            }
            if (!enif_send(env, &to, NULL, payload)) return enif_make_badarg(env);
            return enif_make_tuple2(env, enif_make_atom(env, "done"), payload);
        }
        static ERL_NIF_TERM enabled(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {
            ErlNifPid self;
            (void)argc;
            (void)argv;
            return enif_make_atom(env, enif_self(env, &self) ? "discard" : "trace");
        }
        static ERL_NIF_TERM trace(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {
            ErlNifPid to, self;
            ERL_NIF_TERM message;
            ERL_NIF_TERM result = enif_make_atom(env, "missing_match_result");
            int is_sender = enif_self(env, &self)
                && enif_is_identical(enif_make_pid(env, &self), argv[2]);
            (void)argc;
            if (!enif_get_local_pid(env, argv[1], &to)) return enif_make_badarg(env);
            (void)enif_get_map_value(env, argv[4], enif_make_atom(env, "match_spec_result"),
                &result);
            message = enif_make_tuple5(env, enif_make_atom(env, "observed"), argv[2],
                enif_make_atom(env, is_sender ? "true" : "false"), argv[3], result);
            if (!enif_send(env, &to, NULL, message)) return enif_make_badarg(env);
            return enif_make_atom(env, "ok");
        }
        static ErlNifFunc funcs[] = {
            {"normal_send", 1, send, 0},
            {"dirty_send", 1, send, ERL_NIF_DIRTY_JOB_CPU_BOUND},
            {"enabled", 3, enabled, 0},
            {"trace", 5, trace, 0}
        };
        ERL_NIF_INIT(nifdyn_tracer_reentry, funcs, NULL, NULL, NULL, NULL)
        "#,
    );
    let source = format!(
        r#"
        -module({module}).
        -export([run/0, normal_send/1, dirty_send/1, enabled/3, trace/5]).
        normal_send(_) -> erlang:nif_error(undef).
        dirty_send(_) -> erlang:nif_error(undef).
        enabled(_, _, _) -> erlang:nif_error(undef).
        trace(_, _, _, _, _) -> erlang:nif_error(undef).
        run() ->
            ok = erlang:load_nif("{}", []),
            [run_send(F) || F <- [fun erl_send/1, fun normal_send/1, fun dirty_send/1]].
        erl_send(To) ->
            Payload = lists:seq(0, 4095),
            To ! Payload,
            {{done, Payload}}.
        run_send(Send) ->
            Parent = self(),
            Session = trace:session_create(nif_reentry, {{{module}, Parent}}, []),
            1 = trace:send(Session, [{{[Parent, ['_' | '_']], [], [{{message, matched}}]}}], []),
            Child = spawn(fun() -> receive go -> Parent ! Send(Parent) end end),
            1 = trace:process(Session, Child, true, [send]),
            Child ! go,
            Payload = lists:seq(0, 4095),
            Traced = receive {{observed, Child, IsSender, Payload, Result}} -> {{IsSender, Result}}
                     after 3000 -> missing_trace end,
            Sent = receive Payload -> true after 3000 -> false end,
            Returned = receive {{done, Payload}} -> true after 3000 -> false end,
            Barrier = trace:delivered(Session, Child),
            receive {{trace_delivered, Child, Barrier}} -> ok after 3000 -> error(missing_barrier) end,
            Rejected = receive {{observed, Child, _, _, _}} -> false after 0 -> true end,
            trace:session_destroy(Session),
            {{Traced, Sent, Returned, Rejected}}.
        "#,
        library.display(),
    );
    compile_beam(&erl, &dir, module, &source);
    let expected = reference(&erl, module);
    similar_asserts::assert_eq!(scheduled_cli(&dir, module), expected);
}

#[test]
fn tracer_mod_nif_discard_matches_erts() {
    tracer_module_case("discard", "nifdyn_tracer_mod_discard");
}

#[test]
fn tracer_mod_sequential_tracer_matches_erts() {
    tracer_module_case("trace", "nifdyn_tracer_mod_seq_trace");
}

/// Run `module:run/0` through the CLI with extra environment variables (e.g. the interpreter).
/// Dirty flags of function `index` of a wide library: normal, dirty CPU, dirty I/O in turn.
fn wide_flags(index: usize) -> &'static str {
    match index % 3 {
        0 => "0",
        1 => "ERL_NIF_DIRTY_JOB_CPU_BOUND",
        _ => "ERL_NIF_DIRTY_JOB_IO_BOUND",
    }
}

/// A NIF library for `module` with `count` functions `f<N>/0`, each returning
/// `{Tag, N, enif_thread_type()}` and with the dirty flags `flags(N)`, and `extra` C code and
/// `ErlNifFunc` entries after them.
fn wide_nif_source(
    module: &str,
    count: usize,
    tag: i32,
    flags: fn(usize) -> &'static str,
    extra: (&str, &str),
) -> String {
    let mut source = String::from("#include \"erl_nif.h\"\n");
    for index in 0..count {
        source.push_str(&format!(
            "static ERL_NIF_TERM f{index}(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {{ (void)argc; (void)argv; return enif_make_tuple3(env, enif_make_int(env, {tag}), enif_make_int(env, {index}), enif_make_int(env, enif_thread_type())); }}\n"
        ));
    }
    source.push_str(extra.0);
    source.push_str("static ErlNifFunc funcs[] = {");
    for index in 0..count {
        source.push_str(&format!("{{\"f{index}\", 0, f{index}, {}}},", flags(index)));
    }
    source.push_str(extra.1);
    source.push_str(&format!(
        "}};\nERL_NIF_INIT({module}, funcs, NULL, NULL, NULL, NULL)\n"
    ));
    source
}

/// An Erlang module whose `f<N>/0` (and `extra_nifs`) are NIFs of `library`, with `load/0`
/// calling `erlang:load_nif/2` and `local/0` calling every `f<N>/0` locally. `extra` holds
/// attributes and functions to add.
fn wide_module_source(
    module: &str,
    count: usize,
    library: &Path,
    extra_nifs: &[&str],
    (attributes, body): (&str, &str),
) -> String {
    let mut nifs = (0..count)
        .map(|index| format!("f{index}/0"))
        .collect::<Vec<_>>();
    nifs.extend(extra_nifs.iter().map(|nif| (*nif).to_owned()));
    let nifs = nifs.join(", ");
    let stubs = (0..count)
        .map(|index| format!("f{index}() -> erlang:nif_error(undef).\n"))
        .collect::<String>();
    // Calls in chunks: one list expression of more than 1024 calls exceeds the X registers.
    let chunks = (0..count).collect::<Vec<_>>();
    let chunks = chunks.chunks(200).collect::<Vec<_>>();
    let calls = (0..chunks.len())
        .map(|chunk| format!("local{chunk}()"))
        .collect::<Vec<_>>()
        .join(", ");
    let calls = format!("lists:append([{calls}])");
    let stubs = chunks
        .iter()
        .enumerate()
        .map(|(chunk, indexes)| {
            let calls = indexes
                .iter()
                .map(|index| format!("f{index}()"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("local{chunk}() -> [{calls}].\n")
        })
        .chain(std::iter::once(stubs))
        .collect::<String>();
    format!(
        "-module({module}).\n-export([load/0, local/0, {nifs}]).\n-nifs([{nifs}]).\n{attributes}\
         load() -> erlang:load_nif(\"{}\", []).\nlocal() -> {calls}.\n{stubs}{body}",
        library.display()
    )
}

/// Compile a wide library and its module into `dir`.
fn wide_module(erl: &RefErl, dir: &Path, module: &str, count: usize, tag: i32) {
    let library = compile_so(
        dir,
        module,
        &wide_nif_source(module, count, tag, wide_flags, ("", "")),
    );
    compile_beam(
        erl,
        dir,
        module,
        &wide_module_source(module, count, &library, &[], ("", "")),
    );
}

/// Compare `module:run/0` on erl with Arinsal on a booted node.
fn assert_same_as_erl(dir: &Path, erl: &RefErl, module: &str) {
    let expected = normalize(&reference(erl, module));
    similar_asserts::assert_eq!(
        normalize(&scheduled_cli(dir, module)),
        expected,
        "{module}:run/0"
    );
}

/// Erlang code returning `{Loaded, Local, Remote}` for the wide module `module`.
fn wide_calls(module: &str, count: usize) -> String {
    format!(
        "{{{module}:load(), {module}:local(), \
         [{module}:F() || F <- [list_to_atom(\"f\" ++ integer_to_list(I)) || I <- lists:seq(0, {count} - 1)]]}}"
    )
}

#[test]
fn library_with_more_nifs_than_the_old_table_matches_erts() {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping dynamic NIF differential test");
        return;
    };
    const COUNT: usize = 300;
    let dir = work_dir("wide");
    let mut c_source = String::from("#include \"erl_nif.h\"\n");
    for index in 0..COUNT {
        c_source.push_str(&format!(
            "static ERL_NIF_TERM f{index}(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {{ (void)argc; (void)argv; return enif_make_int(env, {index}); }}\n"
        ));
    }
    c_source.push_str("static ErlNifFunc funcs[] = {");
    for index in 0..COUNT {
        c_source.push_str(&format!("{{\"f{index}\", 0, f{index}, 0}},"));
    }
    c_source.push_str("};\nERL_NIF_INIT(nifdyn_wide, funcs, NULL, NULL, NULL, NULL)\n");
    let library = compile_so(&dir, "nifdyn_wide", &c_source);
    let names = (0..COUNT)
        .map(|index| format!("f{index}/0"))
        .collect::<Vec<_>>()
        .join(", ");
    let stubs = (0..COUNT)
        .map(|index| format!("f{index}() -> erlang:nif_error(undef).\n"))
        .collect::<String>();
    let calls = (0..COUNT)
        .map(|index| format!("f{index}()"))
        .collect::<Vec<_>>()
        .join(", ");
    let module_src = format!(
        "-module(nifdyn_wide).\n-export([run/0, {names}]).\n-nifs([{names}]).\nrun() ->\n    Loaded = erlang:load_nif(\"{}\", []),\n    Values = [{calls}],\n    {{Loaded, length(Values), lists:sum(Values), hd(Values), lists:last(Values)}}.\n{stubs}",
        library.display()
    );
    compile_beam(&erl, &dir, "nifdyn_wide", &module_src);
    assert_same_as_erl(&dir, &erl, "nifdyn_wide");
    drop(std::fs::remove_dir_all(&dir));
}

// Port of erts/emulator/beam/erl_nif.c:4840-4942 (erts_load_nif allocates one ErtsNifBeamStub
// per function of the library), OTP-29.1.1: there is no limit on the functions of a library.
#[test]
fn library_with_more_nifs_than_the_stopgap_table_matches_erts() {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping dynamic NIF differential test");
        return;
    };
    const COUNT: usize = 1100;
    let dir = work_dir("wider");
    wide_module(&erl, &dir, "nifdyn_wider", COUNT, 7);
    let runner = format!(
        "-module(nifdyn_wider_run).\n-export([run/0]).\nrun() -> {}.\n",
        wide_calls("nifdyn_wider", COUNT)
    );
    compile_beam(&erl, &dir, "nifdyn_wider_run", &runner);
    assert_same_as_erl(&dir, &erl, "nifdyn_wider_run");
    drop(std::fs::remove_dir_all(&dir));
}

// Port of erts/emulator/beam/erl_nif.c:93-124 and 4825-4842 (each library is its own
// erl_module_nif with its own stubs), OTP-29.1.1.
#[test]
fn several_nif_libraries_loaded_at_once_match_erts() {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping dynamic NIF differential test");
        return;
    };
    const COUNT: usize = 250;
    let dir = work_dir("multi");
    let modules = [
        "nifdyn_multi_a",
        "nifdyn_multi_b",
        "nifdyn_multi_c",
        "nifdyn_multi_d",
    ];
    for (tag, module) in modules.iter().enumerate() {
        wide_module(&erl, &dir, module, COUNT, tag as i32);
    }
    let runner = format!(
        r#"
        -module(nifdyn_multi_run).
        -export([run/0]).
        run() ->
            Mods = [{mods}],
            Loaded = [M:load() || M <- Mods],
            Interleaved = [M:F() || F <- [f0, f1, f2, f124, f248, f249], M <- Mods],
            Local = [lists:usort([element(1, T) || T <- M:local()]) || M <- Mods],
            Counts = [length(M:local()) || M <- Mods],
            Nifs = [length(M:module_info(nifs)) || M <- Mods],
            {{Loaded, Interleaved, Local, Counts, Nifs}}.
        "#,
        mods = modules.join(", ")
    );
    compile_beam(&erl, &dir, "nifdyn_multi_run", &runner);
    assert_same_as_erl(&dir, &erl, "nifdyn_multi_run");
    drop(std::fs::remove_dir_all(&dir));
}

// Port of erts/emulator/beam/erl_nif.c:5334-5373 (erts_unload_nif releases the stubs when the
// module instance is purged) and 4774-4777 (a module instance takes one library), OTP-29.1.1.
#[test]
fn nif_module_purge_and_load_again_matches_erts() {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping dynamic NIF differential test");
        return;
    };
    const COUNT: usize = 300;
    let dir = work_dir("cycle");
    let library = compile_so(
        &dir,
        "nifdyn_cycle",
        // Normal NIFs only: purging after dirty calls trips a separate shadow-heap bug.
        &wide_nif_source("nifdyn_cycle", COUNT, 3, |_| "0", ("", "")),
    );
    let on_load = (
        "-on_load(init/0).\n",
        "init() -> persistent_term:put(nifdyn_cycle, load()), ok.\n",
    );
    compile_beam(
        &erl,
        &dir,
        "nifdyn_cycle",
        &wide_module_source("nifdyn_cycle", COUNT, &library, &[], on_load),
    );
    let runner = format!(
        r#"
        -module(nifdyn_cycle_run).
        -export([run/0]).
        run() ->
            Dir = "{}",
            true = code:add_patha(Dir),
            Cycles = [cycle() || _ <- lists:seq(1, 12)],
            Explicit = nifdyn_cycle:load(),
            purge(),
            {{lists:usort(Cycles), Explicit}}.
        cycle() ->
            purge(),
            {{module, nifdyn_cycle}} = code:load_file(nifdyn_cycle),
            Loaded = persistent_term:get(nifdyn_cycle),
            Local = nifdyn_cycle:local(),
            Remote = [nifdyn_cycle:f0(), nifdyn_cycle:f150(), nifdyn_cycle:f299()],
            {{Loaded, length(Local), lists:last(Local), Remote,
              length(nifdyn_cycle:module_info(nifs))}}.
        purge() ->
            code:purge(nifdyn_cycle),
            code:delete(nifdyn_cycle),
            code:purge(nifdyn_cycle).
        "#,
        dir.display()
    );
    compile_beam(&erl, &dir, "nifdyn_cycle_run", &runner);
    // The reference node loaded nifdyn_cycle while compiling; start from no loaded code.
    let _ = erl.call("code", "purge", &[OwnedTerm::Atom("nifdyn_cycle".into())]);
    let _ = erl.call("code", "delete", &[OwnedTerm::Atom("nifdyn_cycle".into())]);
    let _ = erl.call("code", "purge", &[OwnedTerm::Atom("nifdyn_cycle".into())]);
    assert_same_as_erl(&dir, &erl, "nifdyn_cycle_run");
    drop(std::fs::remove_dir_all(&dir));
}

/// A library for `nifdyn_upg` whose `who/0` returns `name` and `get/0` the integer its
/// private data points to (0 without private data).
fn upgrade_nif_source(name: &str, load: &str, upgrade: &str) -> String {
    format!(
        r#"
        #include "erl_nif.h"
        static int one = 1, two = 2, seventy = 70, ninety = 90;
        static int in_caller(ErlNifEnv* env, ERL_NIF_TERM info) {{
            ErlNifPid caller;
            return enif_self(env, &caller)
                && enif_is_identical(enif_make_pid(env, &caller), info)
                && enif_is_current_process_alive(env);
        }}
        static ERL_NIF_TERM who(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {{
            (void)argc; (void)argv;
            return enif_make_atom(env, "{name}");
        }}
        static ERL_NIF_TERM get(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {{
            int *value = enif_priv_data(env);
            (void)argc; (void)argv;
            return enif_make_int(env, value ? *value : 0);
        }}
        static int load(ErlNifEnv* env, void** priv, ERL_NIF_TERM info) {{
            if (!in_caller(env, info))
                return 71;
            (void)one; (void)two; (void)seventy; (void)ninety;
            {load}
        }}
        static int upgrade(ErlNifEnv* env, void** priv, void** old_priv, ERL_NIF_TERM info) {{
            if (!in_caller(env, info))
                return 72;
            (void)priv; (void)old_priv;
            {upgrade}
        }}
        static ErlNifFunc funcs[] = {{ {{"who", 0, who, 0}}, {{"get", 0, get, 0}} }};
        ERL_NIF_INIT(nifdyn_upg, funcs, load, NULL, {upgrade_ptr}, NULL)
        "#,
        upgrade_ptr = if upgrade.is_empty() {
            "NULL"
        } else {
            "upgrade"
        },
        upgrade = if upgrade.is_empty() {
            "return 0;"
        } else {
            upgrade
        },
    )
}

// Port of erts/emulator/beam/erl_nif.c (erts_pre_nif in erts_load_nif), OTP-29.1.1.
#[test]
fn nif_load_callback_uses_caller_process() {
    let erl = RefErl::start().expect("the reference Erlang runtime");
    let dir = work_dir("load_env");
    let library = compile_so(
        &dir,
        "nif_load_env",
        r#"
        #include "erl_nif.h"
        static int marker;
        static int load(ErlNifEnv* env, void** priv, ERL_NIF_TERM info) {
            ErlNifPid caller;
            int has_self = enif_self(env, &caller) != NULL;
            int alive = enif_is_current_process_alive(env);
            if (!has_self || !enif_is_identical(enif_make_pid(env, &caller), info))
                return 1;
            *priv = &marker;
            if (enif_priv_data(env) != *priv)
                return 2;
            ERL_NIF_TERM result = enif_make_tuple4(
                env, enif_make_atom(env, "has_self"), enif_make_int(env, has_self),
                enif_make_atom(env, "is_alive"), enif_make_int(env, alive));
            return enif_send(env, &caller, NULL, result) ? 0 : 3;
        }
        static ERL_NIF_TERM priv_data_matches(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {
            (void)argc; (void)argv;
            return enif_make_int(env, enif_priv_data(env) == &marker);
        }
        static ErlNifFunc funcs[] = {{"priv_data_matches", 0, priv_data_matches, 0}};
        ERL_NIF_INIT(nif_load_env, funcs, load, NULL, NULL, NULL)
        "#,
    );
    compile_beam(
        &erl,
        &dir,
        "nif_load_env",
        &format!(
            r#"
            -module(nif_load_env).
            -export([run/0, priv_data_matches/0]).
            -nifs([priv_data_matches/0]).
            run() ->
                ok = erlang:load_nif("{}", self()),
                1 = priv_data_matches(),
                receive Result -> Result after 0 -> no_message end.
            priv_data_matches() -> erlang:nif_error(undef).
            "#,
            library.display(),
        ),
    );
    let expected = reference(&erl, "nif_load_env");
    similar_asserts::assert_eq!(
        expected,
        OwnedTerm::Tuple(vec![
            OwnedTerm::atom("has_self"),
            OwnedTerm::Int(1),
            OwnedTerm::atom("is_alive"),
            OwnedTerm::Int(1),
        ]),
    );
    similar_asserts::assert_eq!(scheduled(&dir, "nif_load_env"), expected);
}

// Port of erts/emulator/beam/erl_nif.c:4758-4772 (`prev_mi`) and 4956-4987 (the upgrade or
// load callback), OTP-29.1.1: a library loaded while the previous code of the module has one is
// upgraded from it; the upgrade may replace the old library's private data, a veto restores it.
#[test]
fn nif_module_upgrade_matches_erts() {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping NIF upgrade differential test");
        return;
    };
    let dir = work_dir("upgrade");
    let versions = [
        ("v1", "*priv = &one; return 0;", ""),
        (
            "v2",
            "*priv = &two; return 0;",
            "*priv = &two; *old_priv = &seventy; return 0;",
        ),
        ("v3", "*priv = &two; return 0;", ""),
        ("v4", "return 0;", "*old_priv = &ninety; return 7;"),
    ];
    let mut binaries = Vec::new();
    for (name, load, upgrade) in versions {
        let library = compile_so(
            &dir,
            &format!("nifdyn_upg_{name}"),
            &upgrade_nif_source(name, load, upgrade),
        );
        let source = format!(
            r#"
            -module(nifdyn_upg).
            -on_load(init/0).
            -export([who/0, get/0, getter/0]).
            -nifs([who/0, get/0]).
            init() ->
                persistent_term:put({{nifdyn_upg, {name}}}, erlang:load_nif("{}", self())),
                ok.
            getter() -> fun() -> {{who(), get()}} end.
            who() -> erlang:nif_error(undef).
            get() -> erlang:nif_error(undef).
            "#,
            library.display()
        );
        let beam = erl
            .compile_named("nifdyn_upg", &source, &[])
            .unwrap_or_else(|error| panic!("compile nifdyn_upg {name}: {error}"));
        binaries.push(byte_binary(&beam));
    }
    let runner = format!(
        r#"
        -module(nifdyn_upg_run).
        -export([run/0]).
        run() ->
            purge(),
            A = step(fun() -> load(v1, {v1}), {{result(v1), now()}} end),
            %% v2 upgrades from v1, which keeps running with the data v2's upgrade gave it.
            B = step(fun() ->
                         Old = nifdyn_upg:getter(),
                         load(v2, {v2}),
                         {{result(v2), now(), Old()}}
                     end),
            %% v4 vetoes its upgrade from v2: v2 keeps its data.
            C = step(fun() ->
                         code:purge(nifdyn_upg),
                         Old = nifdyn_upg:getter(),
                         load(v4, {v4}),
                         {{result(v4), Old(), call(who), call(get)}}
                     end),
            %% v1 is loaded fresh (the current v4 code has no library), v3 cannot upgrade.
            D = step(fun() ->
                         code:purge(nifdyn_upg),
                         load(v1, {v1}),
                         First = {{result(v1), now()}},
                         code:purge(nifdyn_upg),
                         Old = nifdyn_upg:getter(),
                         load(v3, {v3}),
                         {{First, result(v3), Old(), call(who)}}
                     end),
            %% With no previous code v2 loads instead of upgrading.
            E = step(fun() -> purge(), load(v2, {v2}), {{result(v2), now()}} end),
            purge(),
            {{A, B, C, D, E}}.
        load(Name, Bin) ->
            {{module, nifdyn_upg}} =
                code:load_binary(nifdyn_upg, atom_to_list(Name) ++ ".beam", Bin).
        result(Name) -> persistent_term:get({{nifdyn_upg, Name}}).
        now() -> {{nifdyn_upg:who(), nifdyn_upg:get()}}.
        call(F) -> try nifdyn_upg:F() catch Class:Reason -> {{Class, Reason}} end.
        step(Fun) ->
            Parent = self(),
            {{Pid, Ref}} = spawn_monitor(fun() -> Parent ! {{self(), Fun()}} end),
            receive {{Pid, Result}} -> receive {{'DOWN', Ref, _, _, _}} -> Result end;
                    {{'DOWN', Ref, _, _, Reason}} -> {{died, Reason}}
            end.
        purge() ->
            code:purge(nifdyn_upg),
            code:delete(nifdyn_upg),
            code:purge(nifdyn_upg).
        "#,
        v1 = binaries[0],
        v2 = binaries[1],
        v3 = binaries[2],
        v4 = binaries[3],
    );
    compile_beam(&erl, &dir, "nifdyn_upg_run", &runner);
    assert_same_as_erl(&dir, &erl, "nifdyn_upg_run");
    drop(std::fs::remove_dir_all(&dir));
}

// Port of erts/emulator/beam/erl_nif.c:4903-4940 (call_nif[1] of a dirty NIF is
// static_schedule_dirty_{io,cpu}_nif, call_nif[3] the NIF) and 3540-3583 (enif_schedule_nif),
// OTP-29.1.1: dirty flags are part of each function's binding, however many the library has.
#[test]
fn dirty_nifs_of_a_wide_library_match_erts() {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping dirty NIF differential test");
        return;
    };
    const COUNT: usize = 300;
    let dir = work_dir("wide_dirty");
    let extra_c = r#"
        static ERL_NIF_TERM cont(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {
            (void)argc;
            return enif_make_tuple3(env, enif_make_atom(env, "cont"), argv[0],
                                    enif_make_int(env, enif_thread_type()));
        }
        static ERL_NIF_TERM resched(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {
            int flags = 0;
            enif_get_int(env, argv[0], &flags);
            return enif_schedule_nif(env, "cont", flags, cont, argc - 1, argv + 1);
        }
    "#;
    let library = compile_so(
        &dir,
        "nifdyn_wide_dirty",
        &wide_nif_source(
            "nifdyn_wide_dirty",
            COUNT,
            5,
            wide_flags,
            (
                extra_c,
                "{\"resched\", 2, resched, ERL_NIF_DIRTY_JOB_IO_BOUND},",
            ),
        ),
    );
    compile_beam(
        &erl,
        &dir,
        "nifdyn_wide_dirty",
        &wide_module_source(
            "nifdyn_wide_dirty",
            COUNT,
            &library,
            &["resched/2"],
            ("", "resched(_, _) -> erlang:nif_error(undef).\n"),
        ),
    );
    let runner = format!(
        r#"
        -module(nifdyn_wide_dirty_run).
        -export([run/0]).
        run() ->
            {{Loaded, Local, Remote}} = {calls},
            Types = lists:usort([{{N rem 3, Type}} || {{_, N, Type}} <- Local ++ Remote]),
            Resched = [nifdyn_wide_dirty:resched(Flags, {{payload, Flags}}) || Flags <- [0, 1, 2]],
            {{Loaded, Local, Types, Resched}}.
        "#,
        calls = wide_calls("nifdyn_wide_dirty", COUNT)
    );
    compile_beam(&erl, &dir, "nifdyn_wide_dirty_run", &runner);
    assert_same_as_erl(&dir, &erl, "nifdyn_wide_dirty_run");
    drop(std::fs::remove_dir_all(&dir));
}

#[test]
fn load_nif_from_module_loaded_off_the_code_path_matches_erts() {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping dynamic NIF differential test");
        return;
    };
    let dir = work_dir("offpath");
    let late = dir.join("late");
    std::fs::create_dir_all(&late).unwrap();
    let library = compile_so(
        &late,
        "nifdyn_offpath",
        r#"
        #include "erl_nif.h"
        static ERL_NIF_TERM add(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {
            int a, b;
            (void)argc;
            if (!enif_get_int(env, argv[0], &a) || !enif_get_int(env, argv[1], &b))
                return enif_make_badarg(env);
            return enif_make_int(env, a + b);
        }
        static ErlNifFunc funcs[] = {{"add", 2, add, 0}};
        ERL_NIF_INIT(nifdyn_offpath, funcs, NULL, NULL, NULL, NULL)
        "#,
    );
    let module_src = format!(
        "-module(nifdyn_offpath).\n-export([init/0, add/2]).\n-nifs([add/2]).\ninit() -> erlang:load_nif(\"{}\", []).\nadd(_, _) -> erlang:nif_error(undef).\n",
        library.display()
    );
    let beam = erl
        .compile_named("nifdyn_offpath", &module_src, &[])
        .unwrap_or_else(|error| panic!("compile nifdyn_offpath: {error}"));
    let beam_path = late.join("nifdyn_offpath.beam");
    std::fs::write(&beam_path, &beam).unwrap();
    let runner_src = format!(
        "-module(nifdyn_offpath_run).\n-export([run/0]).\nrun() ->\n    {{ok, Bin}} = prim_file:read_file(\"{}\"),\n    {{module, nifdyn_offpath}} = erlang:load_module(nifdyn_offpath, Bin),\n    Loaded = nifdyn_offpath:init(),\n    {{Loaded, nifdyn_offpath:add(20, 22)}}.\n",
        beam_path.display()
    );
    compile_beam(&erl, &dir, "nifdyn_offpath_run", &runner_src);
    assert_same(&dir, &erl, "nifdyn_offpath_run");
    drop(std::fs::remove_dir_all(&dir));
}

#[test]
fn load_nif_binds_any_function_of_a_module_without_nif_start_like_erts() {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping dynamic NIF differential test");
        return;
    };
    let dir = work_dir("nostart");
    let library = compile_so(
        &dir,
        "nifdyn_nostart",
        r#"
        #include "erl_nif.h"
        static ERL_NIF_TERM add(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {
            int a, b;
            (void)argc;
            if (!enif_get_int(env, argv[0], &a) || !enif_get_int(env, argv[1], &b))
                return enif_make_badarg(env);
            return enif_make_int(env, a + b);
        }
        static ERL_NIF_TERM twice(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {
            int a;
            (void)argc;
            if (!enif_get_int(env, argv[0], &a))
                return enif_make_badarg(env);
            return enif_make_int(env, 2 * a);
        }
        static ErlNifFunc funcs[] = {{"add", 2, add, 0}, {"twice", 1, twice, 0}};
        ERL_NIF_INIT(nifdyn_nostart, funcs, NULL, NULL, NULL, NULL)
        "#,
    );
    let module_src = format!(
        "-module(nifdyn_nostart).\n-export([run/0, add/2]).\nrun() ->\n    Loaded = load(erlang),\n    {{Loaded, try add(20, 22) catch error:A -> A end, try twice(21) catch error:T -> T end}}.\nload(M) -> M:load_nif(\"{}\", []).\nadd(_, _) -> erlang:nif_error(undef).\ntwice(_) -> erlang:nif_error(undef).\n",
        library.display()
    );
    compile_beam(&erl, &dir, "nifdyn_nostart", &module_src);
    assert_same(&dir, &erl, "nifdyn_nostart");
    drop(std::fs::remove_dir_all(&dir));
}

#[test]
fn load_nif_rejects_a_function_missing_from_nifs_like_erts() {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping dynamic NIF differential test");
        return;
    };
    let dir = work_dir("undeclared");
    let library = compile_so(
        &dir,
        "nifdyn_undeclared",
        r#"
        #include "erl_nif.h"
        static ERL_NIF_TERM add(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {
            (void)argc;
            (void)argv;
            return enif_make_int(env, 1);
        }
        static ERL_NIF_TERM sub(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {
            (void)argc;
            (void)argv;
            return enif_make_int(env, 2);
        }
        static ErlNifFunc funcs[] = {{"add", 2, add, 0}, {"sub", 2, sub, 0}};
        ERL_NIF_INIT(nifdyn_undeclared, funcs, NULL, NULL, NULL, NULL)
        "#,
    );
    let module_src = format!(
        "-module(nifdyn_undeclared).\n-export([run/0, add/2, sub/2]).\n-nifs([add/2]).\nrun() ->\n    Loaded = erlang:load_nif(\"{}\", []),\n    {{Loaded, try add(1, 2) catch error:A -> A end}}.\nadd(_, _) -> erlang:nif_error(undef).\nsub(_, _) -> 0.\n",
        library.display()
    );
    compile_beam(&erl, &dir, "nifdyn_undeclared", &module_src);
    assert_same(&dir, &erl, "nifdyn_undeclared");
    drop(std::fs::remove_dir_all(&dir));
}

// Port of erts/emulator/beam/erl_nif.c:4896-4901,5022-5029 (erts_load_nif), OTP-29.1.1.
#[test]
fn load_nif_erases_hashed_stubs_after_duplicate_entry() {
    let erl = RefErl::start().expect("start OTP reference node");
    let dir = work_dir("duplicate_entry");
    let module = "nifdyn_duplicate_entry";
    let library_source = r#"
        #include "erl_nif.h"
        static ERL_NIF_TERM value(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {
            (void)argc; (void)argv;
            return enif_make_int(env, 42);
        }
        static ErlNifFunc funcs[] = {{"value", 0, value, 0} EXTRA};
        ERL_NIF_INIT(nifdyn_duplicate_entry, funcs, NULL, NULL, NULL, NULL)
    "#;
    let bad = compile_so(
        &dir,
        "duplicate",
        &library_source.replace("EXTRA", r#", {"value", 0, value, 0}"#),
    );
    let good = compile_so(&dir, "valid", &library_source.replace("EXTRA", ""));
    let source = r#"
        -module(nifdyn_duplicate_entry).
        -export([run/0]).
        -nifs([value/0]).
        run() ->
            {error, {bad_lib, Message}} = erlang:load_nif("BAD_LIBRARY", []),
            ok = erlang:load_nif("GOOD_LIBRARY", []),
            {Message, value()}.
        value() -> erlang:nif_error(undef).
    "#
    .replace("BAD_LIBRARY", bad.to_str().unwrap())
    .replace("GOOD_LIBRARY", good.to_str().unwrap());
    compile_beam(&erl, &dir, module, &source);
    assert_same(&dir, &erl, module);
}

// Port of erts/emulator/beam/erl_nif.c:2542-2629,3022-3029,5334-5373, OTP-29.1.1.
#[test]
fn nif_resource_keeps_purged_library_until_destructor_and_thread_unload() {
    let erl = RefErl::start().expect("start OTP reference node");
    let dir = work_dir("resource_retains_nif");
    let library = compile_so(
        &dir,
        "nifdyn_resource_owner",
        r#"
        #include "erl_nif.h"
        #include <stdatomic.h>
        static ErlNifResourceType* type;
        static ErlNifPid observer;
        static atomic_int threads;

        static void destructor(ErlNifEnv* env, void* object) {
            (void)object;
            enif_send(NULL, &observer, env, enif_make_atom(env, "destroyed"));
        }
        static void on_unload_thread(void* priv) {
            (void)priv;
            atomic_fetch_add_explicit(&threads, 1, memory_order_relaxed);
        }
        static void unload(ErlNifEnv* env, void* priv) {
            (void)priv;
            int count = atomic_load_explicit(&threads, memory_order_relaxed);
            enif_send(NULL, &observer, env,
                      enif_make_tuple2(env, enif_make_atom(env, "unloaded"), enif_make_int(env, count)));
        }
        static int load(ErlNifEnv* env, void** priv, ERL_NIF_TERM info) {
            (void)priv;
            if (!enif_get_local_pid(env, info, &observer))
                return 1;
            type = enif_open_resource_type(env, NULL, "retained", destructor, ERL_NIF_RT_CREATE, NULL);
            return type == NULL || enif_set_option(env, ERL_NIF_OPT_ON_UNLOAD_THREAD, on_unload_thread);
        }
        static ERL_NIF_TERM make(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {
            (void)argc; (void)argv;
            void* data = enif_alloc_resource(type, 1);
            ERL_NIF_TERM result = enif_make_resource(env, data);
            enif_release_resource(data);
            return result;
        }
        static ErlNifFunc funcs[] = {{"make", 0, make, 0}};
        ERL_NIF_INIT(nifdyn_resource_owner, funcs, load, NULL, NULL, unload)
        "#,
    );
    let owner = r#"
        -module(nifdyn_resource_owner).
        -export([load/0, make/0]).
        -nifs([make/0]).
        load() -> erlang:load_nif("LIBRARY", self()).
        make() -> erlang:nif_error(undef).
    "#
    .replace("LIBRARY", library.to_str().unwrap());
    compile_beam(&erl, &dir, "nifdyn_resource_owner", &owner);
    let module = "nifdyn_resource_retains_owner";
    compile_beam(
        &erl,
        &dir,
        module,
        r#"
        -module(nifdyn_resource_retains_owner).
        -export([run/0]).
        run() ->
            ok = nifdyn_resource_owner:load(),
            undefined = put(retained, nifdyn_resource_owner:make()),
            true = code:delete(nifdyn_resource_owner),
            false = code:purge(nifdyn_resource_owner),
            receive Any -> error({early_callback, Any}) after 0 -> ok end,
            release(),
            true = erlang:garbage_collect(),
            Schedulers = erlang:system_info(schedulers),
            First = receive Event -> Event after 30000 -> error(no_destructor) end,
            receive {unloaded, Schedulers} -> {First, unloaded};
                    Other -> error({wrong_unload, Other})
            after 30000 -> error(no_unload)
            end.
        release() -> erase(retained), ok.
        "#,
    );
    let expected = reference(&erl, module);
    assert_eq!(
        expected,
        OwnedTerm::Tuple(vec![
            OwnedTerm::atom("destroyed"),
            OwnedTerm::atom("unloaded")
        ])
    );
    assert_eq!(scheduled(&dir, module), expected);
}

#[test]
fn load_nif_ddll_error_terms_match_erts() {
    let erl = RefErl::start().expect("start OTP reference node");
    let dir = work_dir("ddll-errors");
    let no_init = compile_so(&dir, "no_init", "int not_a_nif;\n");
    let old_abi = compile_so(
        &dir,
        "old_abi",
        r#"
        #include <erl_nif.h>
        static ErlNifEntry entry = {.major = 1, .minor = 9};
        ErlNifEntry *nif_init(void) { return &entry; }
        "#,
    );
    let new_abi = compile_so(
        &dir,
        "new_abi",
        r#"
        #include <erl_nif.h>
        static ErlNifEntry entry = {.major = ERL_NIF_MAJOR_VERSION,
                                    .minor = ERL_NIF_MINOR_VERSION + 1,
                                    .min_erts = "erts-next"};
        ErlNifEntry *nif_init(void) { return &entry; }
        "#,
    );

    for (module, path) in [
        (
            "nif_no_library",
            format!(r#"<<"{}/missing-", 255>>"#, dir.display()),
        ),
        ("nif_missing_init", format!(r#""{}""#, no_init.display())),
        ("nif_old_abi", format!(r#""{}""#, old_abi.display())),
        ("nif_new_abi", format!(r#""{}""#, new_abi.display())),
    ] {
        let source = format!(
            "-module({module}).\n-export([run/0]).\nrun() -> erlang:load_nif({path}, []).\n"
        );
        compile_beam(&erl, &dir, module, &source);
        let expected = reference(&erl, module);
        let actual = scheduled(&dir, module);
        if cfg!(target_os = "macos") && module == "nif_missing_init" {
            // dyld puts the process-local dlsym handle into the diagnostic.
            assert_eq!(normalize(&actual), normalize(&expected), "{module}");
        } else {
            assert_eq!(actual, expected, "{module}");
        }
    }
}

#[test]
fn load_nif_errors_and_roundtrip_match_erts() {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping dynamic NIF differential test");
        return;
    };
    let dir = work_dir("load");
    let dummy = compile_so(&dir, "nifdyn_dummy", "int nifdyn_dummy_anchor;\n");
    let add = compile_so(
        &dir,
        "nifdyn_add",
        r#"
        #include "erl_nif.h"
        static ERL_NIF_TERM add(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {
            int a, b;
            (void)argc;
            if (!enif_get_int(env, argv[0], &a) || !enif_get_int(env, argv[1], &b))
                return enif_make_badarg(env);
            return enif_make_int(env, a + b);
        }
        static ErlNifFunc funcs[] = {{"add", 2, add, 0}};
        ERL_NIF_INIT(nifdyn_add, funcs, NULL, NULL, NULL, NULL)
        "#,
    );
    let missing_fn = compile_so(
        &dir,
        "nifdyn_missing_fn",
        r#"
        #include "erl_nif.h"
        static ERL_NIF_TERM nope(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {
            (void)argc; (void)argv;
            return enif_make_atom(env, "nope");
        }
        static ErlNifFunc funcs[] = {{"nope", 1, nope, 0}};
        ERL_NIF_INIT(nifdyn_missing_fn, funcs, NULL, NULL, NULL, NULL)
        "#,
    );
    let plain = compile_so(
        &dir,
        "nifdyn_plain",
        r#"
        #include "erl_nif.h"
        static ERL_NIF_TERM plain(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {
            (void)argc;
            return argv[0];
        }
        static ErlNifFunc funcs[] = {{"plain", 1, plain, 0}};
        ERL_NIF_INIT(nifdyn_plain, funcs, NULL, NULL, NULL, NULL)
        "#,
    );
    let veto = compile_so(
        &dir,
        "nifdyn_veto",
        r#"
        #include "erl_nif.h"
        static int load(ErlNifEnv* env, void** priv, ERL_NIF_TERM info) {
            (void)env; (void)priv; (void)info;
            return 7;
        }
        static ERL_NIF_TERM run_nif(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {
            (void)argc; (void)argv;
            return enif_make_atom(env, "ok");
        }
        static ErlNifFunc funcs[] = {{"run_nif", 0, run_nif, 0}};
        ERL_NIF_INIT(nifdyn_veto, funcs, load, NULL, NULL, NULL)
        "#,
    );
    compile_beam(
        &erl,
        &dir,
        "nifdyn_miss",
        r#"
        -module(nifdyn_miss).
        -export([run/0]).
        run() -> erlang:load_nif("/no/such/nif_dyn_missing", []).
        "#,
    );
    compile_beam(
        &erl,
        &dir,
        "nifdyn_badarg",
        r#"
        -module(nifdyn_badarg).
        -export([run/0]).
        run() -> {attempt(1), attempt(["bad", [0], "name"])}.
        attempt(Path) ->
            try erlang:load_nif(Path, []) of
                Value -> {ok, Value}
            catch
                error:Reason -> {error, Reason}
            end.
        "#,
    );
    let dummy_src = format!(
        "-module(nifdyn_dummy).\n-export([run/0]).\nrun() -> erlang:load_nif(\"{}\", []).\n",
        dummy.display()
    );
    compile_beam(&erl, &dir, "nifdyn_dummy", &dummy_src);
    let add_src = format!(
        r#"
        -module(nifdyn_add).
        -export([run/0, add/2]).
        -nifs([add/2]).
        run() ->
            Path = <<"{}", 0, "ignored">>,
            Size = byte_size(Path),
            <<_:1, Unaligned:Size/binary, _:7>> = <<0:1, Path/binary, 0:7>>,
            First = erlang:load_nif(Unaligned, []),
            Second = erlang:load_nif("{}", []),
            {{First, add(20, 22), Second}}.
        add(_, _) -> erlang:nif_error(undef).
        "#,
        add.display(),
        add.display()
    );
    compile_beam(&erl, &dir, "nifdyn_add", &add_src);
    let missing_src = format!(
        "-module(nifdyn_missing_fn).\n-export([run/0]).\nrun() -> erlang:load_nif(\"{}\", []).\n",
        missing_fn.display()
    );
    compile_beam(&erl, &dir, "nifdyn_missing_fn", &missing_src);
    let plain_src = format!(
        "-module(nifdyn_plain).\n-export([run/0, plain/1]).\nrun() -> erlang:load_nif([\"{}/\", [\"nifdyn_\", \"plain\"]], []).\nplain(X) -> X.\n",
        plain.parent().unwrap().display()
    );
    compile_beam(&erl, &dir, "nifdyn_plain", &plain_src);
    let veto_src = format!(
        "-module(nifdyn_veto).\n-export([run/0, run_nif/0]).\n-nifs([run_nif/0]).\nrun() -> erlang:load_nif(\"{}\", []).\nrun_nif() -> erlang:nif_error(undef).\n",
        veto.display()
    );
    compile_beam(&erl, &dir, "nifdyn_veto", &veto_src);

    assert_same(&dir, &erl, "nifdyn_miss");
    assert_same(&dir, &erl, "nifdyn_badarg");
    assert_same(&dir, &erl, "nifdyn_dummy");
    assert_same(&dir, &erl, "nifdyn_add");
    assert_same(&dir, &erl, "nifdyn_missing_fn");
    assert_same(&dir, &erl, "nifdyn_plain");
    assert_same(&dir, &erl, "nifdyn_veto");
    drop(std::fs::remove_dir_all(&dir));
}

#[test]
fn crypto_hash_mac_random_match_erts() {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping crypto differential test");
        return;
    };
    assert_crypto_same(
        &erl,
        "nifdyn_crypto_hash_mac",
        r#"
            H0 = crypto:hash_init(sha256),
            H1 = crypto:hash_update(H0, <<"a">>),
            Hash = crypto:hash_final(crypto:hash_update(H1, [<<"b">>, [99]])),
            M0 = crypto:mac_init(hmac, sha256, <<"key">>),
            M1 = crypto:mac_update(M0, [<<"da">>, <<"ta">>]),
            Hmac = crypto:mac_final(M1),
            Cmac = crypto:mac(cmac, aes_128_cbc, <<0:128>>, <<"data">>),
            ok = crypto:rand_seed(<<"test-seed">>),
            RandomLength = byte_size(crypto:strong_rand_bytes(16)),
            Uniform = crypto:rand_uniform(5, 10),
            {Hash, Hmac, Cmac, RandomLength, Uniform >= 5 andalso Uniform < 10}
        "#,
    );
}

#[test]
fn crypto_cipher_stream_and_aead_match_erts() {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping crypto differential test");
        return;
    };
    assert_crypto_same(
        &erl,
        "nifdyn_crypto_cipher",
        r#"
            Key = <<0:128>>,
            Iv = <<0:128>>,
            State = crypto:crypto_init(aes_128_ctr, Key, Iv, true),
            Stream1 = crypto:crypto_update(State, [<<"stream-">>, [100,97,116,97]]),
            Stream2 = crypto:crypto_update(State, <<"next">>),
            StreamFinal = crypto:crypto_final(State),
            Ecb = crypto:crypto_one_time(aes_128_ecb, Key, <<"0123456789abcdef">>, true),
            {GcmCipher, GcmTag} = crypto:crypto_one_time_aead(aes_128_gcm, Key, <<0:96>>, <<"plain">>, <<"aad">>, true),
            GcmPlain = crypto:crypto_one_time_aead(aes_128_gcm, Key, <<0:96>>, GcmCipher, <<"aad">>, GcmTag, false),
            ChaChaKey = <<0:256>>,
            {ChaChaCipher, ChaChaTag} = crypto:crypto_one_time_aead(chacha20_poly1305, ChaChaKey, <<0:96>>, <<"plain">>, <<"aad">>, true),
            ChaChaPlain = crypto:crypto_one_time_aead(chacha20_poly1305, ChaChaKey, <<0:96>>, ChaChaCipher, <<"aad">>, ChaChaTag, false),
            {Stream1, Stream2, StreamFinal, Ecb, GcmPlain, ChaChaPlain}
        "#,
    );
}

#[test]
fn crypto_kdf_and_xor_match_erts() {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping crypto differential test");
        return;
    };
    assert_crypto_same(
        &erl,
        "nifdyn_crypto_kdf",
        r#"
            Derived = crypto:pbkdf2_hmac(sha256, <<"password">>, <<"salt">>, 101, 24),
            Xored = crypto:exor(<<1,2,3,4>>, <<4,3,2,1>>),
            {Derived, Xored}
        "#,
    );
}

#[test]
fn crypto_public_key_sign_verify_match_erts() {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping crypto differential test");
        return;
    };
    assert_crypto_same(
        &erl,
        "nifdyn_crypto_sign",
        r#"
            {RsaPublic, RsaPrivate} = crypto:generate_key(rsa, {512, 65537}),
            RsaSignature = crypto:sign(rsa, sha256, <<"message">>, RsaPrivate, []),
            RsaValid = crypto:verify(rsa, sha256, <<"message">>, RsaSignature, RsaPublic, []),
            {EcPublic, EcPrivate} = crypto:generate_key(ecdh, secp256r1),
            EcSignature = crypto:sign(ecdsa, sha256, <<"message">>, [EcPrivate, secp256r1]),
            EcValid = crypto:verify(ecdsa, sha256, <<"message">>, EcSignature, [EcPublic, secp256r1]),
            {RsaValid, EcValid, is_list(RsaPublic), byte_size(RsaSignature) > 0}
        "#,
    );
}

#[test]
fn crypto_ecdh_and_x25519_keygen_match_erts() {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping crypto differential test");
        return;
    };
    assert_crypto_same(
        &erl,
        "nifdyn_crypto_ecdh",
        r#"
            {APublic, APrivate} = crypto:generate_key(ecdh, secp256r1, <<1:256>>),
            {BPublic, BPrivate} = crypto:generate_key(ecdh, secp256r1, <<2:256>>),
            ASecret = crypto:compute_key(ecdh, BPublic, APrivate, secp256r1),
            BSecret = crypto:compute_key(ecdh, APublic, BPrivate, secp256r1),
            {XPublic, XPrivate} = crypto:generate_key(ecdh, x25519, <<1:256>>),
            {YPublic, YPrivate} = crypto:generate_key(ecdh, x25519, <<2:256>>),
            XSecret = crypto:compute_key(ecdh, YPublic, XPrivate, x25519),
            YSecret = crypto:compute_key(ecdh, XPublic, YPrivate, x25519),
            {byte_size(APublic), byte_size(BPublic), ASecret =:= BSecret,
             byte_size(XPublic), byte_size(YPublic), XSecret =:= YSecret}
        "#,
    );
}

#[test]
fn crypto_invalid_arguments_match_erts() {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping crypto differential test");
        return;
    };
    assert_crypto_same(
        &erl,
        "nifdyn_crypto_badarg",
        r#"
            BadDigest = try crypto:hash(no_such_digest, <<"data">>) of
                _ -> false
            catch
                error:_ -> true
            end,
            BadIolist = try crypto:hash(sha256, [256]) of
                _ -> false
            catch
                error:_ -> true
            end,
            {BadDigest, BadIolist}
        "#,
    );
}

#[test]
fn erl_tracer_enabled_and_trace_match_erts() {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping erl_tracer differential test");
        return;
    };
    let dir = work_dir("tracer");
    compile_beam(
        &erl,
        &dir,
        "nifdyn_tracer",
        r#"
        -module(nifdyn_tracer).
        -export([run/0]).
        run() ->
            Reload = reload(2),
            Me = self(),
            Dead = spawn(fun() -> ok end),
            spin(20000),
            DeadState = case erlang:is_process_alive(Dead) of
                true -> alive;
                false -> dead
            end,
            Other = spawn(fun() -> receive _ -> ok end end),
            EnabledAlive = erl_tracer:enabled(send, Other, Me),
            EnabledSame = erl_tracer:enabled(send, Me, Me),
            EnabledDeadStatus = erl_tracer:enabled(trace_status, Dead, Me),
            EnabledDeadSend = erl_tracer:enabled(send, Dead, Me),
            EnabledAtom = erl_tracer:enabled(send, not_a_pid, Me),
            EnabledAtomStatus = erl_tracer:enabled(trace_status, not_a_pid, Me),
            ok = erl_tracer:trace(send, Me, other, hello, #{}),
            Sent = receive M -> norm(M) end,
            ok = erl_tracer:trace(seq_trace, Me, 7, msg, #{}),
            Seq = receive M2 -> M2 end,
            ok = erl_tracer:trace(send, Me, other, msg, #{extra => more}),
            Extra = receive M3 -> norm_extra(M3) end,
            ok = erl_tracer:trace(send, Me, other, selected, #{match_spec_result => matched}),
            MatchSpec = receive M4 -> norm(M4) end,
            ok = erl_tracer:trace(send, Me, other, scheduled, #{scheduler_id => 7}),
            Scheduler = receive M5 -> norm(M5) end,
            ok = erl_tracer:trace(send, Me, other, combined,
                                  #{extra => extra, match_spec_result => matched,
                                    scheduler_id => 7}),
            Combined = receive M6 -> norm(M6) end,
            %% OTP 29.1.1 on Darwin (no HAVE_ERTS_NOW_CPU) crashes in size_object on a
            %% cpu_timestamp trace message, so the reference cannot answer for it there.
            Kinds = case os:type() of
                        {unix, darwin} -> [monotonic, strict_monotonic, timestamp];
                        _ -> [monotonic, strict_monotonic, timestamp, cpu_timestamp]
                    end,
            Timestamps = [time_shape(Kind, Me) || Kind <- Kinds],
            Port = open_port({spawn, "cat"}, [binary]),
            ok = erl_tracer:trace(send, Port, other, port_message, #{}),
            PortMessage = receive
                {Port, {data, Binary}} -> norm(binary_to_term(Binary))
            after 1000 -> timeout
            end,
            true = port_close(Port),
            {Reload, DeadState, EnabledAlive, EnabledSame, EnabledDeadStatus,
             EnabledDeadSend, EnabledAtom, EnabledAtomStatus, Sent, Seq, Extra,
             MatchSpec, Scheduler, Combined, Timestamps, PortMessage}.
        reload(0) -> failed;
        reload(N) ->
            try erl_tracer:on_load() of
                ok -> reload(N - 1)
            catch
                error:{case_clause, {error, {reload, Msg}}} -> Msg
            end.
        spin(0) -> ok;
        spin(N) -> spin(N - 1).
        norm({trace, _, Tag, Msg}) -> {trace, Tag, Msg};
        norm({trace, _, Tag, Msg, Extra}) -> {trace, Tag, Msg, Extra};
        norm({trace, _, Tag, Msg, Extra, Match, Scheduler}) ->
            {trace, Tag, Msg, Extra, Match, Scheduler};
        norm(Other) -> {bad, Other}.
        norm_extra({trace, _, Tag, Msg, Extra}) -> {trace, Tag, Msg, Extra};
        norm_extra(Other) -> {bad, Other}.
        time_shape(Kind, Tracer) ->
            ok = erl_tracer:trace(send, Tracer, other, Kind, #{timestamp => Kind}),
            receive M -> norm_timestamp(M) end.
        norm_timestamp({trace_ts, _, Tag, Msg, Stamp}) ->
            {trace_ts, Tag, Msg, timestamp_shape(Stamp)};
        norm_timestamp(Other) -> {bad, Other}.
        timestamp_shape({A, B, C}) when is_integer(A), is_integer(B), is_integer(C) -> triple;
        timestamp_shape({A, B}) when is_integer(A), is_integer(B) -> pair;
        timestamp_shape(Value) when is_integer(Value) -> integer;
        timestamp_shape(Other) -> {bad, Other}.
        "#,
    );
    assert_same(&dir, &erl, "nifdyn_tracer");
    drop(std::fs::remove_dir_all(&dir));
}

/// OTP's `tracer_SUITE` tracer NIF (`tracer_test.c` and `tracer_test.erl`).
fn otp_tracer_test(erl: &RefErl, dir: &Path) {
    let suite =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../third_party/otp/erts/emulator/test");
    let source = std::fs::read_to_string(suite.join("tracer_SUITE_data/tracer_test.c"))
        .expect("tracer_test.c");
    compile_so(dir, "tracer_test", &source);
    // The module uses the preprocessor (`?MODULE`), so erlc compiles it.
    let status = Command::new("erlc")
        .arg("-o")
        .arg(dir)
        .arg(suite.join("tracer_test.erl"))
        .status_polled()
        .expect("erlc");
    assert!(status.success(), "erlc tracer_test.erl");
    let bytes = std::fs::read(dir.join("tracer_test.beam")).expect("tracer_test.beam");
    erl.load("tracer_test", &bytes).unwrap();
}

// Port of erts/emulator/beam/erl_trace.c:1037-1160 and :1194-1240 (erts_call_trace and the
// return events), erl_nif.c:4744-4772 (erts_load_nif caller) and beam_bif_load.c:2254-2258
// (purge unloads the NIF library), OTP-29.1.1.
#[test]
fn tracer_module_return_trace_and_nif_reload_cycles_match_erts() {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping tracer module reload differential test");
        return;
    };
    let dir = work_dir("tracer_reload");
    otp_tracer_test(&erl, &dir);
    let source = format!(
        r#"
        -module(nifdyn_tracer_reload).
        -export([run/0, call_test/1]).
        run() ->
            Dir = "{}",
            true = code:add_patha(Dir),
            First = cycle(Dir),
            Calls = calls(),
            %% More load/purge cycles than the runtime has NIF trampolines.
            Cycles = lists:usort([cycle(Dir) || _ <- lists:seq(1, 100)]),
            Config = spawn(fun F() -> receive {{get, P}} -> P ! Dir, F() end end),
            register(tracer_test_config, Config),
            OnLoad = lists:usort([on_load_cycle() || _ <- lists:seq(1, 12)]),
            unregister(tracer_test_config),
            exit(Config, kill),
            purge(),
            {{First, Calls, Cycles, OnLoad}}.
        call_test(Arg) -> Arg.
        purge() ->
            case erlang:module_loaded(tracer_test) of
                true ->
                    code:purge(tracer_test),
                    true = code:delete(tracer_test),
                    code:purge(tracer_test);
                false -> ok
            end.
        status() ->
            try tracer_test:enabled(trace_status, self(), {{#{{}}, self(), []}})
            catch Class:_ -> Class
            end.
        cycle(Dir) ->
            purge(),
            Before = status(),
            Load = tracer_test:load(Dir),
            Tracee = spawn(fun() -> receive _ -> ok end end),
            Trace = try erlang:trace(Tracee, true, [procs, {{tracer, tracer_test, {{#{{}}, self(), []}}}}])
                    catch Class:Reason -> {{Class, Reason}}
                    end,
            exit(Tracee, kill),
            {{Before, Load, Trace}}.
        on_load_cycle() ->
            Autoloaded = status(),
            {{module, tracer_test}} = code:load_file(tracer_test),
            Reloaded = status(),
            false = code:purge(tracer_test),
            true = code:delete(tracer_test),
            false = code:purge(tracer_test),
            {{Autoloaded, Reloaded}}.
        calls() ->
            Self = self(),
            Tracee = spawn(fun F() -> receive A when is_function(A) -> A(), F() end end),
            1 = erlang:trace_pattern({{nifdyn_tracer_reload, call_test, 1}}, [{{'_', [], [{{return_trace}}]}}], [local]),
            Events = [begin
                          State = {{#{{call => Mode}}, Self, []}},
                          1 = erlang:trace(Tracee, true, [call, {{tracer, tracer_test, State}}]),
                          Tracee ! fun() -> call_test(Mode), Self ! done end,
                          receive done -> ok end,
                          Ref = erlang:trace_delivered(Tracee),
                          receive {{trace_delivered, Tracee, Ref}} -> ok end,
                          1 = erlang:trace(Tracee, false, [call]),
                          {{Mode, flush()}}
                      end || Mode <- [trace, discard]],
            erlang:trace_pattern({{nifdyn_tracer_reload, call_test, 1}}, false, [local]),
            exit(Tracee, kill),
            Events.
        flush() ->
            receive
                {{Tag, {{_, _, _}}, _, Data, Opts}} -> [{{Tag, Data, Opts}} | flush()]
            after 0 -> []
            end.
        "#,
        dir.display()
    );
    compile_beam(&erl, &dir, "nifdyn_tracer_reload", &source);
    similar_asserts::assert_eq!(
        scheduled_cli(&dir, "nifdyn_tracer_reload"),
        reference(&erl, "nifdyn_tracer_reload"),
        "nifdyn_tracer_reload:run/0"
    );
    drop(std::fs::remove_dir_all(&dir));
}

// Port of erts/emulator/beam/erl_trace.c:3017-3060 and :3150-3260 (load_tracer_nif and
// send_to_tracer_nif), OTP-29.1.1: tracer callbacks resolve from the current module after reload.
#[test]
fn tracer_reload_uses_new_nif_callbacks_like_erts() {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping tracer NIF reload differential test");
        return;
    };
    let dir = work_dir("tracer_nif_callback_reload");
    for (version, marker) in [("v1", "old_nif"), ("v2", "new_nif")] {
        compile_so(
            &dir,
            &format!("nifdyn_tracer_pin_{version}"),
            &format!(
                r#"
                #include "erl_nif.h"
                static ERL_NIF_TERM enabled(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {{
                    (void)argc;
                    if (enif_is_identical(argv[0], enif_make_atom(env, "trace_status")))
                        return enif_make_atom(env, "trace");
                    return enif_make_atom(env, "discard");
                }}
                static ERL_NIF_TERM trace(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {{
                    ErlNifPid pid;
                    (void)argc;
                    if (enif_get_local_pid(env, argv[1], &pid)) {{
                        ERL_NIF_TERM message = enif_make_tuple4(
                            env, enif_make_atom(env, "{marker}"), enif_make_atom(env, "generic"),
                            argv[0], argv[3]);
                        enif_send(env, &pid, NULL, message);
                    }}
                    return enif_make_atom(env, "ok");
                }}
                static ERL_NIF_TERM enabled_send(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {{
                    (void)argc;
                    return enif_is_identical(argv[0], enif_make_atom(env, "send"))
                        ? enif_make_atom(env, "trace") : enif_make_atom(env, "discard");
                }}
                static ERL_NIF_TERM trace_send(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {{
                    ErlNifPid pid;
                    (void)argc;
                    if (enif_get_local_pid(env, argv[1], &pid)) {{
                        ERL_NIF_TERM message = enif_make_tuple4(
                            env, enif_make_atom(env, "{marker}"), enif_make_atom(env, "specialized"),
                            argv[0], argv[3]);
                        enif_send(env, &pid, NULL, message);
                    }}
                    return enif_make_atom(env, "ok");
                }}
                static ErlNifFunc funcs[] = {{
                    {{"enabled", 3, enabled, 0}}, {{"trace", 5, trace, 0}},
                    {{"enabled_send", 3, enabled_send, 0}}, {{"trace_send", 5, trace_send, 0}}
                }};
                static int upgrade(ErlNifEnv* env, void** priv, void** old_priv, ERL_NIF_TERM info) {{
                    (void)env; (void)priv; (void)old_priv; (void)info;
                    return 0;
                }}
                ERL_NIF_INIT(nifdyn_tracer_pin, funcs, NULL, NULL, upgrade, NULL)
                "#
            ),
        );
        let source = format!(
            r#"
            -module(nifdyn_tracer_pin).
            -on_load(load/0).
            -export([load/0, enabled/3, trace/5, enabled_send/3, trace_send/5]).
            -nifs([enabled/3, trace/5, enabled_send/3, trace_send/5]).
            load() -> erlang:load_nif("{}", []).
            enabled(_, _, _) -> erlang:nif_error(undef).
            trace(_, _, _, _, _) -> erlang:nif_error(undef).
            enabled_send(_, _, _) -> erlang:nif_error(undef).
            trace_send(_, _, _, _, _) -> erlang:nif_error(undef).
            "#,
            dir.join(format!("nifdyn_tracer_pin_{version}")).display()
        );
        let beam = erl
            .compile_named("nifdyn_tracer_pin", &source, &[])
            .unwrap_or_else(|error| panic!("compile tracer {version}: {error}"));
        std::fs::write(dir.join(format!("nifdyn_tracer_pin_{version}.beam")), beam).unwrap();
    }
    std::fs::copy(
        dir.join("nifdyn_tracer_pin_v2.beam"),
        dir.join("nifdyn_tracer_pin.beam"),
    )
    .unwrap();
    let runner = format!(
        r#"
            -module(nifdyn_tracer_pin_runner).
            -export([run/0]).
            run() ->
                V1 = {},
                {{module, nifdyn_tracer_pin}} = load(V1),
                Parent = self(),
                Session = trace:session_create(tracer_reload, {{nifdyn_tracer_pin, Parent}}, []),
                Tracee = spawn(fun Loop() -> receive Msg -> Parent ! Msg, Loop() end end),
                1 = trace:process(Session, Tracee, true, [send]),
                Tracee ! before_reload,
                Old = receive {{old_nif, specialized, send, before_reload}} -> old_nif after 1000 -> timeout end,
                V2 = {},
                {{module, nifdyn_tracer_pin}} = load(V2),
                Tracee ! after_reload,
                New = receive {{new_nif, specialized, send, after_reload}} -> new_nif after 1000 -> timeout end,
                exit(Tracee, kill),
                trace:session_destroy(Session),
                {{Old, New}}.
        load(Bin) ->
            Prepared = erlang:prepare_loading(nifdyn_tracer_pin, Bin),
            {{on_load, [nifdyn_tracer_pin]}} = erlang:finish_loading([Prepared]),
            ok = erlang:call_on_load_function(nifdyn_tracer_pin),
            true = erlang:finish_after_on_load(nifdyn_tracer_pin, true),
            {{module, nifdyn_tracer_pin}}.
        "#,
        byte_binary(&std::fs::read(dir.join("nifdyn_tracer_pin_v1.beam")).unwrap()),
        byte_binary(&std::fs::read(dir.join("nifdyn_tracer_pin_v2.beam")).unwrap())
    );
    compile_beam(&erl, &dir, "nifdyn_tracer_pin_runner", &runner);
    similar_asserts::assert_eq!(
        scheduled(&dir, "nifdyn_tracer_pin_runner"),
        reference(&erl, "nifdyn_tracer_pin_runner"),
        "tracer callbacks after NIF reload"
    );
    drop(std::fs::remove_dir_all(&dir));
}

fn byte_binary(bytes: &[u8]) -> String {
    format!(
        "<<{}>>",
        bytes
            .iter()
            .map(u8::to_string)
            .collect::<Vec<_>>()
            .join(",")
    )
}

fn nif_api2_case(test_name: &str, body: &str) {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping {test_name}");
        return;
    };
    let dir = work_dir(test_name);
    let library = compile_so(
        &dir,
        test_name,
        &format!(
            r#"
            #include <stdint.h>
            #include "erl_nif.h"
            static ERL_NIF_TERM run(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {{
                (void)argc; (void)argv;
                {body}
            }}
            static ErlNifFunc funcs[] = {{ {{"go", 0, run, 0}} }};
            ERL_NIF_INIT({test_name}, funcs, NULL, NULL, NULL, NULL)
            "#
        ),
    );
    let source = format!(
        "-module({test_name}).\n-export([run/0, go/0]).\n-nifs([go/0]).\nrun() -> ok = erlang:load_nif(\"{}\", []), go().\ngo() -> erlang:nif_error(undef).\n",
        library.display()
    );
    compile_beam(&erl, &dir, test_name, &source);
    assert_same(&dir, &erl, test_name);
    drop(std::fs::remove_dir_all(&dir));
}

#[test]
fn nif_api2_type_predicates_match_erts() {
    nif_api2_case(
        "nif_api2_types",
        r#"
            ERL_NIF_TERM values[] = {
                enif_make_atom(env, "atom"), enif_make_ref(env),
                enif_make_tuple1(env, enif_make_int(env, 1)),
                enif_make_list1(env, enif_make_int(env, 2)),
                enif_make_new_map(env), enif_make_int(env, 3),
                enif_make_double(env, 1.5), enif_make_atom(env, "not_a_pid")
            };
            ERL_NIF_TERM rows[8];
            for (int i = 0; i < 8; i++) {
                rows[i] = enif_make_tuple2(env,
                    enif_make_int(env, enif_term_type(env, values[i])),
                    enif_make_int(env, enif_is_atom(env, values[i]) +
                        enif_is_fun(env, values[i]) + enif_is_list(env, values[i]) +
                        enif_is_map(env, values[i]) + enif_is_number(env, values[i]) +
                        enif_is_pid(env, values[i]) + enif_is_port(env, values[i]) +
                        enif_is_ref(env, values[i]) + enif_is_tuple(env, values[i])));
            }
            return enif_make_tuple_from_array(env, rows, 8);
        "#,
    );
}

#[test]
fn nif_api2_time_functions_match_erts() {
    nif_api2_case(
        "nif_api2_time",
        r#"
            ErlNifTime converted = enif_convert_time_unit(123456, ERL_NIF_MSEC,
                                                          ERL_NIF_USEC);
            ErlNifTime monotonic = enif_monotonic_time(ERL_NIF_MSEC);
            ErlNifTime offset = enif_time_offset(ERL_NIF_MSEC);
            return enif_make_tuple3(env, enif_make_int64(env, converted),
                enif_make_int(env, monotonic != INT64_MIN),
                enif_make_int(env, offset != INT64_MIN));
        "#,
    );
}

#[test]
fn nif_api2_format_and_sync_names_match_erts() {
    nif_api2_case(
        "nif_api2_format",
        r#"
            char buffer[128];
            int n = enif_snprintf(buffer, sizeof(buffer), "%d:%T", 7,
                                  enif_make_atom(env, "ok"));
            ErlNifMutex *mtx = enif_mutex_create("nif_api2_lock");
            if (!mtx) return enif_make_atom(env, "allocation_failed");
            ERL_NIF_TERM name = enif_make_string(env, enif_mutex_name(mtx), ERL_NIF_LATIN1);
            enif_mutex_lock(mtx);
            enif_mutex_unlock(mtx);
            enif_mutex_destroy(mtx);
            return enif_make_tuple2(env, enif_make_int(env, n), name);
        "#,
    );
}

#[test]
fn nif_api2_set_option_matches_erts() {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping nif_api2_set_option_matches_erts");
        return;
    };
    let dir = work_dir("nif_api2_set_option");
    let module = "nif_api2_set_option";
    let library = compile_so(
        &dir,
        module,
        r#"
        #include "erl_nif.h"
        #include <errno.h>
        static int options[7];
        static void on_halt(void *data) { (void)data; }
        static ERL_NIF_TERM go(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {
            (void)argc; (void)argv;
            int *values = enif_priv_data(env);
            ERL_NIF_TERM result[7];
            for (int i = 0; i < 7; i++) result[i] = enif_make_int(env, values[i]);
            return enif_make_tuple_from_array(env, result, 7);
        }
        static int load(ErlNifEnv *env, void **priv, ERL_NIF_TERM info) {
            (void)info;
            options[0] = enif_set_option(env, ERL_NIF_OPT_DELAY_HALT);
            options[1] = enif_set_option(env, ERL_NIF_OPT_DELAY_HALT);
            options[2] = enif_set_option(env, ERL_NIF_OPT_ON_HALT, on_halt);
            options[3] = enif_set_option(env, ERL_NIF_OPT_ON_HALT, on_halt);
            options[4] = enif_set_option(env, ERL_NIF_OPT_ON_UNLOAD_THREAD, on_halt);
            options[5] = enif_set_option(env, ERL_NIF_OPT_ON_UNLOAD_THREAD, on_halt);
            options[6] = enif_set_option(env, (ErlNifOption)99);
            *priv = options;
            return 0;
        }
        static ErlNifFunc funcs[] = {{"go", 0, go, 0}};
        ERL_NIF_INIT(nif_api2_set_option, funcs, load, NULL, NULL, NULL)
        "#,
    );
    let source = format!(
        "-module({module}).\n-export([run/0, go/0]).\n-nifs([go/0]).\nrun() -> ok = erlang:load_nif(\"{}\", []), go().\ngo() -> erlang:nif_error(undef).\n",
        library.display()
    );
    compile_beam(&erl, &dir, module, &source);
    assert_same(&dir, &erl, module);
    drop(std::fs::remove_dir_all(&dir));
}

#[test]
fn nif_api2_halt_callback_and_delay_match_erts() {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping nif_api2_halt_callback_and_delay_match_erts");
        return;
    };
    let dir = work_dir("nif_api2_halt");
    let module = "nif_api2_halt";
    let marker = dir.join("events.log");
    let marker_literal = marker
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let library = compile_so(
        &dir,
        module,
        &format!(
            r#"
            #include "erl_nif.h"
            #include <stdatomic.h>
            #include <stdio.h>
            #include <time.h>
            static const char *path = "{marker_literal}";
            static atomic_bool halting;
            static void record(const char *event) {{
                FILE *file = fopen(path, "a");
                if (file) {{ fprintf(file, "%s\n", event); fclose(file); }}
            }}
            static void on_halt(void *data) {{
                (void)data;
                record("on_halt");
                atomic_store(&halting, 1);
            }}
            static ERL_NIF_TERM slow(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {{
                (void)argc; (void)argv;
                struct timespec delay = {{0, 150000000}};
                record("call_start");
                nanosleep(&delay, NULL);
                record("call_done");
                return enif_make_atom(env, "ok");
            }}
            static ERL_NIF_TERM sync_call(ErlNifEnv *env, const ERL_NIF_TERM argv[],
                                          const char *started, const char *done) {{
                ErlNifPid parent;
                if (!enif_get_local_pid(env, argv[0], &parent)
                    || !enif_send(env, &parent, NULL, enif_make_atom(env, started))) {{
                    return enif_make_badarg(env);
                }}
                struct timespec tick = {{0, 1000000}};
                while (!atomic_load(&halting)) nanosleep(&tick, NULL);
                struct timespec delay = {{0, 150000000}};
                nanosleep(&delay, NULL);
                record(done);
                return enif_make_atom(env, "ok");
            }}
            static ERL_NIF_TERM sync_cpu(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {{
                (void)argc;
                return sync_call(env, argv, "cpu_started", "cpu_done");
            }}
            static ERL_NIF_TERM sync_io(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {{
                (void)argc;
                return sync_call(env, argv, "io_started", "io_done");
            }}
            static int load(ErlNifEnv *env, void **priv, ERL_NIF_TERM info) {{
                (void)priv; (void)info;
                if (enif_set_option(env, ERL_NIF_OPT_DELAY_HALT) != 0) return 1;
                return enif_set_option(env, ERL_NIF_OPT_ON_HALT, on_halt) != 0;
            }}
            static ErlNifFunc funcs[] = {{
                {{"slow", 0, slow, ERL_NIF_DIRTY_JOB_CPU_BOUND}},
                {{"sync_cpu", 1, sync_cpu, ERL_NIF_DIRTY_JOB_CPU_BOUND}},
                {{"sync_io", 1, sync_io, ERL_NIF_DIRTY_JOB_IO_BOUND}}
            }};
            ERL_NIF_INIT({module}, funcs, load, NULL, NULL, NULL)
            "#
        ),
    );
    let source = format!(
        "-module({module}).\n\
         -export([run/0, run_synced/0, slow/0, sync_cpu/1, sync_io/1]).\n\
         -nifs([slow/0, sync_cpu/1, sync_io/1]).\n\
         run() -> ok = erlang:load_nif(\"{library}\", []), spawn(fun() -> slow() end), receive after 20 -> erlang:halt(0, []) end.\n\
         run_synced() -> ok = erlang:load_nif(\"{library}\", []), Parent = self(),\n\
             spawn(fun() -> sync_cpu(Parent) end), spawn(fun() -> sync_io(Parent) end),\n\
             receive cpu_started -> ok end, receive io_started -> ok end, erlang:halt(0, []).\n\
         slow() -> erlang:nif_error(undef).\n\
         sync_cpu(_) -> erlang:nif_error(undef).\n\
         sync_io(_) -> erlang:nif_error(undef).\n",
        library = library.display()
    );
    compile_beam(&erl, &dir, module, &source);

    let run_child = |program, args: &[&str], label| halt_child(program, args, label, &marker);
    let expected = run_child(
        "erl",
        &[
            "+S",
            "2:2",
            "-noshell",
            "-pa",
            dir.to_str().unwrap(),
            "-eval",
            &format!("{module}:run()."),
        ],
        "erl halt child",
    );
    drop(std::fs::remove_file(&marker));
    let arinsal = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/arinsal");
    let actual = run_child(
        arinsal.to_str().unwrap(),
        &[
            "+S",
            "2:2",
            "-noshell",
            "-pa",
            dir.to_str().unwrap(),
            "-eval",
            &format!("{module}:run()."),
        ],
        "Arinsal halt child",
    );
    let mut actual_events: Vec<_> = actual.lines().collect();
    let mut expected_events: Vec<_> = expected.lines().collect();
    actual_events.sort_unstable();
    expected_events.sort_unstable();
    similar_asserts::assert_eq!(
        actual_events,
        expected_events,
        "NIF halt events differ from erl"
    );
    assert!(
        expected.contains("call_start\n"),
        "missing NIF call: {expected:?}"
    );
    assert!(
        expected.contains("call_done\n"),
        "missing completed NIF call: {expected:?}"
    );
    assert!(
        expected.contains("on_halt\n"),
        "missing on-halt callback: {expected:?}"
    );
    for (program, label) in [
        ("erl", "erl synchronized halt child"),
        (arinsal.to_str().unwrap(), "Arinsal synchronized halt child"),
    ] {
        std::fs::remove_file(&marker).unwrap();
        let events = run_child(
            program,
            &[
                "+S",
                "2:2",
                "-noshell",
                "-pa",
                dir.to_str().unwrap(),
                "-eval",
                &format!("{module}:run_synced()."),
            ],
            label,
        );
        let mut lines = events.lines();
        similar_asserts::assert_eq!(lines.next(), Some("on_halt"), "{label}");
        let mut completed: Vec<_> = lines.collect();
        completed.sort_unstable();
        similar_asserts::assert_eq!(completed, ["cpu_done", "io_done"], "{label}");
    }
    drop(std::fs::remove_dir_all(&dir));
}

fn halt_child(program: &str, args: &[&str], label: &str, marker: &Path) -> String {
    let output = arinsal_difftest::child::timeout()
        .arg(CHILD_HANG_LIMIT_SECS)
        .arg(program)
        .args(args)
        .output_polled()
        .unwrap_or_else(|error| panic!("start {label}: {error}"));
    assert!(
        output.status.success(),
        "{label} exited with {}: {}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::read_to_string(marker).unwrap_or_default()
}

#[test]
fn nif_api2_on_halt_callbacks_follow_load_and_close_order() {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping on-halt callback order test");
        return;
    };
    let dir = work_dir("nif_api2_halt_order");
    let marker = dir.join("callbacks.log");
    let marker_literal = marker
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    for module in ["halt_first", "halt_purged", "halt_last"] {
        let library = compile_so(
            &dir,
            module,
            &format!(
                r#"
                #include "erl_nif.h"
                #include <stdio.h>
                static void on_halt(void *data) {{
                    (void)data;
                    FILE *file = fopen("{marker_literal}", "a");
                    if (file) {{ fputs("{module}\n", file); fclose(file); }}
                }}
                static int load(ErlNifEnv *env, void **priv, ERL_NIF_TERM info) {{
                    (void)priv; (void)info;
                    return enif_set_option(env, ERL_NIF_OPT_ON_HALT, on_halt) != 0;
                }}
                static ERL_NIF_TERM ping(ErlNifEnv *env, int argc, const ERL_NIF_TERM argv[]) {{
                    (void)argc; (void)argv;
                    return enif_make_atom(env, "ok");
                }}
                static ErlNifFunc funcs[] = {{{{"ping", 0, ping, 0}}}};
                ERL_NIF_INIT({module}, funcs, load, NULL, NULL, NULL)
                "#
            ),
        );
        compile_beam(
            &erl,
            &dir,
            module,
            &format!(
                "-module({module}).\n-export([load/0, ping/0]).\n-nifs([ping/0]).\n\
                 load() -> ok = erlang:load_nif(\"{}\", []), ping().\n\
                 ping() -> erlang:nif_error(undef).\n",
                library.display()
            ),
        );
    }
    let args = [
        "+S",
        "2:2",
        "-noshell",
        "-pa",
        dir.to_str().unwrap(),
        "-eval",
        "ok = halt_first:load(), ok = halt_purged:load(), ok = halt_last:load(), \
         true = code:delete(halt_purged), code:purge(halt_purged), erlang:halt(0, []).",
    ];
    let expected = halt_child("erl", &args, "erl halt order child", &marker);
    std::fs::remove_file(&marker).unwrap();
    let arinsal = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/arinsal");
    let actual = halt_child(
        arinsal.to_str().unwrap(),
        &args,
        "Arinsal halt order child",
        &marker,
    );
    similar_asserts::assert_eq!(expected, "halt_last\nhalt_first\n");
    similar_asserts::assert_eq!(actual, expected);
}

/// `enif_self`, `enif_send` and `enif_whereis_pid` from a scheduler and from a NIF-created
/// thread: the caller identity a NIF sees is the process currently running on its scheduler.
#[test]
fn nif_thread_send_whereis_and_self_match_erts() {
    let Ok(erl) = RefErl::start() else {
        eprintln!("erl unavailable; skipping NIF thread send differential test");
        return;
    };
    let dir = work_dir("thread_send");
    compile_so(
        &dir,
        "nifthr",
        r#"
        #include "erl_nif.h"
        typedef struct { ErlNifPid to; ERL_NIF_TERM name; ErlNifEnv* env; int sent; } job_t;
        static ERL_NIF_TERM self_pid(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {
            ErlNifPid pid;
            (void)argc; (void)argv;
            if (!enif_self(env, &pid)) return enif_make_atom(env, "no_self");
            return enif_make_pid(env, &pid);
        }
        static ERL_NIF_TERM env_send(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {
            ErlNifPid to, me;
            ErlNifEnv* msg_env = enif_alloc_env();
            ERL_NIF_TERM msg;
            int sent;
            (void)argc;
            if (!enif_get_local_pid(env, argv[0], &to) || !enif_self(env, &me))
                return enif_make_badarg(env);
            msg = enif_make_tuple2(msg_env, enif_make_atom(msg_env, "from_env"),
                                   enif_make_pid(msg_env, &me));
            sent = enif_send(env, &to, msg_env, msg);
            enif_free_env(msg_env);
            return sent ? enif_make_atom(env, "ok") : enif_make_atom(env, "not_sent");
        }
        static ERL_NIF_TERM chain_send(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {
            ErlNifPid to;
            ErlNifEnv* msg_env = enif_alloc_env();
            ERL_NIF_TERM values = enif_make_list(msg_env, 0);
            ERL_NIF_TERM msg;
            int i, sent;
            (void)argc;
            if (!enif_get_local_pid(env, argv[0], &to)) {
                enif_free_env(msg_env);
                return enif_make_badarg(env);
            }
            for (i = 0; i < 600; ++i)
                values = enif_make_list_cell(msg_env, enif_make_int(msg_env, i), values);
            msg = enif_make_tuple2(msg_env, enif_make_atom(msg_env, "large_env"), values);
            sent = enif_send(env, &to, msg_env, msg);
            enif_free_env(msg_env);
            return sent ? enif_make_atom(env, "ok") : enif_make_atom(env, "not_sent");
        }
        static void* thread_main(void* arg) {
            job_t* job = (job_t*)arg;
            ErlNifPid found;
            ErlNifEnv* msg_env = enif_alloc_env();
            ERL_NIF_TERM name = enif_make_copy(msg_env, job->name);
            int known = enif_whereis_pid(NULL, name, &found);
            ERL_NIF_TERM same = (known && enif_compare(enif_make_pid(msg_env, &found),
                                                      enif_make_pid(msg_env, &job->to)) == 0)
                ? enif_make_atom(msg_env, "true") : enif_make_atom(msg_env, "false");
            ERL_NIF_TERM msg = enif_make_tuple3(msg_env, enif_make_atom(msg_env, "from_thread"),
                enif_make_atom(msg_env, known ? "known" : "unknown"), same);
            job->sent = enif_send(NULL, &job->to, msg_env, msg);
            enif_free_env(msg_env);
            return NULL;
        }
        static ERL_NIF_TERM thread_send(ErlNifEnv* env, int argc, const ERL_NIF_TERM argv[]) {
            job_t job;
            ErlNifTid tid;
            (void)argc;
            if (!enif_get_local_pid(env, argv[0], &job.to)) return enif_make_badarg(env);
            job.env = enif_alloc_env();
            job.name = enif_make_copy(job.env, argv[1]);
            job.sent = 0;
            if (enif_thread_create("nifthr", &tid, thread_main, &job, NULL) != 0)
                return enif_make_atom(env, "no_thread");
            enif_thread_join(tid, NULL);
            enif_free_env(job.env);
            return job.sent ? enif_make_atom(env, "ok") : enif_make_atom(env, "not_sent");
        }
        static ErlNifFunc funcs[] = {
            {"self_pid", 0, self_pid, 0},
            {"env_send", 1, env_send, 0},
            {"chain_send", 1, chain_send, 0},
            {"thread_send", 2, thread_send, 0}};
        ERL_NIF_INIT(nifthr, funcs, NULL, NULL, NULL, NULL)
        "#,
    );
    let source = format!(
        r#"-module(nifthr).
        -export([run/0, self_pid/0, env_send/1, chain_send/1, thread_send/2]).
        -nifs([self_pid/0, env_send/1, chain_send/1, thread_send/2]).
        self_pid() -> erlang:nif_error(not_loaded).
        env_send(_) -> erlang:nif_error(not_loaded).
        chain_send(_) -> erlang:nif_error(not_loaded).
        thread_send(_, _) -> erlang:nif_error(not_loaded).
        recv() -> receive M -> M after 2000 -> timeout end.
        run() ->
            ok = erlang:load_nif("{}", 0),
            Parent = self(),
            SelfOk = self_pid() =:= Parent,
            true = register(nifthr_target, Parent),
            Sent = thread_send(Parent, nifthr_target),
            FromThread = recv(),
            Missing = thread_send(Parent, nifthr_no_such_name),
            FromThread2 = recv(),
            %% Processes taking turns on the schedulers each see themselves as the caller.
            Workers = [spawn(fun() ->
                           Me = self(),
                           Me = self_pid(),
                           ok = env_send(Parent),
                           ok = thread_send(Parent, nifthr_target),
                           erlang:yield(),
                           Parent ! {{worker, Me, self_pid() =:= Me}}
                       end) || _ <- lists:seq(1, 8)],
            Results = [receive {{worker, W, Same}} -> Same after 2000 -> timeout end
                       || W <- Workers],
            FromEnv = [receive {{from_env, W}} -> W after 2000 -> timeout end || W <- Workers],
            Threads = [recv() || _ <- Workers],
            LargeSent = chain_send(Parent),
            Large = recv(),
            unregister(nifthr_target),
            {{SelfOk, Sent, FromThread, Missing, FromThread2, Results, FromEnv =:= Workers,
              Threads, LargeSent, Large}}."#,
        dir.join("nifthr").display()
    );
    compile_beam(&erl, &dir, "nifthr", &source);
    assert_same(&dir, &erl, "nifthr");
    drop(std::fs::remove_dir_all(&dir));
}

// Port of erts/emulator/beam/erl_term.h (erts_write_heap_filler) and beam_common.c
// (save_stacktrace sizes its block exactly), OTP-29.1.1: a raise whose saved stacktrace
// outgrew the estimated block left an uninitialized gap in the young heap, which the linear
// heap scan of the next code purge (`check_process_code`) read as a header ("invalid boxed
// subtag"). Every cycle raises `nif_error` and purges the module it came from.
#[test]
fn raise_stacktrace_block_tail_is_walkable_by_purge_scan() {
    let dir = work_dir("stacktrace_filler");
    for (module, source) in [
        (
            "nifdyn_filler_raiser",
            "-module(nifdyn_filler_raiser).\n-export([f/3]).\n\
             f(_, _, _) -> erlang:nif_error(nif_not_loaded).\n",
        ),
        (
            "nifdyn_filler_run",
            "-module(nifdyn_filler_run).\n-export([run/0]).\n\
             run() ->\n\
                 {_, Beam, File} = code:get_object_code(nifdyn_filler_raiser),\n\
                 [begin\n\
                      try nifdyn_filler_raiser:f(trace_status, self(), {#{}, self(), []})\n\
                      catch C:_ -> C end,\n\
                      code:purge(nifdyn_filler_raiser),\n\
                      code:delete(nifdyn_filler_raiser),\n\
                      code:purge(nifdyn_filler_raiser),\n\
                      {module, nifdyn_filler_raiser} =\n\
                          code:load_binary(nifdyn_filler_raiser, File, Beam)\n\
                  end || _ <- lists:seq(1, 300)],\n\
                 ok.\n",
        ),
    ] {
        let path = dir.join(format!("{module}.erl"));
        std::fs::write(&path, source).unwrap();
        let status = Command::new("erlc")
            .arg("-o")
            .arg(&dir)
            .arg(&path)
            .status_polled()
            .expect("erlc");
        assert!(status.success(), "erlc {module}");
    }
    similar_asserts::assert_eq!(
        scheduled_cli(&dir, "nifdyn_filler_run"),
        OwnedTerm::atom("ok")
    );
    drop(std::fs::remove_dir_all(&dir));
}
