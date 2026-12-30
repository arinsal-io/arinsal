//! Random programs in every kind of call trace, as erl runs them: values, trace events in their
//! order, counters, reductions, collections and heap sizes. What a traced call puts on the heap
//! and the stack of the process is part of its behaviour: it decides when the process collects.

use arinsal_etf::OwnedTerm;
use std::fmt::Write as _;

struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) % n
    }

    /// A term of the variables, at most one of them, so that terms grow by a step at a time.
    fn term(&mut self, arity: u64) -> String {
        let variable = match self.below(arity) {
            0 => "N".to_owned(),
            n => format!("A{n}"),
        };
        match self.below(7) {
            0 => format!("{{{variable}, N}}"),
            1 => format!("[N | {variable}]"),
            2 => format!("{{ok, {variable}, N, N}}"),
            3 => format!("[{variable}, N]"),
            4 => format!("{}", self.below(1 << 40)),
            _ => variable,
        }
    }

    /// A call with the first argument `first`: one in three is an external call.
    fn call(&mut self, arities: &[u64], from: u64, first: &str) -> String {
        let function = self.below(arities.len() as u64);
        let module = if self.below(3) == 0 { "?MODULE:" } else { "" };
        let mut call = format!("{module}f{function}({first}");
        for _ in 1..arities[function as usize] {
            let term = self.term(from);
            write!(call, ", {term}").unwrap();
        }
        call + ")"
    }
}

/// A module of functions that call each other with a smaller first argument, down to 0: tail
/// calls, calls with a frame, funs, a BIF and `lists` that call back, and exceptions.
fn program(name: &str, seed: u64) -> String {
    let random = &mut Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let count = 4 + random.below(8);
    let arities: Vec<u64> = (0..count).map(|_| 1 + random.below(7)).collect();
    let mut source = format!("-module({name}).\n-compile([export_all, nowarn_export_all]).\n");
    let call = random.call(&arities, 1, "N");
    writeln!(source, "main(N) ->\n    {call}.").unwrap();
    for (function, &arity) in arities.iter().enumerate() {
        let parameters: String = (1..arity).map(|n| format!(", A{n}")).collect();
        let last = random.term(arity);
        writeln!(
            source,
            "f{function}(N{parameters}) when N =< 0 ->\n    {last};"
        )
        .unwrap();
        if random.below(4) == 0 {
            let (rest, term) = (random.below(9), random.term(arity));
            let class = ["throw", "error", "exit"][random.below(3) as usize];
            writeln!(
                source,
                "f{function}(N{parameters}) when N rem 9 =:= {rest} ->\n    erlang:{class}({term});"
            )
            .unwrap();
        }
        writeln!(source, "f{function}(N{parameters}) ->").unwrap();
        let (half, third, less) = ("N div 2", "N div 3", "N - 1");
        match random.below(8) {
            0 | 1 => writeln!(source, "    {}.", random.call(&arities, arity, less)),
            2 => writeln!(
                source,
                "    X = {},\n    Y = {},\n    {{X, erlang:phash2(Y), {}}}.",
                random.call(&arities, arity, half),
                random.call(&arities, arity, third),
                random.term(arity),
            ),
            3 => writeln!(
                source,
                "    X = {},\n    [X | {}].",
                random.term(arity),
                random.call(&arities, arity, less),
            ),
            4 => writeln!(
                source,
                "    F = fun(Z) -> [Z | {}] end,\n    F({}).",
                random.call(&arities, arity, half),
                random.term(arity),
            ),
            5 => writeln!(
                source,
                "    X = lists:foldl(fun(E, Acc) -> {{E, Acc}} end, N, [N, N]),\n    \
                 case {} of\n        [] -> X;\n        Y -> {{X, Y}}\n    end.",
                random.call(&arities, arity, third),
            ),
            _ => writeln!(
                source,
                "    try {} of\n        X -> {{X, N}}\n    catch\n        C:R -> {{C, R, {}}}\n    end.",
                random.call(&arities, arity, less),
                random.call(&arities, arity, half),
            ),
        }
        .unwrap();
    }
    source
}

