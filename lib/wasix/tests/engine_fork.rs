#![cfg(target_os = "linux")]

//! `fork` in a program without asyncify: the engine does it for the programs that ask for it
//! with a custom section, and the others are told at once that there is no such call.

use std::{sync::mpsc, time::Duration};

use wasmer::{
    Engine, Module,
    sys::{Cranelift, EngineBuilder},
};
use wasmer_types::ModuleHash;
use wasmer_wasix::runners::wasi::{RuntimeOrEngine, WasiRunner};
use wasmer_wasix::{ENGINE_FORK_SECTION, EngineFork, WasiError, WasiRuntimeError};

const LIMIT: Duration = Duration::from_secs(20);
/// What the parent ends with when it has a child.
const FORKED: i32 = 7;
const NOSYS: i32 = 52;

/// Forks. The child ends with 0, the parent with [`FORKED`], a refused fork with its errno.
fn program(section: &str, copy_memory: bool) -> String {
    let copy_memory = i32::from(copy_memory);
    format!(
        r#"
        (module
            {section}
            (import "wasix_32v1" "proc_fork" (func $fork (param i32 i32) (result i32)))
            (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
            (import "env" "memory" (memory $memory 2 2 shared))
            (export "memory" (memory $memory))
            (global $sp (export "__stack_pointer") (mut i32) (i32.const 65536))
            (func (export "_start") (local $errno i32)
                (local.set $errno (call $fork (i32.const {copy_memory}) (i32.const 64)))
                (if (local.get $errno) (then (call $exit (local.get $errno))))
                (if (i32.load (i32.const 64)) (then (call $exit (i32.const {FORKED}))))
                (call $exit (i32.const 0))))
        "#
    )
}

fn engine(which: EngineFork) -> Engine {
    let mut compiler = Cranelift::default();
    compiler.unwind_imports(wasmer_wasix::engine_unwind_imports(which));
    EngineBuilder::new(compiler).engine().into()
}

/// The exit code of the program, or why there is none.
fn ends_with(which: EngineFork, program: &str) -> Result<i32, String> {
    let engine = engine(which);
    let module = Module::new(&engine, program).unwrap();
    let (tell, told) = mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = runtime.enter();
        let result = WasiRunner::new().run_wasm(
            RuntimeOrEngine::Engine(engine),
            "engine-fork",
            module,
            ModuleHash::random(),
        );
        let code = match result {
            Ok(()) => Ok(0),
            Err(error) => error
                .chain()
                .find_map(|cause| {
                    if let Some(WasiError::Exit(code)) = cause.downcast_ref() {
                        return Some(code.raw());
                    }
                    let error = cause.downcast_ref::<WasiRuntimeError>()?;
                    error.as_exit_code().map(|code| code.raw())
                })
                .ok_or_else(|| format!("{error:?}")),
        };
        let _ = tell.send(code);
    });
    told.recv_timeout(LIMIT)
        .map_err(|_| format!("no answer in {} s", LIMIT.as_secs()))?
}

#[test]
fn a_program_forks_by_the_engine_when_it_asks_for_it() {
    let mark = format!(r#"(@custom "{ENGINE_FORK_SECTION}" "")"#);
    let other = r#"(@custom "wasix.other" "")"#;
    for (which, section, expected) in [
        (EngineFork::Marked, "", NOSYS),
        (EngineFork::Marked, other, NOSYS),
        (EngineFork::Marked, mark.as_str(), FORKED),
        (EngineFork::All, "", FORKED),
        (EngineFork::Never, mark.as_str(), NOSYS),
    ] {
        assert_eq!(
            ends_with(which, &program(section, true)),
            Ok(expected),
            "{which:?} {section}"
        );
    }
    // vfork on the stack of the parent needs asyncify; a program without anything is told the same
    assert_eq!(
        ends_with(EngineFork::Marked, &program("", false)),
        Ok(NOSYS)
    );
}

#[test]
fn the_bytes_of_the_mark_behind_a_finished_file_are_a_custom_section() {
    let mut file = wasmer::wat2wasm(program("", true).as_bytes())
        .unwrap()
        .into_owned();
    file.extend([0, 18, 17]);
    file.extend(b"wasix.engine_fork");
    let module = Module::new(&engine(EngineFork::Marked), &file).unwrap();
    assert_eq!(module.custom_sections(ENGINE_FORK_SECTION).count(), 1);
    assert!(!module.info().unwind_imports.is_empty());
}

/// A cached module that another compiler made is only good when it can do what the engine
/// would give it. One that can do more is.
#[tokio::test]
async fn a_cached_module_without_the_code_for_fork_is_compiled_again() {
    use std::borrow::Cow;
    use wasmer_wasix::runtime::{
        ModuleInput, load_module,
        module_cache::{HashedModuleData, ModuleCache, SharedCache},
    };

    let mark = format!(r#"(@custom "{ENGINE_FORK_SECTION}" "")"#);
    let here = engine(EngineFork::Marked);
    for (section, elsewhere, forks) in [
        // it asks for fork, and the other compiler added nothing
        (mark.as_str(), EngineFork::Never, true),
        // it asks for nothing: the cached one is taken as it is
        ("", EngineFork::Never, false),
        ("", EngineFork::All, true),
    ] {
        let wasm = wasmer::wat2wasm(program(section, true).as_bytes())
            .unwrap()
            .into_owned();
        let data = HashedModuleData::new(wasm.clone());
        let other = Module::new(&engine(elsewhere), &wasm).unwrap();
        let cache = SharedCache::default();
        cache.save(*data.hash(), &here, &other).await.unwrap();

        let loaded = load_module(
            &here,
            &cache,
            ModuleInput::Hashed(Cow::Borrowed(&data)),
            None,
        )
        .await
        .unwrap();
        let cached = cache.load(*data.hash(), &here).await.unwrap();
        for module in [loaded, cached] {
            assert_eq!(
                !module.info().unwind_imports.is_empty(),
                forks,
                "{elsewhere:?} {section}"
            );
        }
    }
}
