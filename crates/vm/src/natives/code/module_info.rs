//! `erlang:module_info/1,2` of a loaded module: exports, functions, nifs, attributes, compile
//! info and md5 read from the code header.
//!
//! Port of erts/emulator/beam/erl_bif_info.c (get_module_info, module_info_0/1,
//! exported_from_module, functions_in_module, nifs_in_module, attributes_for_module,
//! compilation_info_for_module, md5_of_module), OTP-29.1.1.

use super::{make_list, make_tuple, module_name};
use crate::code_ix::erts_active_code_ix;
use crate::module::{Module, erts_get_module};
use crate::natives::bif::erts_bif_prep_error;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::exc::EXC_BADARG;
use arinsal_term::{HeapFactory, Term, TermBuilder, atoms};

fn info_list(p: &mut crate::CP<'_>, items: impl IntoIterator<Item = Term>) -> Term {
    make_list(p, items)
}

// Port of erts/emulator/beam/erl_bif_info.c (get_module_info, module_info_0/1), OTP-29.1.1.
pub(crate) fn module_info(p: &mut crate::CP<'_>, args: &[Term]) -> Term {
    let ix = erts_active_code_ix();
    let Some(name) = args[0].as_atom() else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let Some(instance) = erts_get_module(&name, ix).and_then(Module::curr) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let code = instance;
    let value = |field: &str, p: &mut crate::CP<'_>| -> Term {
        match field {
            "module" => args[0],
            "exports" => {
                // Port of erts/emulator/beam/erl_bif_info.c:5825 (exported_from_module),
                // OTP-29.1.1. The export index is walked from 0 and consed, which is
                // reverse insertion order. The error-handler trampoline marks unresolved imports.
                let mut exports = Vec::new();
                for export in crate::export::exports_of(name, ix).rev() {
                    if crate::export::is_export_trampoline_active(export, ix)
                        && export.trampoline_op() == arinsal_term::OP_CALL_ERROR_HANDLER
                    {
                        continue;
                    }
                    exports.push(make_tuple(
                        p,
                        &[
                            Term::atom(export.function()),
                            Term::small(i64::from(export.arity())).unwrap(),
                        ],
                    ));
                }
                info_list(p, exports)
            }
            "functions" => {
                // Port of erts/emulator/beam/erl_bif_info.c:5735 (functions_in_module),
                // OTP-29.1.1. The code header is walked from the end and consed, which
                // is func_info order.
                let hdr = code.code_hdr();
                let num_functions = crate::code_ix::raw::code_header_num_functions(hdr);
                let mut functions = Vec::with_capacity(num_functions);
                for i in 0..num_functions {
                    let mfa = crate::code_ix::raw::code_header_function_mfa(hdr, i);
                    // A function named `[]` is a stub for a BIF that is ignored.
                    if mfa.function.is_atom() {
                        functions.push(make_tuple(
                            p,
                            &[mfa.function, Term::small(mfa.arity as i64).unwrap()],
                        ));
                    }
                }
                info_list(p, functions)
            }
            // Port of erts/emulator/beam/erl_bif_info.c:5772-5805 (nifs_in_module), OTP-29.1.1.
            "nifs" => {
                let mut nifs = Vec::new();
                // `erts_nif_get_funcs(mod->curr.nif)`: the functions of the library entry.
                if let Some(functions) = crate::natives::nif::instance_nif_functions(instance) {
                    for (function, arity) in functions {
                        nifs.push(make_tuple(
                            p,
                            &[
                                crate::atom_cache::put(&function),
                                Term::small(i64::from(arity)).unwrap(),
                            ],
                        ));
                    }
                }
                info_list(p, nifs)
            }
            "native" => Term::atom(atoms::FALSE),
            // Port of erts/emulator/beam/erl_bif_info.c:5817-5823 (native_addresses), OTP-29.1.1.
            "native_addresses" => info_list(p, []),
            // Port of erts/emulator/beam/erl_bif_info.c:5866 (attributes_for_module)
            // and :5889 (compilation_info_for_module), OTP-29.1.1.
            "attributes" | "compile" => {
                let chunks = crate::code_ix::raw::code_header_chunks(code.code_hdr());
                let chunk = if field == "attributes" {
                    chunks.attr
                } else {
                    chunks.compile
                };
                let Some((ext, size_on_heap)) = chunk else {
                    return Term::NIL;
                };
                let Some(body) = ext.strip_prefix(&[131]) else {
                    return erts_bif_prep_error(p, EXC_BADARG);
                };
                // `beam_load_finish_emit` ran `erts_decode_ext_size` on `ext` and stored
                // `size_on_heap` in the code header, rejecting any invalid chunk at load.
                let body = arinsal_external::external_dec_size::ValidatedBytes::of(
                    Some(arinsal_term::dist_ext::B2tValidation::new(body)),
                    body,
                )
                .expect("chunk validated at load");
                let result = {
                    let mut factory = HeapFactory::proc_prealloc_init(p.heap_mut(), size_on_heap);
                    let result =
                        arinsal_external::external_dec_term::erts_decode_ext(&mut factory, body, 0);
                    factory.erts_factory_close();
                    result.map(|(term, _)| term)
                };
                result.unwrap_or_else(|| erts_bif_prep_error(p, EXC_BADARG))
            }
            // Port of erts/emulator/beam/erl_bif_info.c:5913 (md5_of_module), OTP-29.1.1.
            "md5" => {
                let chunks = crate::code_ix::raw::code_header_chunks(code.code_hdr());
                TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
                    .new_binary_from_data(chunks.md5)
            }
            _ => erts_bif_prep_error(p, EXC_BADARG),
        }
    };
    if args.len() == 2 {
        let Some(field) = module_name(args[1]) else {
            return erts_bif_prep_error(p, EXC_BADARG);
        };
        return value(&field, p);
    }
    let mut pairs = Vec::new();
    // Port of erts/emulator/beam/erl_bif_info.c:5947 (module_info_0), OTP-29.1.1.
    for field in ["module", "exports", "attributes", "compile", "md5"] {
        let field_value = value(field, p);
        if field_value == Term::NON_VALUE {
            return field_value;
        }
        pairs.push(make_tuple(p, &[crate::atom_cache::put(field), field_value]));
    }
    info_list(p, pairs)
}
