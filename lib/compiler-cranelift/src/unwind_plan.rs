//! Which functions of a module take part in unwinding the wasm stack.
//!
//! The host starts an unwind inside an *unwind import*. Every function that
//! is on the wasm stack at that moment has to save its frame. This module
//! finds the functions that can be on the stack then, so that only they are
//! instrumented.
//!
//! A call may come back with the stack unwinding when it is
//!
//! - a call of an unwind import,
//! - a call of a local function that makes such a call itself, or
//! - an indirect call, because its target is not known here.

use wasmer_compiler::wasmparser::{AbstractHeapType, Catch, HeapType, Operator, RefType, ValType};
use wasmer_compiler::{FunctionBinaryReader, FunctionBodyData, MiddlewareBinaryReader};
use wasmer_types::entity::{EntityRef, PrimaryMap};
use wasmer_types::{
    FunctionIndex, GlobalIndex, LocalFunctionIndex, ModuleInfo, SignatureIndex, TagIndex, Type,
    UNWIND_FRAME_FLAG_STORE_BOUND, WasmResult, unwind_frame_ident,
};

/// The result of the analysis of one module.
#[derive(Debug)]
pub(crate) struct UnwindPlan {
    /// Tells the frames of this module from the frames of other modules.
    module_tag: u32,
    /// By function index: a call of the function may come back with the stack
    /// unwinding.
    may_unwind: Vec<bool>,
    /// By local function index: a frame of the function may hold a host
    /// pointer.
    host_refs: Vec<bool>,
}

/// What one function body tells the analysis.
#[derive(Debug, Default, PartialEq, Eq)]
struct FunctionSummary {
    /// The functions it calls directly.
    callees: Vec<FunctionIndex>,
    /// Whether it makes an indirect call.
    calls_indirect: bool,
    /// Whether a local or the operand stack may hold a `funcref` or an
    /// `externref`.
    host_refs: bool,
}

impl UnwindPlan {
    /// Analyses `module`. Returns `None` when the module is not to be
    /// instrumented: it is then compiled as before.
    pub(crate) fn analyze(
        module: &ModuleInfo,
        bodies: &PrimaryMap<LocalFunctionIndex, FunctionBodyData<'_>>,
    ) -> WasmResult<Option<Self>> {
        let Some(roots) = module.unwind_imports.as_ref() else {
            return Ok(None);
        };
        let num_functions = module.functions.len();
        let mut may_unwind = vec![false; num_functions];
        let mut work = Vec::new();
        for root in roots {
            if let Some(flag) = may_unwind.get_mut(root.index()) {
                *flag = true;
                work.push(root.index());
            }
        }

        // By callee: the local functions that call it directly.
        let mut callers: Vec<Vec<usize>> = vec![Vec::new(); num_functions];
        let mut host_refs = Vec::with_capacity(bodies.len());
        for (local_index, body) in bodies.iter() {
            let func_index = module.func_index(local_index);
            let summary = summarize(module, func_index, body)?;
            host_refs.push(summary.host_refs);
            for callee in summary.callees {
                if let Some(list) = callers.get_mut(callee.index()) {
                    list.push(func_index.index());
                }
            }
            if summary.calls_indirect && !may_unwind[func_index.index()] {
                may_unwind[func_index.index()] = true;
                work.push(func_index.index());
            }
        }
        while let Some(callee) = work.pop() {
            for &caller in &callers[callee] {
                if !may_unwind[caller] {
                    may_unwind[caller] = true;
                    work.push(caller);
                }
            }
        }

        Ok(Some(Self {
            module_tag: module_tag(module),
            may_unwind,
            host_refs,
        }))
    }

    /// Whether a call of `callee` may come back with the stack unwinding.
    pub(crate) fn call_may_unwind(&self, callee: FunctionIndex) -> bool {
        self.may_unwind.get(callee.index()).copied().unwrap_or(true)
    }

    /// Whether the local function `func_index` is instrumented.
    pub(crate) fn instruments(&self, func_index: FunctionIndex) -> bool {
        self.call_may_unwind(func_index)
    }

    /// The `UNWIND_FRAME_FLAG_*` bits of the frames of a local function.
    pub(crate) fn frame_flags(&self, local_index: LocalFunctionIndex) -> u32 {
        let host_refs = self
            .host_refs
            .get(local_index.index())
            .copied()
            .unwrap_or(true);
        if host_refs {
            UNWIND_FRAME_FLAG_STORE_BOUND
        } else {
            0
        }
    }

