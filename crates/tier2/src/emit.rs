//! Beyond erts: what a region emitted alone binds against, the installed module instance
//! ([`InstalledModule`]).
// Anchors: erts/emulator/beam/jit/beam_jit_main.cpp (beamasm_emit_call_nif: single-function
// emission without a code header), OTP-29.1.1.

use std::collections::HashMap;

/// Installed addresses and tables of a loaded module instance, used to resolve external
/// labels, literals, imports, lambdas, strings and catch tags when emitting one function.
#[derive(Clone, Debug)]
pub struct InstalledModule {
    /// Executable address of the installed `BeamCodeHeader`.
    pub code_hdr: usize,
    /// Total byte length of the installed module image (`code_hdr`..`code_hdr + code_length`).
    pub code_length: usize,
    /// Executable address of every bound BEAM label (`code_hdr + offset`).
    pub labels: HashMap<u32, usize>,
    /// Executable address of every lambda trampoline (`code_hdr + offset`).
    pub lambda_trampolines: Vec<Option<usize>>,
    /// Installed moved literal `Eterm` for every literal index referenced by the module.
    pub literals: HashMap<i64, u64>,
    /// Installed `&'static ExportEntry` pointer for each import index.
    pub imports: Vec<usize>,
    /// Installed `&'static FunEntry` pointer for each lambda index.
    pub lambdas: Vec<usize>,
    /// Installed `rodata("str")` address (0 if the module has no string patches).
    pub string_table: usize,
    /// Installed `(handler_pc, catch_term)` pairs in module emission order.
    pub catches: Vec<(usize, u32)>,
}
