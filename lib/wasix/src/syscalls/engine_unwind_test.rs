use super::*;
use wasmer::sys::{Cranelift, EngineBuilder};

const FORKING: &str = r#"
(module
  (import "wasix_32v1" "proc_fork" (func $fork (param i32 i32) (result i32)))
  (import "wasix_32v1" "proc_exec" (func $exec (param i32 i32 i32 i32)))
  (memory 1)
  (func (export "_start")
    (drop (call $fork (i32.const 1) (i32.const 0)))))
"#;

fn engine_for(which: EngineFork) -> wasmer::Engine {
    let mut compiler = Cranelift::default();
    compiler.unwind_imports(engine_unwind_imports(which));
    EngineBuilder::new(compiler).engine().into()
}

#[test]
fn proc_fork_is_an_unwind_import_in_both_namespaces() {
    let imports = engine_unwind_imports(EngineFork::All);
    assert!(imports.contains(&UnwindImport::new("wasix_32v1", "proc_fork")));
    assert!(imports.contains(&UnwindImport::new("wasix_64v1", "proc_fork")));
    assert_eq!(imports.len(), 2);
    assert_eq!(engine_unwind_imports(EngineFork::Marked).len(), 2);
    assert!(engine_unwind_imports(EngineFork::Never).is_empty());
}

#[test]
fn a_module_compiled_with_the_imports_unwinds_through_proc_fork() {
    let module = Module::new(&engine_for(EngineFork::All), FORKING).unwrap();
    assert!(engine_unwinds_through(&module, "proc_fork"));
    assert!(!engine_unwinds_through(&module, "proc_exec"));
}

#[test]
fn a_mark_picks_the_modules_that_unwind() {
    let marked = FORKING.replacen("(module", "(module (@custom \"wasix.engine_fork\" \"\")", 1);
    for (which, wat, expected) in [
        (EngineFork::Marked, FORKING, false),
        (EngineFork::Marked, marked.as_str(), true),
        (EngineFork::All, FORKING, true),
        (EngineFork::Never, marked.as_str(), false),
    ] {
        let module = Module::new(&engine_for(which), wat).unwrap();
        assert_eq!(
            engine_unwinds_through(&module, "proc_fork"),
            expected,
            "{which:?}"
        );
    }
}

#[test]
fn each_choice_has_a_compile_cache_of_its_own() {
    let ids = [EngineFork::Marked, EngineFork::All, EngineFork::Never]
        .map(|which| engine_for(which).deterministic_id());
    assert_ne!(ids[0], ids[1]);
    assert_ne!(ids[0], ids[2]);
    assert_ne!(ids[1], ids[2]);
}

#[test]
fn a_module_compiled_without_the_imports_does_not() {
    let engine: wasmer::Engine = EngineBuilder::new(Cranelift::default()).engine().into();
    let module = Module::new(&engine, FORKING).unwrap();
    assert!(!engine_unwinds_through(&module, "proc_fork"));
}

#[test]
fn a_module_with_asyncify_exports_keeps_the_asyncify_path() {
    let wat = r#"
(module
  (import "wasix_32v1" "proc_fork" (func $fork (param i32 i32) (result i32)))
  (memory 1)
  (func (export "asyncify_start_unwind") (param i32))
  (func (export "_start")
    (drop (call $fork (i32.const 1) (i32.const 0)))))
"#;
    let module = Module::new(&engine_for(EngineFork::All), wat).unwrap();
    assert!(!engine_unwinds_through(&module, "proc_fork"));
}

#[test]
fn a_module_that_does_not_import_proc_fork_is_left_alone() {
    let wat = r#"
(module
  (import "wasix_32v1" "proc_exec" (func $exec (param i32 i32 i32 i32)))
  (memory 1)
  (func (export "_start")))
"#;
    let module = Module::new(&engine_for(EngineFork::All), wat).unwrap();
    assert!(module.info().unwind_imports.is_empty());
    assert!(!engine_unwinds_through(&module, "proc_fork"));
}
