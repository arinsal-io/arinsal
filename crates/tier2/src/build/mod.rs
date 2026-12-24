//! Beyond erts: builds the value-level SSA IR ([`arinsal_opt_ir::FunctionIr`]) from a function
//! image's specific instructions (`ModuleImage::function_ops`).
//!
//! Two-pass construction:
//! 1. Decode specific instructions (normalizing x86_64/aarch64 opcode variants and massaged
//!    `ArgVal` operands), build the basic-block CFG and reverse post-order, detect self
//!    tail-call loops and intra-function loop headers, and compute exact backward liveness.
//! 2. Forward pass in RPO (V8 Maglev / Graal BytecodeParser style): maintain the abstract
//!    register state (`X`, `Y`, `F`), materialize SSA phis at merges and loop headers, and
//!    place [`arinsal_opt_ir::ReexecPoint`]s ONLY at region entry, loop headers, immediately
//!    after impure instructions, and at merges whose incoming paths saw different side effects.
//!    Pure ops and guards attach the nearest dominating [`arinsal_opt_ir::ReexecId`] with exact
//!    `FCALLS` correction.
// Anchors: Graal `C/nodes/StateSplit.java:32-51` and `C/nodes/FrameState.java:70-76`;
// V8 `maglev-graph-builder.cc`; OTP `lib/compiler/src/beam_ssa.erl` re-execution semantics.

#![allow(non_upper_case_globals)]

mod cfg;
mod decode;
mod error;
mod ssa;

// The region lowering sizes its heap bytes with the decoder's erts size.
pub(crate) use decode::{arith_operand_args, extracted_bitstring_size};
pub use error::BuildError;

use crate::facts::FactStats;
use crate::image::{ImageOp, ModuleImage};
use arinsal_beamops::beam_opcodes::{
    op_aligned_label_Lt, op_executable_line_II, op_i_breakpoint_trampoline, op_i_debug_line_IIt,
    op_i_func_info_IaaI, op_i_lambda_trampoline_FfWW, op_i_line_breakpoint_trampoline,
    op_i_nif_padding, op_i_test_yield, op_int_code_end, op_label_L, op_line_I, op_nif_start,
};
use arinsal_opt_ir::{FunctionIr, REGS};
use std::borrow::Borrow;
use std::collections::HashMap;

/// Precomputed `(entry_label -> arity)` map for a [`ModuleImage`], so building every function
/// in a module runs in linear time, and the function of each local entry label for walking the
/// module's local call graph.
#[derive(Clone, Debug)]
pub struct ModuleIndex {
    local_arities: HashMap<u32, u16>,
    /// The function (index in [`ModuleImage::functions`]) of each local entry label.
    functions: HashMap<u32, usize>,
}

impl ModuleIndex {
    /// Indexes every local function's entry label and arity, which the replay read from the
    /// generic code of every function of `image`.
    pub fn new(image: &ModuleImage) -> Self {
        let count = image.functions.len();
        let mut local_arities = HashMap::with_capacity(count);
        let mut functions = HashMap::with_capacity(count);
        for (index, function) in image.functions.iter().enumerate() {
            local_arities.insert(function.entry_label, function.arity);
            functions.insert(function.entry_label, index);
        }
        Self {
            local_arities,
            functions,
        }
    }

    /// The targets of `entry`'s local tail calls that reach `entry` back over the module's
    /// local calls (`i_call`, `i_call_only`, `i_call_last`, `move_call_last`): the back edges
    /// of a recursion that runs through several functions (each iteration enters the next
    /// function at its entry).
    fn recursive_tail_targets(&self, image: &ModuleImage, entry: u32) -> Vec<u32> {
        let Some(&function) = self.functions.get(&entry) else {
            return Vec::new();
        };
        image.functions[function]
            .local_calls
            .iter()
            .copied()
            .filter(|&target| target != entry && self.reaches(image, target, entry))
            .collect()
    }

