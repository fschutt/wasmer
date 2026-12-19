use super::*;
use crate::sys::{CompilerConfig, Cranelift, EngineBuilder, Features};
use crate::{
    AsStoreMut, Function, FunctionEnv, FunctionEnvMut, Instance, Module, Store, UnwindImport,
    Value, imports,
};

/// What `host.suspend` adds to its argument when it returns after a rewind.
const RESUME: i32 = 100;

#[derive(Default)]
struct Host {
    /// How often a host function started an unwind.
    unwinds: u32,
}

/// Starts an unwind on the first call. Ends the rewind on the second call and
/// returns `RESUME + arg`.
fn suspend(mut env: FunctionEnvMut<Host>, arg: i32) -> i32 {
    let (host, mut store) = env.data_and_store_mut();
    let objects = store.objects_mut();
    if objects.unwind_phase() == UnwindPhase::Rewinding {
        objects.rewind_finish().unwrap();
        return RESUME + arg;
    }
    host.unwinds += 1;
    objects.unwind_start().unwrap();
    0
}

/// A store whose compiler knows `host.suspend` as an unwind import.
fn new_store() -> Store {
    let mut compiler = Cranelift::default();
    compiler.unwind_imports(vec![UnwindImport::new("host", "suspend")]);
    // The verifier names a mistake in the code around a site.
    compiler.enable_verifier();
    let mut features = Features::default();
    features.exceptions(true);
    let engine = EngineBuilder::new(compiler)
        .set_features(Some(features))
        .engine();
    Store::new(engine)
}

fn instantiate(store: &mut Store, module: &Module) -> Instance {
    let env = FunctionEnv::new(store, Host::default());
    let imports = imports! {
        "host" => {
            "suspend" => Function::new_typed_with_env(store, &env, suspend),
            // The same function under a name the compiler does not know.
            "plain" => Function::new_typed_with_env(store, &env, suspend),
        }
    };
    Instance::new(store, module, &imports).unwrap()
}

/// Calls `run(arg)` and saves the wasm stack that the call unwinds.
fn unwind(store: &mut Store, instance: &Instance, arg: i32) -> UnwindSnapshot {
    let run = instance.exports.get_function("run").unwrap();
    run.call(store, &[Value::I32(arg)]).unwrap();
    assert_eq!(store.objects_mut().unwind_phase(), UnwindPhase::Unwinding);
    let snapshot = store.objects_mut().unwind_finish().unwrap();
    assert_eq!(store.objects_mut().unwind_phase(), UnwindPhase::Normal);
    snapshot
}

/// Rewinds `snapshot` and returns what `run` then returns.
fn rewind(store: &mut Store, instance: &Instance, snapshot: &UnwindSnapshot) -> i32 {
    store.objects_mut().rewind_start(snapshot).unwrap();
    let run = instance.exports.get_function("run").unwrap();
    // The argument is not used: the frame of `run` holds its parameter.
    let results = run.call(store, &[Value::I32(-1)]).unwrap();
    assert_eq!(store.objects_mut().unwind_phase(), UnwindPhase::Normal);
    results[0].unwrap_i32()
}

/// Runs `wat` with one unwind and one rewind in the same store.
fn run_suspended(wat: &str, arg: i32) -> i32 {
    let mut store = new_store();
    let module = Module::new(&store, wat).unwrap();
    assert!(!module.info().unwind_imports.is_empty());
    let instance = instantiate(&mut store, &module);
    let snapshot = unwind(&mut store, &instance, arg);
    assert!(!snapshot.frames().is_empty());
    rewind(&mut store, &instance, &snapshot)
}

const DIRECT_CALL: &str = r#"
(module
  (import "host" "suspend" (func $suspend (param i32) (result i32)))
  (func $leaf (param $x i32) (result i32)
    (local $twice i32)
    (local.set $twice (i32.mul (local.get $x) (i32.const 2)))
    ;; The left operand is on the operand stack during the call.
    (i32.add
      (i32.add (local.get $twice) (i32.const 1000))
      (call $suspend (local.get $x))))
  (func (export "run") (param $x i32) (result i32)
    (local $y i64)
    (local.set $y (i64.const 0x100000001))
    (i32.add
      (call $leaf (i32.add (local.get $x) (i32.const 1)))
      (i32.wrap_i64 (i64.shr_u (local.get $y) (i64.const 32))))))