    /// The identity that the frames of `func_index` carry.
    pub(crate) fn frame_ident(&self, func_index: FunctionIndex) -> u64 {
        unwind_frame_ident(self.module_tag, func_index.as_u32())
    }
}

/// A tag that differs between modules and between sets of unwind imports.
///
/// Two modules with the same tag only confuse the frame check, which then
/// accepts a frame it should refuse.
fn module_tag(module: &ModuleInfo) -> u32 {
    // FNV-1a.
    let mut hash: u32 = 0x811c_9dc5;
    let mut add = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u32::from(*byte);
            hash = hash.wrapping_mul(0x0100_0193);
        }
    };
    match module.hash_string() {
        Some(module_hash) => add(module_hash.as_bytes()),
        None => {
            add(module.name.as_deref().unwrap_or_default().as_bytes());
            add(&(module.functions.len() as u64).to_le_bytes());
            add(&(module.signatures.len() as u64).to_le_bytes());
        }
    }
    for root in module.unwind_imports.iter().flatten() {
        add(&root.as_u32().to_le_bytes());
    }
    hash
}

fn is_host_ref(ty: Type) -> bool {
    matches!(ty, Type::FuncRef | Type::ExternRef)
}

fn has_host_ref(types: &[Type]) -> bool {
    types.iter().copied().any(is_host_ref)
}

/// Whether a value of the reference type `ty` is a host pointer in compiled
/// code. An `exnref` is an index into the store and is not.
fn is_host_ref_type(ty: RefType) -> bool {
    ty != RefType::EXNREF && ty != RefType::EXN
}

fn summarize(
    module: &ModuleInfo,
    func_index: FunctionIndex,
    body: &FunctionBodyData<'_>,
) -> WasmResult<FunctionSummary> {
    let mut summary = FunctionSummary::default();
    let results_have_host_ref = |sig_index: SignatureIndex| {
        module
            .signatures
            .get(sig_index)
            .is_none_or(|signature| has_host_ref(signature.results()))
    };

    // The parameters are locals.
    summary.host_refs = module
        .functions
        .get(func_index)
        .and_then(|sig_index| module.signatures.get(*sig_index))
        .is_none_or(|signature| has_host_ref(signature.params()));

    let mut reader = MiddlewareBinaryReader::new_with_offset(body.data, body.module_offset);
    let local_groups = reader.read_local_count()?;
    for _ in 0..local_groups {
        let (_count, ty) = reader.read_local_decl()?;
        if let ValType::Ref(ty) = ty {
            summary.host_refs |= is_host_ref_type(ty);
        }
    }

    // The function body is one block. It ends with the `end` that closes it.
    let mut depth = 1usize;
    while depth > 0 {
        match reader.read_operator()? {
            Operator::Block { .. }
            | Operator::Loop { .. }
            | Operator::If { .. }
            | Operator::Try { .. } => depth += 1,
            Operator::TryTable { try_table } => {
                depth += 1;
                for catch in &try_table.catches {
                    let (Catch::One { tag, .. } | Catch::OneRef { tag, .. }) = catch else {
                        continue;
                    };
                    // The handler gets the payload of the exception.
                    summary.host_refs |= module
                        .tags
                        .get(TagIndex::from_u32(*tag))
                        .and_then(|sig_index| module.signatures.get(*sig_index))
                        .is_none_or(|signature| has_host_ref(signature.params()));
                }
            }
            Operator::End => depth -= 1,
            Operator::Call { function_index } => {
                let callee = FunctionIndex::from_u32(function_index);
                if !summary.callees.contains(&callee) {
                    summary.callees.push(callee);
                }
                summary.host_refs |= module
                    .functions
                    .get(callee)
                    .is_none_or(|sig_index| results_have_host_ref(*sig_index));
            }
            Operator::CallIndirect { type_index, .. } => {
                summary.calls_indirect = true;
                summary.host_refs |= results_have_host_ref(SignatureIndex::from_u32(type_index));
            }
            Operator::RefFunc { .. } | Operator::TableGet { .. } => summary.host_refs = true,
            Operator::RefNull { hty } => {
                let is_exn = matches!(
                    hty,
                    HeapType::Abstract {
                        ty: AbstractHeapType::Exn | AbstractHeapType::NoExn,
                        ..
                    }
                );
                summary.host_refs |= !is_exn;
            }
            Operator::GlobalGet { global_index } => {
                summary.host_refs |= module
                    .globals
                    .get(GlobalIndex::from_u32(global_index))
                    .is_none_or(|global| is_host_ref(global.ty));
            }
            _ => {}
        }
    }
    Ok(summary)
}

#[cfg(test)]
#[path = "unwind_plan_test.rs"]
mod tests;
