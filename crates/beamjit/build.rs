use arinsal_beamops::opc_generics;
use std::{collections::BTreeMap, env, fs, path::PathBuf};

/// The arm module assembler driver still dispatches through its `EmitterKind` table
/// (`src/arm/mod.rs`); x86 dispatches through the generated `beamasm_emit!` and needs nothing
/// from here.
fn main() {
    println!("cargo:rerun-if-changed=src/arm/mod.rs");
    if env::var("CARGO_CFG_TARGET_ARCH").as_deref() != Ok("aarch64") {
        return;
    }
    let source = fs::read_to_string("src/arm/mod.rs").expect("beamjit arm source");
    let emitters = parse_emitters(&source);
    let emitter_ids = parse_emitter_ids(&source);
    let mut generated =
        String::from("const fn emitter_from_id(id: u8) -> EmitterKind {\n    match id {\n");
    for (emitter, id) in &emitter_ids {
        generated.push_str(&format!("        {id} => EmitterKind::{emitter},\n"));
    }
    generated.push_str("        _ => panic!(\"invalid generated emitter id\"),\n    }\n}\n\n");
    generated.push_str(
        "fn dispatch_specific_op(\n\
            specific: u16,\n\
            assembler: &mut BeamModuleAssembler,\n\
            op: &OpView<'_>,\n\
            state: &beamops::LoaderState<'_>,\n\
            env: &impl ModuleEnv,\n\
            function: &str,\n\
            arity: u8,\n\
        ) -> Result<(), EmitError> {\n\
            match specific {\n",
    );

    // This script runs on the host: the tables are the target's (`jit/arm`), not those the
    // build-dependency was built for.
    let opc = opc_generics("arm").expect("arm opc[]");
    for (specific, &(generic_name, generic_op)) in opc.iter().enumerate() {
        let Some(emitter) = emitters.get(generic_name) else {
            continue;
        };
        let Some(emitter_id) = emitter_ids.get(emitter) else {
            panic!("unknown emitter kind {emitter}");
        };
        generated.push_str(&format!(
            "                {specific} => emit_op::<{}, {emitter_id}>(assembler, op, state, env, function, arity),\n",
            generic_op
        ));
    }
    generated.push_str(
        "                _ => Err(EmitError::Operand(format!(\"no emitter for operation {}\", op.name()))),\n\
            }\n\
        }\n",
    );
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    fs::write(out.join("arm_specific_dispatch.rs"), generated).expect("specific dispatch");
}

fn parse_emitter_ids(source: &str) -> BTreeMap<String, u8> {
    let block = source
        .split_once("enum EmitterKind {")
        .and_then(|(_, rest)| rest.split_once('}').map(|(block, _)| block))
        .expect("EmitterKind enum");
    block
        .lines()
        .filter_map(|line| {
            let variant = line.trim().strip_suffix(',')?.trim();
            if variant.is_empty() || variant.starts_with("//") {
                return None;
            }
            Some(variant.to_owned())
        })
        .enumerate()
        .map(|(id, variant)| (variant, u8::try_from(id).expect("EmitterKind count")))
        .collect()
}

fn parse_emitters(source: &str) -> BTreeMap<String, String> {
    let mut emitters = BTreeMap::new();
    for block in source.split("PortedOp {").skip(1) {
        let block = block.split('}').next().unwrap_or(block);
        let Some(name) = field_string(block, "name:") else {
            continue;
        };
        let Some(emitter) = block
            .split_once("emitter: EmitterKind::")
            .and_then(|(_, rest)| rest.split(|ch: char| !ch.is_ascii_alphanumeric()).next())
        else {
            continue;
        };
        let previous = emitters.insert(name.clone(), emitter.to_owned());
        assert!(
            previous.is_none(),
            "multiple emitters registered for generic operation {name}"
        );
    }
    emitters
}

fn field_string(block: &str, field: &str) -> Option<String> {
    let (_, rest) = block.split_once(field)?;
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('"')?;
    Some(rest.split('"').next()?.to_owned())
}
