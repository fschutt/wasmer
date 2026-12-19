use super::*;
use wasmer_types::FunctionType;

/// Function bodies as they stand in the code section: the local
/// declarations, then the operators.
const EMPTY: &[u8] = &[0x00, 0x0b];
const CALL_0: &[u8] = &[0x00, 0x10, 0x00, 0x0b];
const CALL_1: &[u8] = &[0x00, 0x10, 0x01, 0x0b];
const CALL_2: &[u8] = &[0x00, 0x10, 0x02, 0x0b];
const CALL_5: &[u8] = &[0x00, 0x10, 0x05, 0x0b];
/// `block (call 2) end`, then `loop (call 2) end`.
const CALL_2_IN_BLOCKS: &[u8] = &[
    0x00, 0x02, 0x40, 0x10, 0x02, 0x0b, 0x03, 0x40, 0x10, 0x02, 0x0b, 0x0b,
];
const CALL_INDIRECT: &[u8] = &[0x00, 0x11, 0x00, 0x00, 0x0b];
const FUNCREF_LOCAL: &[u8] = &[0x01, 0x01, 0x70, 0x0b];
const EXNREF_LOCAL: &[u8] = &[0x01, 0x01, 0x69, 0x0b];
const REF_NULL_FUNC: &[u8] = &[0x00, 0xd0, 0x70, 0x1a, 0x0b];
const REF_NULL_EXN: &[u8] = &[0x00, 0xd0, 0x69, 0x1a, 0x0b];
const REF_FUNC_2: &[u8] = &[0x00, 0xd2, 0x02, 0x1a, 0x0b];

/// A module with two imported functions and the given local functions. All
/// functions have the type `() -> ()`.
fn module(imports: usize, locals: usize) -> ModuleInfo {
    let mut module = ModuleInfo::new();
    let signature = module.signatures.push(FunctionType::new(vec![], vec![]));
    for _ in 0..imports + locals {
        module.functions.push(signature);
    }
    module.num_imported_functions = imports;
    module
}