"#;

#[test]
fn a_direct_call_keeps_locals_and_operand_stack() {
    // leaf(6) = 12 + 1000 + (RESUME + 6), and run adds 1.
    assert_eq!(run_suspended(DIRECT_CALL, 5), 1119);
}

#[test]
fn one_snapshot_rewinds_more_than_once() {
    let mut store = new_store();
    let module = Module::new(&store, DIRECT_CALL).unwrap();
    let instance = instantiate(&mut store, &module);
    let snapshot = unwind(&mut store, &instance, 5);
    assert_eq!(snapshot.frames().len(), 2);
    assert!(!snapshot.is_store_bound());
    assert_eq!(rewind(&mut store, &instance, &snapshot), 1119);
    assert_eq!(rewind(&mut store, &instance, &snapshot), 1119);
}

#[test]
fn a_snapshot_rewinds_in_another_store() {
    let mut store = new_store();
    let module = Module::new(&store, DIRECT_CALL).unwrap();
    let instance = instantiate(&mut store, &module);
    let snapshot = unwind(&mut store, &instance, 5);

    let mut other = Store::new(store.engine().clone());
    let other_instance = instantiate(&mut other, &module);
    assert_eq!(rewind(&mut other, &other_instance, &snapshot), 1119);
    assert_eq!(rewind(&mut store, &instance, &snapshot), 1119);
}

#[test]
fn an_indirect_call_is_a_site() {
    let wat = r#"
(module
  (import "host" "suspend" (func $suspend (param i32) (result i32)))
  (type $t (func (param i32) (result i32)))
  (table 2 funcref)
  (elem (i32.const 0) $double $leaf)
  (func $double (type $t) (i32.mul (local.get 0) (i32.const 2)))
  (func $leaf (type $t) (i32.add (call $suspend (local.get 0)) (i32.const 1)))
  (func (export "run") (param $x i32) (result i32)
    (i32.add
      (call_indirect (type $t) (local.get $x) (i32.const 0))
      (call_indirect (type $t) (local.get $x) (i32.const 1)))))
"#;
    // double(5) + (RESUME + 5) + 1
    assert_eq!(run_suspended(wat, 5), 116);
}

#[test]
fn a_site_in_a_loop_and_an_if_keeps_the_values_below() {
    let wat = r#"
(module
  (import "host" "suspend" (func $suspend (param i32) (result i32)))
  (func (export "run") (param $n i32) (result i32)
    (local $i i32) (local $sum i32)
    i32.const 1000            ;; lies below the loop
    i32.const 7               ;; the parameter of the loop
    loop $again (param i32) (result i32)
      local.get $i
      i32.const 1
      i32.add
      local.set $i
      local.get $sum
      local.get $i
      i32.const 3
      i32.eq
      if (result i32)
        local.get $i
        call $suspend
      else
        local.get $i
      end
      i32.add
      local.set $sum
      local.get $i
      local.get $n
      i32.lt_u
      br_if $again
    end
    i32.add
    local.get $sum
    i32.add))
"#;
    // sum = 1 + 2 + (RESUME + 3) + 4 + 5
    assert_eq!(run_suspended(wat, 5), 1000 + 7 + 115);
}

#[test]
fn a_branch_out_of_a_block_behind_a_site_keeps_the_values_below() {
    let wat = r#"
(module
  (import "host" "suspend" (func $suspend (param i32) (result i32)))
  (func (export "run") (param $x i32) (result i32)
    i32.const 1000            ;; lies below the block
    block $out (result i32)
      local.get $x
      call $suspend
      local.get $x
      i32.const 5
      i32.eq
      br_if $out
      drop
      i32.const -1
    end
    i32.add))
"#;
    assert_eq!(run_suspended(wat, 5), 1000 + RESUME + 5);
    assert_eq!(run_suspended(wat, 6), 999);
}

