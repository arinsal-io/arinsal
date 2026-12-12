//! Observe the scheduled frames created by OTP-29.1.1 jit/arm/instr_common.cpp
//! (emit_allocate_heap, emit_init_yregs, emit_catch, and emit_catch_end).

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::Term;
use arinsal_test_child::CommandExt as _;
use similar_asserts::assert_eq;
use std::path::Path;

const DRIVER: &str = "jit_heap_frame";
const SOURCE: &str = r#"
-module(jit_heap_frame).
-export([start/0, resume/1, inspect/0]).

start() ->
    Parent = self(),
    Pid = spawn(fun() ->
        Parent ! ready,
        receive {go, Reply, V} ->
            jit_register_roots:alloc(Reply, {V,0}, {V,1}, {V,2}, {V,3}, {V,4}, {V,5}, {V,6})
        after 10000 -> no_go
        end
    end),
    receive ready -> Pid after 10000 -> exit({no_ready, Pid}) end.

resume(Pid) ->
    Pid ! {go, self(), 42},
    receive {roots, Roots} -> Roots after 10000 -> exit({no_roots, Pid}) end.

%% The Y registers of the waiting frame, as the backtrace prints them.
inspect() ->
    Pid = start(),
    Roots = resume(Pid),
    {stack_size, StackWords} = process_info(Pid, stack_size),
    {backtrace, Backtrace} = process_info(Pid, backtrace),
    Pid ! stop,
    Ys = [binary_to_integer(Value)
          || <<"y(", _/binary>> = Line <- binary:split(Backtrace, <<"\n">>, [global]),
             [_, Value] <- [binary:split(Line, <<" ">>, [global, trim_all])]],
    {Roots, StackWords, Ys}.
"#;

fn compile_fixture() -> Vec<u8> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tmp")
        .join(format!("heap-frame-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/jit_register_roots.S");
    let output = arinsal_difftest::child::timeout()
        .args(["120", "erlc", "-o"])
        .arg(&dir)
        .arg(source)
        .output_polled()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let beam = std::fs::read(dir.join("jit_register_roots.beam")).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    beam
}

#[test]
fn allocate_heap_initializes_the_scheduled_frame_after_gc() {
    let fixture = compile_fixture();
    let reference = RefErl::start().expect("OTP 29.1.1");
    let driver = reference.compile_named(DRIVER, SOURCE, &[]).unwrap();
    reference.load("jit_register_roots", &fixture).unwrap();
    reference.load(DRIVER, &driver).unwrap();
    let expected = reference.call(DRIVER, "inspect", &[]);
    let CallResult::Ok(OwnedTerm::Tuple(result)) = &expected else {
        panic!("OTP did not report the scheduled roots and stack");
    };
    let [
        roots,
        OwnedTerm::Int(stack_words),
        OwnedTerm::List {
            elems: y_registers, ..
        },
    ] = result.as_slice()
    else {
        panic!("unexpected OTP result {result:?}");
    };
    // init_yregs writes a run of four Y registers with the all-ones word, the small integer -1.
    let y_registers: Vec<Term> = y_registers
        .iter()
        .map(|value| match value {
            OwnedTerm::Int(value) => Term::small(*value).unwrap(),
            other => panic!("unexpected Y register {other:?}"),
        })
        .collect();
    assert_eq!(y_registers, vec![Term::small(-1).unwrap(); 4]);
    assert_eq!(
        roots,
        &OwnedTerm::Tuple(
            (0..7)
                .map(|reg| OwnedTerm::Tuple(vec![OwnedTerm::Int(42), OwnedTerm::Int(reg)]))
                .collect()
        )
    );

    crate::eval_carrier::Vm::request_eval_plus_s(1);
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &fixture).unwrap();
    crate::fixture_code::load(&mut vm, &driver).unwrap();
    let start = vm.eval_scheduled(DRIVER, "start", &[], 1).unwrap();
    let OwnedTerm::Pid { id, serial, .. } = start.term else {
        panic!("expected the waiting child's pid, got {:?}", start.term);
    };
    let pid = crate::erl_process::Pid::new(id, serial);
    let before = {
        // The test thread is unmanaged: it delays thread progress around erts_proc_lookup_raw.
        let _delay = crate::erts_thr_progress_unmanaged_delay();
        crate::erl_process::proc_tab_lookup_raw(pid, |rp| {
            crate::erts_proc_trylock_main(rp, |process, _| process.heap().abi.heap as usize)
        })
        .flatten()
        .expect("the child is waiting for go")
    };
    let after = vm
        .eval_scheduled(DRIVER, "resume", &[pid.into()], 1)
        .unwrap();
    assert_eq!(&after.term, roots);
    {
        // The test thread is unmanaged: it delays thread progress around erts_proc_lookup_raw.
        let _delay = crate::erts_thr_progress_unmanaged_delay();
        crate::erl_process::proc_tab_lookup_raw(pid, |rp| {
            crate::erts_proc_trylock_main(rp, |process, _| {
                let heap = process.heap();
                let (htop, stop) = heap.heap_cursor();
                assert_ne!(heap.abi.heap as usize, before);
                assert!(heap.abi.heap <= htop && htop <= stop);
                assert!(heap.heap_limit_words() >= 32768);
                assert_eq!(stop, heap.abi.hend.wrapping_sub(*stack_words as usize));
                for (slot, expected) in y_registers.iter().enumerate() {
                    assert_eq!(heap.stack_get(slot), Some(*expected), "Y{slot}");
                }
            })
        })
        .flatten()
        .expect("the child is waiting in the allocated frame");
    }
}