fn bodies(list: &[&'static [u8]]) -> PrimaryMap<LocalFunctionIndex, FunctionBodyData<'static>> {
    list.iter()
        .map(|&data| FunctionBodyData {
            data,
            module_offset: 0,
        })
        .collect()
}

fn function(index: usize) -> FunctionIndex {
    FunctionIndex::new(index)
}

#[test]
fn a_module_without_unwind_imports_has_no_plan() {
    let module = module(2, 1);
    let plan = UnwindPlan::analyze(&module, &bodies(&[CALL_0])).unwrap();
    assert!(plan.is_none());
}

#[test]
fn a_module_instrumented_without_imports_saves_frames_at_indirect_calls() {
    // A module of a linked tree can import no function and still be on the
    // stack when another module starts an unwind.
    let mut module = module(1, 3);
    module.unwind_imports = Some(Vec::new());
    let bodies = bodies(&[
        CALL_INDIRECT, // 1 calls a target that is not known
        CALL_1,        // 2 calls 1
        CALL_0,        // 3 calls the import, which is no unwind import
    ]);
    let plan = UnwindPlan::analyze(&module, &bodies).unwrap().unwrap();

    assert!(!plan.call_may_unwind(function(0)));
    let instrumented: Vec<bool> = (1..4).map(|i| plan.instruments(function(i))).collect();
    assert_eq!(instrumented, [true, true, false]);
}

#[test]
fn only_functions_that_reach_an_unwind_import_are_instrumented() {
    // 0: import, may start an unwind. 1: import, may not.
    let mut module = module(2, 6);
    module.unwind_imports = Some(vec![function(0)]);
    let bodies = bodies(&[
        CALL_0,        // 2 calls the unwind import
        CALL_2,        // 3 calls 2
        CALL_1,        // 4 calls the other import
        CALL_INDIRECT, // 5 calls a target that is not known
        CALL_5,        // 6 calls 5
        EMPTY,         // 7 calls nothing
    ]);
    let plan = UnwindPlan::analyze(&module, &bodies).unwrap().unwrap();

    assert!(plan.call_may_unwind(function(0)));
    assert!(!plan.call_may_unwind(function(1)));
    let instrumented: Vec<bool> = (2..8).map(|i| plan.instruments(function(i))).collect();
    assert_eq!(instrumented, [true, true, false, true, true, false]);
}

#[test]
fn calls_inside_nested_blocks_are_seen() {
    let mut module = module(2, 2);
    module.unwind_imports = Some(vec![function(0)]);
    let bodies = bodies(&[CALL_0, CALL_2_IN_BLOCKS]);
    let plan = UnwindPlan::analyze(&module, &bodies).unwrap().unwrap();
    assert!(plan.instruments(function(3)));
}

#[test]
fn a_cycle_of_callers_is_instrumented_once_one_of_them_unwinds() {
    // 2 calls 3 and 3 calls 2. Neither reaches the unwind import.
    let mut module = module(2, 2);
    module.unwind_imports = Some(vec![function(0)]);
    let cycle: &[u8] = &[0x00, 0x10, 0x03, 0x0b];
    let plan = UnwindPlan::analyze(&module, &bodies(&[cycle, CALL_2]))
        .unwrap()
        .unwrap();
    assert!(!plan.instruments(function(2)));
    assert!(!plan.instruments(function(3)));

    // Now 3 also calls the unwind import.
    let both: &[u8] = &[0x00, 0x10, 0x02, 0x10, 0x00, 0x0b];
    let plan = UnwindPlan::analyze(&module, &bodies(&[cycle, both]))
        .unwrap()
        .unwrap();
    assert!(plan.instruments(function(2)));
    assert!(plan.instruments(function(3)));
}

#[test]
fn a_function_that_handles_host_references_binds_its_frames() {
    let mut module = module(2, 6);
    module.unwind_imports = Some(vec![function(0)]);
    let bodies = bodies(&[
        CALL_0,
        FUNCREF_LOCAL,
        EXNREF_LOCAL,
        REF_NULL_FUNC,
        REF_NULL_EXN,
        REF_FUNC_2,
    ]);
    let plan = UnwindPlan::analyze(&module, &bodies).unwrap().unwrap();
    let flags: Vec<u32> = (0..6)
        .map(|i| plan.frame_flags(LocalFunctionIndex::new(i)))
        .collect();
    let bound = UNWIND_FRAME_FLAG_STORE_BOUND;
    assert_eq!(flags, [0, bound, 0, bound, 0, bound]);
}

#[test]
fn a_call_that_returns_a_host_reference_binds_the_frames_of_its_caller() {
    let mut module = module(2, 1);
    module.unwind_imports = Some(vec![function(0)]);
    let returns_funcref = module
        .signatures
        .push(FunctionType::new(vec![], vec![Type::FuncRef]));
    module.functions[function(1)] = returns_funcref;
    let plan = UnwindPlan::analyze(&module, &bodies(&[CALL_1]))
        .unwrap()
        .unwrap();
    assert_eq!(
        plan.frame_flags(LocalFunctionIndex::new(0)),
        UNWIND_FRAME_FLAG_STORE_BOUND
    );
}

#[test]
fn the_frame_ident_differs_between_sets_of_unwind_imports() {
    let mut module = module(2, 1);
    module.unwind_imports = Some(vec![function(0)]);
    let first = UnwindPlan::analyze(&module, &bodies(&[EMPTY]))
        .unwrap()
        .unwrap();
    module.unwind_imports = Some(vec![function(0), function(1)]);
    let second = UnwindPlan::analyze(&module, &bodies(&[EMPTY]))
        .unwrap()
        .unwrap();
    assert_ne!(
        first.frame_ident(function(2)),
        second.frame_ident(function(2))
    );
    assert_eq!((first.frame_ident(function(2)) >> 32) as u32, 2);
}