#[test]
fn deep_recursion_rewinds_frame_by_frame() {
    let wat = r#"
(module
  (import "host" "suspend" (func $suspend (param i32) (result i32)))
  (func $down (param $n i32) (result i32)
    (if (result i32) (i32.eqz (local.get $n))
      (then (call $suspend (i32.const 0)))
      (else
        (i32.add
          (i32.const 1)
          (call $down (i32.sub (local.get $n) (i32.const 1)))))))
  (func (export "run") (param $x i32) (result i32)
    (call $down (local.get $x))))
"#;
    let mut store = new_store();
    let module = Module::new(&store, wat).unwrap();
    let instance = instantiate(&mut store, &module);
    let snapshot = unwind(&mut store, &instance, 1000);
    // `run`, and `down` for 1000 down to 0.
    assert_eq!(snapshot.frames().len(), 1002);
    assert_eq!(rewind(&mut store, &instance, &snapshot), 1000 + RESUME);
}

#[test]
fn floats_vectors_and_two_results_are_kept() {
    let wat = r#"
(module
  (import "host" "suspend" (func $suspend (param i32) (result i32)))
  (func $pair (param $x i32) (result i32 i64)
    (call $suspend (local.get $x))
    (i64.const 5))
  (func (export "run") (param $x i32) (result i32)
    (local $f f32) (local $d f64) (local $v v128) (local $a i32) (local $b i64)
    (local.set $f (f32.const 1.5))
    (local.set $d (f64.const 2.25))
    (local.set $v (v128.const i32x4 1 2 3 4))
    f64.const 10              ;; on the operand stack during the call
    local.get $x
    call $pair
    local.set $b
    local.set $a
    local.get $f
    f64.promote_f32
    f64.add
    local.get $d
    f64.add
    local.get $v
    i32x4.extract_lane 3
    f64.convert_i32_s
    f64.add
    i32.trunc_f64_s           ;; trunc(10 + 1.5 + 2.25 + 4) = 17
    local.get $a
    i32.add
    local.get $b
    i32.wrap_i64
    i32.add))
"#;
    assert_eq!(run_suspended(wat, 1), 17 + RESUME + 1 + 5);
}

const EXCEPTION: &str = r#"
(module
  (import "host" "suspend" (func $suspend (param i32) (result i32)))
  (tag $e (param i32))
  (func $thrower (param $x i32)
    (throw $e (local.get $x)))
  (func (export "run") (param $x i32) (result i32)
    (local $caught exnref)
    ;; Catch an exception and keep the reference in a local.
    (block $got (result exnref)
      (try_table (catch_all_ref $got)
        (call $thrower (i32.const 40)))
      (unreachable))
    (local.set $caught)
    ;; A handler is active around the site, and the reference lives across
    ;; the unwind.
    (block $never (result i32)
      (try_table (catch $e $never)
        (drop (call $suspend (local.get $x))))
      (i32.const 0))
    (drop)
    ;; Throw the exception again and read its payload.
    (block $payload (result i32)
      (try_table (catch $e $payload)
        (throw_ref (local.get $caught)))
      (unreachable))
    (i32.add (local.get $x))))
"#;

#[test]
fn an_exception_reference_is_valid_after_a_rewind() {
    assert_eq!(run_suspended(EXCEPTION, 5), 45);
}

#[test]
fn an_exception_object_comes_along_to_another_store() {
    let mut store = new_store();
    let module = Module::new(&store, EXCEPTION).unwrap();
    let instance = instantiate(&mut store, &module);
    let snapshot = unwind(&mut store, &instance, 5);
    assert_eq!(snapshot.exceptions().len(), 1);
    assert!(!snapshot.is_store_bound());

    let mut other = Store::new(store.engine().clone());
    let other_instance = instantiate(&mut other, &module);
    assert_eq!(rewind(&mut other, &other_instance, &snapshot), 45);
}

