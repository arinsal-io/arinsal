//! Local closures, export funs, and dynamic calls.

#[cfg(test)]
mod tests {
    use arinsal_difftest::{CallResult, RefErl};
    use arinsal_etf::OwnedTerm;
    use arinsal_term::Term;
    use similar_asserts::assert_eq;

    #[test]
    fn make_fun_keeps_arguments_live_under_gc_pressure() {
        const MODULE: &str = "vm_make_fun_gc_pressure";
        const SOURCE: &str = r#"
            -module(vm_make_fun_gc_pressure).
            -export([run/2]).
            run(A, B) ->
                Pid = self(),
                Tracer = spawn(fun() -> checked_gc(Pid) end),
                1 = erlang:trace(Pid, true, [garbage_collection, {tracer, Tracer}]),
                Entries = build(256, A, B, []),
                1 = erlang:trace(Pid, false, [garbage_collection]),
                Tracer ! check,
                receive {Tracer, true} -> ok; {Tracer, false} -> error(no_collection) end,
                [{X, Y, F()} || {X, Y, F} <- Entries].
            checked_gc(Pid) ->
                receive check -> ok end,
                Ref = erlang:trace_delivered(Pid),
                Collected = receive
                    {trace, Pid, Tag, _} when Tag =:= gc_minor_end; Tag =:= gc_major_end -> true;
                    {trace_delivered, Pid, Ref} -> false
                end,
                Pid ! {self(), Collected}.
            build(0, _, _, Acc) -> Acc;
            build(N, A, B, Acc) ->
                F = fun() -> N end,
                build(N - 1, A, B, [{A, B, F} | Acc]).
        "#;
        let reference = RefErl::start().expect("the regression test requires the reference erl");
        let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
        reference.load(MODULE, &beam).unwrap();
        let CallResult::Ok(expected) =
            reference.call(MODULE, "run", &[OwnedTerm::Int(17), OwnedTerm::Int(29)])
        else {
            panic!("reference run must collect and return all closures' results");
        };
        drop(reference);
        let mut vm = crate::boot::test_node();
        crate::fixture_code::load(&mut vm, &beam).unwrap();
        let args = [Term::small(17).unwrap(), Term::small(29).unwrap()];
        let result = vm.eval_scheduled(MODULE, "run", &args, 1).unwrap();
        assert_eq!(result.term, expected);
    }
}
