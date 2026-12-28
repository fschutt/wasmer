#![cfg(not(target_arch = "wasm32"))]

//! An exception goes through compiled functions that keep values in saved
//! registers, and the function that catches it still has its own.

use anyhow::Result;
use wasmer::{Instance, Module, Store, TypedFunction, imports};

const WAT: &str = r#"
    (module
      (tag $stop (param i64))
      (func $throw_at (param $depth i64) (result i64)
        (if (i64.eqz (local.get $depth)) (then (throw $stop (i64.const 7))))
        (call $keep (i64.sub (local.get $depth) (i64.const 1)) (local.get $depth)))
      ;; six integers and four floats are needed after the call
      (func $keep (param $depth i64) (param $n i64) (result i64)
        (local $a i64) (local $b i64) (local $c i64) (local $d i64)
        (local $x f64) (local $y f64) (local $z f64)
        (local.set $a (i64.mul (local.get $n) (i64.const 3)))
        (local.set $b (i64.mul (local.get $n) (i64.const 5)))
        (local.set $c (i64.mul (local.get $n) (i64.const 7)))
        (local.set $d (i64.mul (local.get $n) (i64.const 11)))
        (local.set $x (f64.convert_i64_s (local.get $a)))
        (local.set $y (f64.convert_i64_s (local.get $b)))
        (local.set $z (f64.convert_i64_s (local.get $c)))
        (call $throw_at (local.get $depth))
        (i64.add (local.get $a)) (i64.add (local.get $b)) (i64.add (local.get $c)) (i64.add (local.get $d))
        (i64.add (i64.trunc_f64_s (f64.add (local.get $x) (f64.add (local.get $y) (local.get $z))))))
      ;; a sum of values that were made before the call which throws
      (func (export "caught") (param $depth i64) (param $n i64) (result i64)
        (local $a i64) (local $b i64) (local $c i64) (local $x f64) (local $y f64)
        (local.set $a (i64.mul (local.get $n) (i64.const 13)))
        (local.set $b (i64.mul (local.get $n) (i64.const 17)))
        (local.set $c (i64.mul (local.get $n) (i64.const 19)))
        (local.set $x (f64.convert_i64_s (i64.mul (local.get $n) (i64.const 23))))
        (local.set $y (f64.convert_i64_s (i64.mul (local.get $n) (i64.const 29))))
        (block $caught (result i64)
          (try_table (catch $stop $caught)
            (drop (call $throw_at (local.get $depth))))
          (unreachable))
        (i64.add (local.get $a)) (i64.add (local.get $b)) (i64.add (local.get $c))
        (i64.add (i64.trunc_f64_s (f64.add (local.get $x) (local.get $y)))))
      (func (export "not_caught") (param $depth i64) (result i64)
        (call $throw_at (local.get $depth))))"#;

#[test]
fn an_exception_goes_through_frames_with_saved_registers() -> Result<()> {
    let mut store = Store::default();
    let module = Module::new(&store, WAT)?;
    let instance = Instance::new(&mut store, &module, &imports! {})?;
    let caught: TypedFunction<(i64, i64), i64> =
        instance.exports.get_typed_function(&store, "caught")?;
    for depth in [0, 1, 2, 50] {
        for n in [1, 1000] {
            assert_eq!(caught.call(&mut store, depth, n)?, 7 + 101 * n);
        }
    }
    Ok(())
}

#[test]
fn an_exception_that_nobody_catches_is_an_error() -> Result<()> {
    let mut store = Store::default();
    let module = Module::new(&store, WAT)?;
    let instance = Instance::new(&mut store, &module, &imports! {})?;
    let not_caught: TypedFunction<i64, i64> =
        instance.exports.get_typed_function(&store, "not_caught")?;
    assert!(not_caught.call(&mut store, 5).is_err());
    Ok(())
}