/// Takes the stacks, the last element of what each mode says, out of `{Module, N, Modes}`: those
/// of `stacktrace` and those of `stacktrace_alone`.
fn take_stacks(run: &mut OwnedTerm) -> [OwnedTerm; 2] {
    let OwnedTerm::Tuple(run) = run else {
        panic!("not a run: {run:?}");
    };
    let OwnedTerm::List { elems: modes, .. } = &mut run[2] else {
        panic!("no modes: {run:?}");
    };
    let mut stacks = [OwnedTerm::Nil, OwnedTerm::Nil];
    for mode in modes {
        let OwnedTerm::Tuple(mode) = mode else {
            panic!("not a mode: {mode:?}");
        };
        let [OwnedTerm::Atom(name), OwnedTerm::Tuple(result)] = &mut mode[..] else {
            panic!("no result: {mode:?}");
        };
        let taken = result.pop().expect("stacks");
        match name.as_str() {
            "stacktrace" => stacks[0] = taken,
            "stacktrace_alone" => stacks[1] = taken,
            _ => assert_eq!(taken, OwnedTerm::Nil, "{name}"),
        }
    }
    stacks
}

/// Runs `programs` on erl and on Arinsal, both started with `flags`. These have `+S 1`: an event
/// for a tracer whose lock is taken waits with the traced process, which pays a reduction for it
/// when its time slice ends, so with more schedulers reductions differ from run to run, in erl too.
#[track_caller]
fn compare_programs(programs: std::ops::RangeInclusive<u64>, flags: &[&str]) {
    let arinsal = crate::common::arinsal_binary()
        .expect("arinsal CLI not built; run `cargo build -p arinsal_erl_main`");
    let mut sources = vec![(
        "traced_programs".to_owned(),
        include_str!("../fixtures/traced_programs.erl").to_owned(),
    )];
    for seed in programs.clone() {
        let name = format!("traced_program_{seed}");
        let source = program(&name, seed);
        sources.push((name, source));
    }
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "traced-programs-{}-{}",
        std::process::id(),
        programs.start()
    ));
    std::fs::create_dir_all(&dir).expect("create the code directory");
    for (name, source) in &sources {
        let beam = crate::common::erl_beam(name, source).expect("erlc");
        std::fs::write(dir.join(format!("{name}.beam")), beam).expect("write beam");
    }
    let names: Vec<&str> = sources[1..].iter().map(|(name, _)| name.as_str()).collect();
    let expr = format!(
        "[{{M, N, traced_programs:run(M, N)}} || M <- [{}], N <- [5, 60, 300, 2000]]",
        names.join(", ")
    );
    let run = |program: &std::path::Path| {
        let results = crate::common::eval_once(program, flags, &dir, &expr);
        match &results {
            Some(OwnedTerm::List { elems, .. }) => elems.clone(),
            _ => panic!("{} {flags:?} {expr}: {results:?}", program.display()),
        }
    };
    let (mut erl, mut arinsal) = (run(std::path::Path::new("erl")), run(&arinsal));
    assert_eq!(erl.len(), 4 * names.len());
    assert_eq!(erl.len(), arinsal.len());
    let mut runs_with_extra_entries = 0;
    for (index, (erl, arinsal)) in erl.iter_mut().zip(&mut arinsal).enumerate() {
        let (_, source) = &sources[1 + index / 4];
        let [erl_traced, erl_alone] = take_stacks(erl);
        // A trace frame keeps the traced function in the form of a return address, of which erl
        // 29.1.1 makes an entry (`gather_stacktrace`), and behind it the caller stands again. On
        // Arinsal a stack is the same with trace frames on it and without them.
        similar_asserts::assert_eq!(
            erl: [&erl_alone; 2],
            arinsal: take_stacks(arinsal).each_ref(),
            "{flags:?}\n{source}"
        );
        runs_with_extra_entries += usize::from(erl_traced != erl_alone);
        similar_asserts::assert_eq!(erl: erl, arinsal: arinsal, "{flags:?}\n{source}");
    }
    assert_ne!(runs_with_extra_entries, 0, "erl has it right");
    std::fs::remove_dir_all(&dir).expect("remove the code directory");
}

#[test]
fn random_programs_traced_as_erl_1() {
    compare_programs(1..=20, &["+S", "1"]);
}

#[test]
fn random_programs_traced_as_erl_2() {
    compare_programs(21..=40, &["+S", "1"]);
}

/// Trace frames hold a frame pointer as well.
#[test]
fn random_programs_with_frame_pointers_traced_as_erl() {
    compare_programs(41..=48, &["+S", "1", "+JPperf", "fp"]);
}