#[test]
fn a_snapshot_with_a_function_reference_stays_in_its_store() {
    let wat = r#"
(module
  (import "host" "suspend" (func $suspend (param i32) (result i32)))
  (func $f (result i32) (i32.const 1))
  (elem declare func $f)
  (func (export "run") (param $x i32) (result i32)
    (local $r funcref)
    (local.set $r (ref.func $f))
    (call $suspend (local.get $x))))
"#;
    let mut store = new_store();
    let module = Module::new(&store, wat).unwrap();
    let instance = instantiate(&mut store, &module);
    let snapshot = unwind(&mut store, &instance, 5);
    assert!(snapshot.is_store_bound());

    let mut other = Store::new(store.engine().clone());
    let _other_instance = instantiate(&mut other, &module);
    let refused = other.objects_mut().rewind_start(&snapshot);
    assert!(matches!(refused, Err(UnwindError::StoreBound)));
    assert_eq!(other.objects_mut().unwind_phase(), UnwindPhase::Normal);

    assert_eq!(rewind(&mut store, &instance, &snapshot), RESUME + 5);
}

#[test]
fn an_unwind_through_another_import_traps() {
    let wat = r#"
(module
  (import "host" "suspend" (func $suspend (param i32) (result i32)))
  (import "host" "plain" (func $plain (param i32) (result i32)))
  (func (export "run") (param $x i32) (result i32)
    (call $plain (local.get $x)))
  (func (export "other") (param $x i32) (result i32)
    (call $suspend (local.get $x))))
"#;
    let mut store = new_store();
    let module = Module::new(&store, wat).unwrap();
    let instance = instantiate(&mut store, &module);
    let run = instance.exports.get_function("run").unwrap();
    let err = run.call(&mut store, &[Value::I32(5)]).unwrap_err();
    let err = err.downcast::<UnwindError>().unwrap();
    // `run` is the third function of the module.
    assert!(matches!(
        err,
        UnwindError::NotInstrumented { func_index: 2 }
    ));
    assert_eq!(store.objects_mut().unwind_phase(), UnwindPhase::Normal);
}

#[test]
fn a_rewind_with_the_frame_of_another_function_traps() {
    let wat = r#"
(module
  (import "host" "suspend" (func $suspend (param i32) (result i32)))
  (func (export "run") (param $x i32) (result i32)
    (call $suspend (local.get $x)))
  (func (export "other") (param $x i32) (result i32)
    (call $suspend (local.get $x))))
"#;
    let mut store = new_store();
    let module = Module::new(&store, wat).unwrap();
    let instance = instantiate(&mut store, &module);
    let snapshot = unwind(&mut store, &instance, 5);

    store.objects_mut().rewind_start(&snapshot).unwrap();
    let other = instance.exports.get_function("other").unwrap();
    let err = other.call(&mut store, &[Value::I32(5)]).unwrap_err();
    let err = err.downcast::<UnwindError>().unwrap();
    assert!(matches!(
        err,
        UnwindError::FrameMismatch {
            func_index: 2,
            found_func_index: 1
        }
    ));
    assert_eq!(store.objects_mut().unwind_phase(), UnwindPhase::Normal);
}

#[test]
fn a_module_without_the_import_is_compiled_as_before() {
    let wat = r#"
(module
  (import "host" "plain" (func $plain (param i32) (result i32)))
  (func (export "run") (param $x i32) (result i32)
    (call $plain (local.get $x))))
"#;
    let mut store = new_store();
    let module = Module::new(&store, wat).unwrap();
    assert!(module.info().unwind_imports.is_empty());

    // Nothing saves a frame, so the unwind ends with an empty stack.
    let instance = instantiate(&mut store, &module);
    let snapshot = unwind(&mut store, &instance, 5);
    assert!(snapshot.frames().is_empty());
}

#[test]
fn a_module_with_asyncify_exports_is_not_instrumented() {
    let wat = r#"
(module
  (import "host" "suspend" (func $suspend (param i32) (result i32)))
  (func (export "asyncify_start_unwind") (param i32))
  (func (export "run") (param $x i32) (result i32)
    (call $suspend (local.get $x))))
"#;
    let store = new_store();
    let module = Module::new(&store, wat).unwrap();
    assert!(module.info().unwind_imports.is_empty());
}

#[test]
fn a_store_without_unwind_imports_reports_the_normal_phase() {
    let mut store = Store::default();
    assert_eq!(store.objects_mut().unwind_phase(), UnwindPhase::Normal);
    assert!(matches!(
        store.objects_mut().rewind_finish(),
        Err(UnwindError::WrongPhase { .. })
    ));
}
