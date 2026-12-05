use arinsal_difftest::child::CommandExt as _;
use arinsal_term_test_symbols as _;
use std::sync::OnceLock;

use arinsal_difftest::{CallResult, Error as RefError, RefErl};
use arinsal_etf::OwnedTerm as O;
use arinsal_nif::NifLibrary;
use arinsal_term::{ProcessHeap, Term, from_owned, to_owned};
use similar_asserts::assert_eq;

fn library() -> &'static NifLibrary {
    arinsal_vm::ensure_nif_exports();
    static LIBRARY: OnceLock<NifLibrary> = OnceLock::new();
    LIBRARY.get_or_init(|| {
        arinsal_vm::nif_test_support::start_nif_test_scheduler();
        let image =
            arinsal_nif::static_nif_image(arinsal_nif_socket::prim_net_nif_init(), "prim_net")
                .unwrap();
        let library = image.commit(Term::NIL).unwrap();
        library.commit_standalone_types();
        library
    })
}

fn call(name: &str, args: &[O]) -> O {
    let function = function(name, args.len());
    let mut heap = ProcessHeap::with_words(8192);
    let args: Vec<_> = args
        .iter()
        .map(|arg| from_owned(arg, &mut heap).unwrap())
        .collect();
    let result = function.call(&mut heap, &args);
    assert!(!result.is_non_value(), "prim_net:{name} raised");
    to_owned(result).unwrap()
}

fn raises(name: &str, args: &[O]) -> bool {
    let function = function(name, args.len());
    let mut heap = ProcessHeap::with_words(8192);
    let args: Vec<_> = args
        .iter()
        .map(|arg| from_owned(arg, &mut heap).unwrap())
        .collect();
    function.call(&mut heap, &args).is_non_value()
}

fn function(name: &str, arity: usize) -> &'static arinsal_nif::NifFunction {
    (0..)
        .map_while(|index| library().function(index))
        .find(|function| function.name == name && function.arity as usize == arity)
        .unwrap_or_else(|| panic!("prim_net:{name}/{arity}"))
}

fn reference() -> Option<&'static RefErl> {
    match RefErl::shared() {
        Ok(reference) => Some(reference),
        Err(RefError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("skipping OTP differential: erl or erlc not installed");
            None
        }
        Err(error) => panic!("reference Erlang failed: {error}"),
    }
}

fn expected(reference: &RefErl, name: &str, args: &[O]) -> O {
    match reference.call("net", name, args) {
        CallResult::Ok(value) => value,
        result => panic!("net:{name} returned {result:?}"),
    }
}

fn normalize(value: &O, protocols: &O) -> O {
    match value {
        O::Tuple(values) => O::tuple(
            values
                .iter()
                .map(|value| normalize(value, protocols))
                .collect(),
        ),
        O::List { elems, tail } => O::List {
            elems: elems
                .iter()
                .map(|value| normalize(value, protocols))
                .collect(),
            tail: Box::new(normalize(tail, protocols)),
        },
        O::Map(fields) => {
            let mut fields: Vec<_> = fields
                .iter()
                .map(|(key, value)| {
                    let value = if key == &atom("protocol") {
                        match value {
                            O::Atom(protocol) => protocol_number(protocols, protocol)
                                .map(O::Int)
                                .unwrap_or_else(|| value.clone()),
                            _ => value.clone(),
                        }
                    } else {
                        normalize(value, protocols)
                    };
                    (normalize(key, protocols), value)
                })
                .collect();
            fields.sort_by_key(|(key, _)| format!("{key:?}"));
            O::Map(fields)
        }
        value => value.clone(),
    }
}

fn protocol_number(protocols: &O, protocol: &str) -> Option<i64> {
    let O::Map(entries) = protocols else {
        return None;
    };
    entries.iter().find_map(|(number, names)| {
        let O::Int(number) = number else {
            return None;
        };
        let O::List { elems, tail } = names else {
            return None;
        };
        (tail.as_ref() == &O::Nil && elems.iter().any(|name| name == &O::atom(protocol)))
            .then_some(*number)
    })
}

fn atom(name: &str) -> O {
    O::atom(name)
}

fn remove_field(value: &O, key: &str) -> O {
    match value {
        O::Map(entries) => O::Map(
            entries
                .iter()
                .filter(|(field, _)| field != &atom(key))
                .cloned()
                .collect(),
        ),
        value => value.clone(),
    }
}