    /// Whether the local calls lead from the function at entry label `from` to `to`.
    fn reaches(&self, image: &ModuleImage, from: u32, to: u32) -> bool {
        let mut visited = vec![false; image.functions.len()];
        let mut pending = vec![from];
        while let Some(label) = pending.pop() {
            if label == to {
                return true;
            }
            // Calls to labels that are no local function's entry are not edges.
            let Some(&function) = self.functions.get(&label) else {
                continue;
            };
            if !std::mem::replace(&mut visited[function], true) {
                pending.extend(&image.functions[function].local_calls);
            }
        }
        false
    }

    /// Builds the SSA IR with re-execution points and type-fact optimization for function
    /// `func_index` of `image`.
    pub fn build_function(
        &self,
        image: &ModuleImage,
        func_index: usize,
    ) -> Result<FunctionIr, BuildError> {
        self.build_function_with_stats(image, func_index)
            .map(|(ir, _)| ir)
    }

    /// Builds the SSA IR and returns both the [`FunctionIr`] and its [`FactStats`].
    pub fn build_function_with_stats(
        &self,
        image: &ModuleImage,
        func_index: usize,
    ) -> Result<(FunctionIr, FactStats), BuildError> {
        let ops = image.function_ops(func_index);
        build_ops(ops, self, image)
    }

    /// The IR of function `func_index` before the passes: what the IR interpreter compares the
    /// output of every pass with.
    #[cfg(test)]
    pub(crate) fn build_unoptimized(
        &self,
        image: &ModuleImage,
        func_index: usize,
    ) -> Result<FunctionIr, BuildError> {
        build_unoptimized(image.function_ops(func_index), self, image).map(|(ir, ..)| ir)
    }
}

/// Builds the SSA IR with re-execution points for function `func_index` of `image`.
pub fn build_function(image: &ModuleImage, func_index: usize) -> Result<FunctionIr, BuildError> {
    ModuleIndex::new(image).build_function(image, func_index)
}

/// Builds the SSA IR and returns [`FactStats`] for function `func_index` of `image`.
pub fn build_function_with_stats(
    image: &ModuleImage,
    func_index: usize,
) -> Result<(FunctionIr, FactStats), BuildError> {
    ModuleIndex::new(image).build_function_with_stats(image, func_index)
}

fn build_ops(
    ops: &[ImageOp],
    index: &ModuleIndex,
    image: &ModuleImage,
) -> Result<(FunctionIr, FactStats), BuildError> {
    let (func, stats, hints) = build_unoptimized(ops, index, image)?;
    Ok(ssa::finish_ssa(func, stats, &hints, image))
}

/// The SSA IR as the baseline code reads, before any pass runs over it.
fn build_unoptimized(
    ops: &[ImageOp],
    index: &ModuleIndex,
    image: &ModuleImage,
) -> Result<(FunctionIr, FactStats, Vec<crate::facts::OperandHint>), BuildError> {
    let mut hdr = parse_header(ops)?;
    hdr.recursive_tail_targets = index.recursive_tail_targets(image, hdr.entry_label);
    // `call_ext_only`/`call_ext_last` naming this function: a self tail call through its export.
    hdr.self_import = (0..image.import_names.len())
        .find(|&k| {
            image.import_names[k] == (hdr.module, hdr.function)
                && image.import_arities[k] == hdr.arity
        })
        .map(|k| k as u32);
    let body_ops = &ops[hdr.body_start..hdr.body_end];
    let decoded = decode::decode_body(body_ops, &index.local_arities, image)?;
    if decoded.is_empty() {
        return Err(BuildError::MalformedHeader);
    }
    let cfg = cfg::build_cfg(&decoded, &hdr)?;
    ssa::build_ssa(&hdr, &decoded, &cfg, image)
}

struct FuncHeader {
    pub func_label: u32,
    pub entry_label: u32,
    pub module: u64,
    pub function: u64,
    pub arity: u16,
    pub yield_pc: Option<u32>,
    /// Import table index of this function's own `{M, F, A}`, if the module imports itself.
    pub self_import: Option<u32>,
    /// Local tail-call targets that reach this function back ([`ModuleIndex`]).
    pub recursive_tail_targets: Vec<u32>,
    pub body_start: usize,
    pub body_end: usize,
}

