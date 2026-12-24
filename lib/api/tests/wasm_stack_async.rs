#![cfg(all(feature = "experimental-async", not(target_arch = "wasm32")))]

//! What a host function hears of the Wasm stack below it belongs to its own
//! call, also when other async calls ran on the thread since that one started.

use std::sync::{Arc, Mutex};

use anyhow::Result;
use futures::{FutureExt, future::LocalBoxFuture};
use wasmer::{Function, Instance, Module, RuntimeError, Store, imports};
use wasmer_vm::{WasmStack, wasm_stack};

const WAT: &str = r#"
    (module
      (import "env" "look" (func $look))
      (import "env" "wait" (func $wait))
      (func $deep (param $depth i32)
        (if (local.get $depth)
          (then (call $deep (i32.sub (local.get $depth) (i32.const 1))))
          (else (call $look) (call $wait) (call $look))
        )
      )
      (func (export "shallow") (call $deep (i32.const 0)))
      (func (export "deep") (call $deep (i32.const 1000)))
    )"#;

#[test]
fn the_stack_of_an_async_call_is_its_own() -> Result<()> {
    let seen = Arc::new(Mutex::new(Vec::<Option<WasmStack>>::new()));
    let mut store = Store::default();
    let module = Module::new(&store, wat::parse_str(WAT)?)?;
    let look = {
        let seen = seen.clone();
        move || seen.lock().unwrap().push(wasm_stack())
    };
    let imports = imports! {
        "env" => {
            "look" => Function::new_typed(&mut store, look),
            "wait" => Function::new_typed_async(&mut store, async || futures::pending!()),
        }
    };
    let instance = Instance::new(&mut store, &module, &imports)?;
    let function = |name| instance.exports.get_typed_function::<(), ()>(&store, name);
    let (shallow, deep) = (function("shallow")?, function("deep")?);
    let store = store.into_async();
    let mut first: LocalBoxFuture<Result<(), RuntimeError>> =
        shallow.call_async(&store).boxed_local();
    let mut second = deep.call_async(&store).boxed_local();

    // each looks, waits for its second poll and looks again
    assert!((&mut first).now_or_never().is_none());
    assert!((&mut second).now_or_never().is_none());
    assert_eq!(wasm_stack(), None);
    (&mut first).now_or_never().unwrap()?;
    (&mut second).now_or_never().unwrap()?;
    assert_eq!(wasm_stack(), None);

    let seen = seen.lock().unwrap();
    let [first, second, first_again, second_again] = seen.as_slice() else {
        panic!("{seen:?}");
    };
    assert!(first.is_some() && second.is_some(), "{seen:?}");
    assert!(first.unwrap().left > second.unwrap().left, "{seen:?}");
    assert_eq!((first, second), (first_again, second_again));
    Ok(())
}