#[test]
fn static_entry_has_erts_functions_and_dirty_flags() {
    let image =
        arinsal_nif::static_nif_image(arinsal_nif_socket::prim_net_nif_init(), "prim_net").unwrap();
    let entries: Vec<_> = image
        .functions()
        .iter()
        .map(|function| (function.name.as_str(), function.arity, function.flags))
        .collect();
    assert_eq!(
        entries,
        [
            ("nif_info", 0, 0),
            ("nif_command", 1, 0),
            ("nif_gethostname", 0, 0),
            ("nif_getnameinfo", 2, 0),
            ("nif_getaddrinfo", 3, 0),
            ("nif_getifaddrs", 1, 2),
            ("nif_get_adapters_addresses", 1, 2),
            ("nif_get_if_entry", 1, 2),
            ("nif_get_interface_info", 1, 2),
            ("nif_get_ip_address_table", 1, 2),
            ("nif_getservbyname", 2, 2),
            ("nif_getservbyport", 2, 2),
            ("nif_if_name2index", 1, 0),
            ("nif_if_index2name", 1, 0),
            ("nif_if_names", 0, 0),
        ]
    );
}

#[test]
fn debug_enable_matches_one_shot_otp() {
    if reference().is_none() {
        return;
    }
    let args = [O::Map(vec![
        (atom("command"), atom("debug")),
        (atom("data"), atom("true")),
    ])];
    similar_asserts::assert_eq!(call("nif_command", &args), atom("ok"));

    let output = match arinsal_difftest::child::timeout()
        .args([
            "15",
            "erl",
            "-noshell",
            "-eval",
            "Result=net:debug(true), io:format(\"PRIM_NET_DEBUG_RESULT=~p~n\", [Result]), halt().",
        ])
        .output_polled()
    {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("skipping OTP debug differential: timeout is not installed");
            return;
        }
        Err(error) => panic!("starting timeout erl: {error}"),
    };
    assert!(output.status.success(), "one-shot erl failed: {output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.contains("PRIM_NET_DEBUG_RESULT=ok"),
        "one-shot erl returned no ok result: {text}"
    );
}

#[test]
fn prim_net_matches_otp() {
    let Some(reference) = reference() else {
        return;
    };
    service_and_numeric_nameinfo_match_otp(reference);
    info_and_interface_index_calls_match_otp(reference);
    resolver_and_interface_shapes_match_otp(reference);
    debug_command_matches_otp(reference);
    unix_only_operations_raise_notsup(reference);
}

fn service_and_numeric_nameinfo_match_otp(reference: &RefErl) {
    for (nif_name, name, args, reference_args) in [
        (
            "nif_getservbyname",
            "getservbyname",
            vec![O::charlist("http"), O::charlist("tcp")],
            vec![O::charlist("http"), atom("tcp")],
        ),
        (
            "nif_getservbyport",
            "getservbyport",
            vec![O::Int(80), O::charlist("tcp")],
            vec![O::Int(80), atom("tcp")],
        ),
        (
            "nif_getservbyname",
            "getservbyname",
            vec![O::charlist("http\0ignored"), O::charlist("tcp")],
            vec![O::charlist("http\0ignored"), atom("tcp")],
        ),
        (
            "nif_getnameinfo",
            "getnameinfo",
            vec![
                O::Map(vec![
                    (atom("family"), atom("inet")),
                    (
                        atom("addr"),
                        O::tuple(vec![O::Int(127), O::Int(0), O::Int(0), O::Int(1)]),
                    ),
                    (atom("port"), O::Int(80)),
                ]),
                O::list(vec![atom("numerichost"), atom("numericserv")]),
            ],
            vec![
                O::Map(vec![
                    (atom("family"), atom("inet")),
                    (
                        atom("addr"),
                        O::tuple(vec![O::Int(127), O::Int(0), O::Int(0), O::Int(1)]),
                    ),
                    (atom("port"), O::Int(80)),
                ]),
                O::list(vec![atom("numerichost"), atom("numericserv")]),
            ],
        ),
    ] {
        let actual = call(nif_name, &args);
        let expected = expected(reference, name, &reference_args);
        similar_asserts::assert_eq!(
            normalize(&actual, &O::Nil),
            normalize(&expected, &O::Nil),
            "net:{name}"
        );
    }

    let ipv6 = O::Map(vec![
        (atom("family"), atom("inet6")),
        (
            atom("addr"),
            O::tuple(vec![
                O::Int(0),
                O::Int(0),
                O::Int(0),
                O::Int(0),
                O::Int(0),
                O::Int(0),
                O::Int(0),
                O::Int(1),
            ]),
        ),
        (atom("port"), O::Int(80)),
        (atom("flowinfo"), O::Int(0)),
        (atom("scope_id"), O::Int(0)),
    ]);
    let flags = O::list(vec![atom("numerichost"), atom("numericserv")]);
    let actual = call("nif_getnameinfo", &[ipv6.clone(), flags.clone()]);
    let expected_ipv6 = expected(reference, "getnameinfo", &[ipv6, flags]);
    similar_asserts::assert_eq!(actual, expected_ipv6, "IPv6 numeric nameinfo");

    for address in [
        O::Map(vec![
            (atom("family"), atom("local")),
            (atom("path"), O::Binary(b"/tmp/prim-net.sock".to_vec())),
        ]),
        O::Map(vec![
            // Numeric AF_UNSPEC reaches the same C native-address decoder without relying on
            // prim_socket's separate load callback to intern the `unspec` atom.
            (atom("family"), O::Int(0)),
            (atom("addr"), O::Binary(vec![])),
        ]),
        O::Map(vec![
            (atom("family"), O::Int(1234)),
            (atom("addr"), O::Binary(vec![1, 2])),
        ]),
    ] {
        let args = [address, atom("undefined")];
        let actual = call("nif_getnameinfo", &args);
        let expected = expected(reference, "getnameinfo", &args);
        similar_asserts::assert_eq!(actual, expected, "nameinfo address form");
    }
}