fn parse_entry(
    ops: &mut impl Iterator<Item = impl Borrow<ImageOp>>,
) -> Result<FuncHeader, BuildError> {
    let info = ops
        .find(|op| op.borrow().specific == op_i_func_info_IaaI)
        .ok_or(BuildError::MalformedHeader)?;
    let info = info.borrow();
    if info.args.len() < 4 {
        return Err(BuildError::MalformedHeader);
    }
    let func_label = info.args[0].val as u32;
    let module = info.args[1].val;
    let function = info.args[2].val;
    let arity_u64 = info.args[3].val;
    if arity_u64 >= REGS {
        return Err(BuildError::TooManyRegs);
    }
    let arity = arity_u64 as u16;

    // Entry label follows `i_func_info`.
    let entry_op = ops.next().ok_or(BuildError::MalformedHeader)?;
    let entry_op = entry_op.borrow();
    let entry_label = if entry_op.specific == op_aligned_label_Lt || entry_op.specific == op_label_L
    {
        entry_op.args[0].val as u32
    } else {
        return Err(BuildError::MalformedHeader);
    };

    Ok(FuncHeader {
        func_label,
        entry_label,
        module,
        function,
        arity,
        yield_pc: None,
        self_import: None,
        recursive_tail_targets: Vec::new(),
        body_start: 0,
        body_end: 0,
    })
}

fn parse_header(ops: &[ImageOp]) -> Result<FuncHeader, BuildError> {
    let mut iter = ops.iter();
    let mut entry = parse_entry(&mut iter)?;
    let mut cursor = ops.len() - iter.len();

    // Consume prologue ops (`i_breakpoint_trampoline`, `line`, `i_test_yield`, `nif_start`).
    while let Some(op) = ops.get(cursor) {
        match op.specific {
            op_i_breakpoint_trampoline
            | op_line_I
            | op_executable_line_II
            | op_i_debug_line_IIt
            | op_i_line_breakpoint_trampoline
            | op_nif_start => {
                cursor += 1;
            }
            op_i_test_yield => {
                entry.yield_pc = Some(op.code.start);
                cursor += 1;
            }
            _ => break,
        }
    }

    // Stop before unreachable trailer ops emitted by `func_end` or `int_code_end`.
    entry.body_start = cursor;
    entry.body_end = cursor
        + ops[cursor..]
            .iter()
            .position(|op| is_trailer_op(op.specific))
            .unwrap_or(ops.len() - cursor);
    Ok(entry)
}

fn is_trailer_op(specific: u16) -> bool {
    matches!(
        specific,
        op_i_nif_padding | op_i_lambda_trampoline_FfWW | op_int_code_end
    )
}

#[cfg(test)]
mod tests {
    use super::ModuleIndex;
    use crate::image::{ImageFunction, ModuleImage};

    #[test]
    fn tail_calls_that_reach_the_caller_back_are_recursive() {
        // A chain 0 -> 1 -> ... -> 2999 (no recursion), a cycle 5000 -> 5001 -> 5002 -> 5000,
        // 6000 calling itself and a label outside the module.
        let mut calls: Vec<(u32, Vec<u32>)> = (0..3000).map(|f| (f, vec![f + 1])).collect();
        calls.push((3000, vec![]));
        calls.push((5000, vec![5001]));
        calls.push((5001, vec![5002, 0]));
        calls.push((5002, vec![5000]));
        calls.push((6000, vec![6000, 9999]));
        let image = ModuleImage {
            functions: calls
                .into_iter()
                .map(|(entry_label, local_calls)| ImageFunction {
                    entry_label,
                    local_calls,
                    ..ImageFunction::default()
                })
                .collect(),
            ..ModuleImage::default()
        };
        let index = ModuleIndex::new(&image);
        let targets = |entry| index.recursive_tail_targets(&image, entry);
        assert!((0..3000).all(|f| targets(f).is_empty()));
        assert_eq!(targets(5000), [5001]);
        assert_eq!(targets(5001), [5002]);
        assert_eq!(targets(5002), [5000]);
        assert!(targets(6000).is_empty());
    }
}
