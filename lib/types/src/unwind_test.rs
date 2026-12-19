use super::*;
use crate::CustomSectionIndex;
use crate::ImportKey;
use crate::entity::EntityRef;

fn module_with_imports(imports: &[(&str, &str)]) -> ModuleInfo {
    let mut module = ModuleInfo::new();
    for (index, (namespace, name)) in imports.iter().enumerate() {
        module.imports.insert(
            ImportKey {
                module: namespace.to_string(),
                field: name.to_string(),
                import_idx: index as u32,
            },
            ImportIndex::Function(FunctionIndex::new(index)),
        );
    }
    module
}

#[test]
fn an_empty_list_names_no_import() {
    let module = module_with_imports(&[("wasix_32v1", "proc_fork")]);
    assert!(resolve_unwind_imports(&module, &[]).is_none());
}

#[test]
fn a_module_without_a_listed_import_is_not_instrumented() {
    let module = module_with_imports(&[("wasix_32v1", "fd_write")]);
    let list = [UnwindImport::new("wasix_32v1", "proc_fork")];
    assert!(resolve_unwind_imports(&module, &list).is_none());
}

#[test]
fn a_namespace_entry_counts_only_with_its_custom_section() {
    let mut module = module_with_imports(&[
        ("env", "puts"),
        ("wasix_32v1", "fd_write"),
        ("env", "fork"),
    ]);
    let list = [UnwindImport::namespace_in_modules_with("env", "dylink.0")];
    assert!(resolve_unwind_imports(&module, &list).is_none());

    module
        .custom_sections
        .insert("dylink.0".to_string(), CustomSectionIndex::new(0));
    let roots = resolve_unwind_imports(&module, &list);
    assert_eq!(
        roots,
        Some(vec![FunctionIndex::new(0), FunctionIndex::new(2)])
    );
}

#[test]
fn a_module_with_the_custom_section_is_instrumented_without_imports() {
    let mut module = module_with_imports(&[("wasix_32v1", "fd_write")]);
    module
        .custom_sections
        .insert("dylink.0".to_string(), CustomSectionIndex::new(0));
    let list = [
        UnwindImport::new("wasix_32v1", "proc_fork"),
        UnwindImport::namespace_in_modules_with("env", "dylink.0"),
    ];
    assert_eq!(resolve_unwind_imports(&module, &list), Some(Vec::new()));
}

#[test]
fn a_listed_import_is_found_by_namespace_and_name() {
    let module = module_with_imports(&[
        ("wasix_32v1", "fd_write"),
        ("wasix_32v1", "proc_fork"),
        ("other", "proc_fork"),
    ]);
    let list = [UnwindImport::new("wasix_32v1", "proc_fork")];
    let roots = resolve_unwind_imports(&module, &list);
    assert_eq!(roots, Some(vec![FunctionIndex::new(1)]));
}

#[test]
fn a_module_with_asyncify_exports_is_left_alone() {
    let mut module = module_with_imports(&[("wasix_32v1", "proc_fork")]);
    module.exports.insert(
        ASYNCIFY_START_UNWIND_EXPORT.to_string(),
        ExportIndex::Function(FunctionIndex::new(7)),
    );
    let list = [UnwindImport::new("wasix_32v1", "proc_fork")];
    assert!(resolve_unwind_imports(&module, &list).is_none());
}

#[test]
fn a_module_reports_the_imports_it_unwinds_through() {
    let mut module =
        module_with_imports(&[("wasix_32v1", "fd_write"), ("wasix_32v1", "proc_fork")]);
    assert!(!module_unwinds_through(&module, "wasix_32v1", "proc_fork"));
    module.unwind_imports = Some(vec![FunctionIndex::new(1)]);
    assert!(module_unwinds_through(&module, "wasix_32v1", "proc_fork"));
    assert!(!module_unwinds_through(&module, "wasix_32v1", "fd_write"));
    assert!(!module_unwinds_through(&module, "other", "proc_fork"));
}

#[test]
fn the_frame_ident_keeps_module_tag_and_function_apart() {
    let ident = unwind_frame_ident(0xdead_beef, 42);
    assert_eq!(ident as u32, 0xdead_beef);
    assert_eq!((ident >> 32) as u32, 42);
}

#[test]
fn a_frame_with_the_flag_binds_the_snapshot_to_its_store() {
    let store = StoreId::default();
    let plain = UnwindFrame {
        ident: 1,
        flags: 0,
        data: vec![0u128; 2].into_boxed_slice(),
    };
    let bound = UnwindFrame {
        ident: 2,
        flags: UNWIND_FRAME_FLAG_STORE_BOUND,
        data: vec![0u128; 1].into_boxed_slice(),
    };
    // SAFETY: the snapshots are never given to instrumented code.
    let free = unsafe { UnwindSnapshot::from_parts(store, vec![plain.clone()], Vec::new()) };
    assert!(!free.is_store_bound());
    assert_eq!(free.frames_size(), 32);
    // SAFETY: as above.
    let tied = unsafe { UnwindSnapshot::from_parts(store, vec![plain, bound], Vec::new()) };
    assert!(tied.is_store_bound());
}

#[test]
fn an_exception_with_a_host_reference_binds_the_snapshot() {
    let store = StoreId::default();
    let numbers = UnwindException {
        tag: 1,
        params: vec![Type::I32].into_boxed_slice(),
        payload: vec![5u128].into_boxed_slice(),
    };
    let reference = UnwindException {
        tag: 2,
        params: vec![Type::FuncRef].into_boxed_slice(),
        payload: vec![0u128].into_boxed_slice(),
    };
    // SAFETY: the snapshots are never given to instrumented code.
    let free = unsafe { UnwindSnapshot::from_parts(store, Vec::new(), vec![numbers.clone()]) };
    assert!(!free.is_store_bound());
    // SAFETY: as above.
    let tied = unsafe { UnwindSnapshot::from_parts(store, Vec::new(), vec![numbers, reference]) };
    assert!(tied.is_store_bound());
}