fn info_and_interface_index_calls_match_otp(reference: &RefErl) {
    let info = call("nif_info", &[]);
    let expected_info = remove_field(&expected(reference, "info", &[]), "load_nif_result");
    similar_asserts::assert_eq!(
        normalize(&info, &O::Nil),
        normalize(&expected_info, &O::Nil)
    );

    let names = call("nif_if_names", &[]);
    let O::Tuple(result) = &names else {
        panic!("expected {{ok, names}}")
    };
    let O::List { elems, .. } = &result[1] else {
        panic!("expected an interface list")
    };
    let O::Tuple(first) = elems.first().expect("at least one interface") else {
        panic!("expected {{index, name}}")
    };
    let (index, name) = (first[0].clone(), first[1].clone());
    let actual_index = call("nif_if_name2index", std::slice::from_ref(&name));
    let expected_index = expected(reference, "if_name2index", std::slice::from_ref(&name));
    similar_asserts::assert_eq!(actual_index, expected_index);
    let actual_name = call("nif_if_index2name", std::slice::from_ref(&index));
    let expected_name = expected(reference, "if_index2name", std::slice::from_ref(&index));
    similar_asserts::assert_eq!(actual_name, expected_name);
}

fn resolver_and_interface_shapes_match_otp(reference: &RefErl) {
    let protocols = match reference.call("prim_socket", "p_get", &[atom("protocols")]) {
        CallResult::Ok(protocols) => protocols,
        result => panic!("prim_socket:p_get(protocols) returned {result:?}"),
    };
    for host in ["localhost", "127.0.0.1", "::1", "127.0.0.1\0ignored"] {
        let args = vec![O::charlist(host), atom("undefined"), O::Map(vec![])];
        let actual = call("nif_getaddrinfo", &args);
        let expected = expected(reference, "getaddrinfo", &args[..2]);
        similar_asserts::assert_eq!(
            normalize(&actual, &protocols),
            normalize(&expected, &protocols),
            "host {host}"
        );
    }
    for (nif_name, name, actual_args, reference_args) in [
        ("nif_gethostname", "gethostname", vec![], vec![]),
        (
            "nif_getifaddrs",
            "getifaddrs",
            vec![O::Map(vec![])],
            vec![atom("all")],
        ),
        ("nif_if_names", "if_names", vec![], vec![]),
    ] {
        let actual = call(nif_name, &actual_args);
        let expected = expected(reference, name, &reference_args);
        similar_asserts::assert_eq!(
            normalize(&actual, &protocols),
            normalize(&expected, &protocols),
            "net:{name}"
        );
    }

    let namespace = O::charlist("/arinsal/no-such-network-namespace");
    let extra = O::Map(vec![(atom("netns"), namespace)]);
    let actual = call("nif_getifaddrs", std::slice::from_ref(&extra));
    let expected = match reference.call("prim_net", "getifaddrs", &[extra]) {
        CallResult::Ok(value) => value,
        result => panic!("prim_net:getifaddrs returned {result:?}"),
    };
    // Without HAVE_SETNS (Darwin) erts ignores netns and returns the interfaces, so the
    // maps are compared after normalizing like the calls above.
    similar_asserts::assert_eq!(
        normalize(&actual, &protocols),
        normalize(&expected, &protocols)
    );
}

fn debug_command_matches_otp(reference: &RefErl) {
    let args = vec![O::Map(vec![
        (atom("command"), atom("debug")),
        (atom("data"), atom("false")),
    ])];
    let actual = call("nif_command", &args);
    let expected = expected(reference, "debug", &[atom("false")]);
    similar_asserts::assert_eq!(actual, expected);
}

fn unix_only_operations_raise_notsup(reference: &RefErl) {
    for (nif_name, function_name) in [
        ("nif_get_adapters_addresses", "get_adapters_addresses"),
        ("nif_get_if_entry", "get_if_entry"),
        ("nif_get_interface_info", "get_interface_info"),
        ("nif_get_ip_address_table", "get_ip_address_table"),
    ] {
        let args = [O::Map(vec![])];
        assert!(raises(nif_name, &args), "prim_net:{nif_name} did not raise");
        assert!(matches!(
            reference.call("prim_net", function_name, &args),
            CallResult::Exception { class, reason, .. }
                if class == "error" && reason == atom("notsup")
        ));
    }
}
