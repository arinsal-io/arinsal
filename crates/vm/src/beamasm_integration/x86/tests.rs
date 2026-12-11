//! Observe the process stack after the OTP-29.1.1 return and wait paths
//! (jit/x86/instr_call.cpp, instr_msg.cpp and process_main.cpp).

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::{Term, raw::Cons};
use similar_asserts::assert_eq;

const MODULE: &str = "x86_scheduled_cursors";
const SOURCE: &str = r#"
-module(x86_scheduled_cursors).
-export([start/0, inspect/0, child/2]).

start() ->
    Pid = spawn(x86_scheduled_cursors, child, [self(), 42]),
    receive {Pid, [42]} -> Pid end.

inspect() ->
    Pid = start(),
    {stack_size, StackWords} = process_info(Pid, stack_size),
    Pid ! stop,
    StackWords.

child(Parent, Value) ->
    List = make_list(Value),
    Parent ! {self(), List},
    receive stop -> List end.

make_list(Value) -> [Value].
"#;

#[test]
fn return_publishes_cursors_on_the_scheduled_process() {
    let reference = RefErl::start().expect("OTP 29.1.1");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let CallResult::Ok(OwnedTerm::Int(reference_stack_words)) =
        reference.call(MODULE, "inspect", &[])
    else {
        panic!("OTP did not report the waiting process's stack size");
    };

    crate::eval_carrier::Vm::request_eval_plus_s(1);
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &beam).unwrap();
    let start = vm.eval_scheduled(MODULE, "start", &[], 1).unwrap();
    let OwnedTerm::Pid { id, serial, .. } = start.term else {
        panic!("expected the waiting child's pid, got {:?}", start.term);
    };
    // The single scheduler can resume the parent only after the child has reached wait.
    let pid = crate::erl_process::Pid::new(id, serial);
    {
        // The test thread is unmanaged: it delays thread progress around erts_proc_lookup_raw.
        let _delay = crate::erts_thr_progress_unmanaged_delay();
        crate::erl_process::proc_tab_lookup_raw(pid, |rp| {
            crate::erts_proc_trylock_main(rp, |process, _| {
                let heap = process.heap();
                let (htop, stop) = heap.heap_cursor();
                assert_eq!(
                    stop,
                    heap.abi.hend.wrapping_sub(reference_stack_words as usize)
                );
                assert_eq!(
                    heap.stack_raw_words().last().copied(),
                    Some(crate::beam_jit_main::beam_normal_exit().addr() as u64)
                );
                let result = heap
                    .stack_terms()
                    .filter_map(|term| Cons::try_from(term).ok().map(|cons| (term, cons)))
                    .find(|(_, cons)| {
                        cons.head() == Term::small(42).unwrap() && cons.tail() == Term::NIL
                    })
                    .expect("the list returned by make_list is live in a Y slot")
                    .0;
                let start = (result.tagged_word() & !0b11) as usize;
                assert!(start >= heap.abi.heap as usize);
                assert!(start + 2 * size_of::<u64>() <= htop as usize);
                assert!(htop <= stop);
            })
        })
        .flatten()
        .expect("the child is waiting with its MAIN lock released");
    }
}
