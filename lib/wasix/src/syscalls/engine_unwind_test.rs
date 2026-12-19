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

fn engine_with_unwind_imports() -> wasmer::Engine {
    let mut compiler = Cranelift::default();
    compiler.unwind_imports(engine_unwind_imports());
    EngineBuilder::new(compiler).engine().into()
}

/// The binary form of `wat` with an empty `dylink.0` section at its end.
fn dynamically_linked(wat: &str) -> Vec<u8> {
    let mut wasm = wasmer::wat2wasm(wat.as_bytes()).unwrap().into_owned();
    // A custom section: id 0, 9 bytes, the name with its length before it.
    wasm.extend_from_slice(b"\x00\x09\x08dylink.0");
    wasm
}

#[test]
fn proc_fork_is_an_unwind_import_in_both_namespaces() {
    let imports = engine_unwind_imports();
    assert!(imports.contains(&UnwindImport::new("wasix_32v1", "proc_fork")));
    assert!(imports.contains(&UnwindImport::new("wasix_64v1", "proc_fork")));
}

#[test]
fn the_list_names_proc_fork_and_the_imports_of_a_linked_module() {
    let imports = engine_unwind_imports();
    assert!(imports.contains(&UnwindImport::namespace_in_modules_with("env", "dylink.0")));
    assert_eq!(imports.len(), 3);
}

#[test]
fn a_dynamically_linked_module_is_always_instrumented() {
    let wat = r#"
(module
  (import "env" "puts" (func $puts (param i32) (result i32)))
  (import "wasix_32v1" "proc_exec" (func $exec (param i32 i32 i32 i32)))
  (memory 1)
  (func (export "say")
    (drop (call $puts (i32.const 0)))))
"#;
    let engine = engine_with_unwind_imports();

    // Without the section, `env` is a namespace like any other.
    let module = Module::new(&engine, wat).unwrap();
    assert!(module.info().unwind_imports.is_none());

    // With it, the import from another module of the tree is an unwind
    // import, and the syscall still is none.
    let module = Module::new(&engine, dynamically_linked(wat)).unwrap();
    let roots = module.info().unwind_imports.as_ref();
    assert_eq!(roots.map(Vec::len), Some(1));
    assert!(!engine_unwinds_through(&module, "proc_exec"));
}

#[test]
fn a_dynamically_linked_module_without_function_imports_is_instrumented() {
    let wat = r#"
(module
  (memory 1)
  (func (export "id") (param i32) (result i32)
    (local.get 0)))
"#;
    let engine = engine_with_unwind_imports();
    let module = Module::new(&engine, dynamically_linked(wat)).unwrap();
    assert_eq!(module.info().unwind_imports, Some(Vec::new()));
}

#[test]
fn a_module_compiled_with_the_imports_unwinds_through_proc_fork() {
    let module = Module::new(&engine_with_unwind_imports(), FORKING).unwrap();
    assert!(engine_unwinds_through(&module, "proc_fork"));
    assert!(!engine_unwinds_through(&module, "proc_exec"));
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
    let module = Module::new(&engine_with_unwind_imports(), wat).unwrap();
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
    let module = Module::new(&engine_with_unwind_imports(), wat).unwrap();
    assert!(module.info().unwind_imports.is_none());
    assert!(!engine_unwinds_through(&module, "proc_fork"));
}