const CATCH_SOURCE: &str = r#"
-module(jit_scheduled_catch).
-export([start/0, resume/1, finish/1, run/0]).
-compile(nowarn_deprecated_catch).

%% start/0 and resume/1 may run in different processes: the child replies to the one that
%% resumed it.
start() ->
    Parent = self(),
    Pid = spawn(fun() ->
        Value = catch begin
            Parent ! ready,
            receive {go, Resumer, Input} -> throw({Resumer, Input}) after 10000 -> no_go end
        end,
        {From, Caught} = Value,
        From ! {caught, Caught},
        receive stop -> ok after 10000 -> ok end
    end),
    receive ready -> Pid after 10000 -> exit({no_ready, Pid}) end.

resume(Pid) ->
    Pid ! {go, self(), 77},
    receive {caught, Value} -> Value after 10000 -> exit({not_caught, Pid}) end.

finish(Pid) -> Pid ! stop.

run() ->
    Pid = start(),
    Result = resume(Pid),
    finish(Pid),
    Result.
"#;

#[test]
fn catch_tags_are_counted_on_the_scheduled_process() {
    let module = "jit_scheduled_catch";
    let reference = RefErl::start().expect("OTP 29.1.1");
    let beam = reference.compile_named(module, CATCH_SOURCE, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let expected = reference.call(module, "run", &[]);
    assert_eq!(expected, CallResult::Ok(OwnedTerm::Int(77)));

    crate::eval_carrier::Vm::request_eval_plus_s(1);
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &beam).unwrap();
    let child = vm.eval_scheduled(module, "start", &[], 1).unwrap().term;
    let OwnedTerm::Pid { id, serial, .. } = child else {
        panic!("expected the waiting child's pid, got {child:?}");
    };
    let pid = crate::erl_process::Pid::new(id, serial);
    let catches = || {
        // The test thread is unmanaged: it delays thread progress around erts_proc_lookup_raw.
        // MAIN excludes a scheduler running the child while it is read.
        let _delay = crate::erts_thr_progress_unmanaged_delay();
        crate::erl_process::proc_tab_lookup_raw(pid, |process| {
            let _main = process.lock_main();
            process.heap.abi.catches
        })
        .expect("the child is alive")
    };
    assert_eq!(catches(), 1);
    let result = vm
        .eval_scheduled(module, "resume", &[pid.into()], 1)
        .unwrap()
        .term;
    assert_eq!(CallResult::Ok(result), expected);
    assert_eq!(catches(), 0);
    vm.eval_scheduled(module, "finish", &[pid.into()], 1)
        .unwrap();
}
