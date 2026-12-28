//! CVE-2026-147383 (RUSTSEC-2026-0634): Cranelift counts the places where a
//! function keeps values on its stack with 24 bits. More of them gave machine
//! code that writes into places of other values.
#![cfg(all(feature = "sys", feature = "cranelift", feature = "wat"))]

use wasmer::{Module, Store, sys::Cranelift};

/// A module of some kilobytes with a function that keeps `calls` * 1000 vectors
/// at the same time, each in two places of 8 bytes.
fn module(calls: usize) -> String {
    let vectors = "v128 ".repeat(1000);
    format!(
        "(module (func $make (result {vectors}) unreachable) (func $take (param {vectors})) (func (export \"big\") {} {}))",
        "call $make ".repeat(calls),
        "call $take ".repeat(calls),
    )
}

fn compile(calls: usize) -> Result<(), String> {
    let store = Store::new(Cranelift::new());
    let result = Module::new(&store, module(calls));
    result.map(|_| ()).map_err(|error| error.to_string())
}

#[test]
fn a_function_that_keeps_many_values_is_compiled() {
    compile(20).unwrap();
}

#[test]
#[ignore = "takes minutes and gigabytes: cargo test --release --test frame_limit -- --ignored"]
fn more_values_than_cranelift_can_count_are_an_error() {
    let error =
        compile(4300).expect_err("8.6 million places are more than the 2^23 that are allowed");
    assert!(error.contains("mplementation limit"), "{error}");
}
