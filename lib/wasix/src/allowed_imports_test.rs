use std::{collections::BTreeMap, path::Path, sync::Arc};

use virtual_fs::{AsyncWriteExt, FileSystem};
use wasmer::{Engine, Function, Module, Store, imports, wat2wasm};
use wasmer_types::ModuleHash;

use super::{AllowedImports, ImportListError, ImportNotAllowed, functions_of_the_program};
use crate::{
    SpawnError, WasiEnv, WasiEnvBuilder,
    capabilities::Capabilities,
    runners::{
        MappedDirectory,
        wasi::{RuntimeOrEngine, WasiRunner},
    },
};

/// Writes one line, and has a function of the host that opens a socket.
const WITH_A_SOCKET: &str = r#"
    (module
        (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
        (import "wasix_32v1" "sock_open" (func (param i32 i32 i32 i32) (result i32)))
        (memory (export "memory") 1)
        (func (export "_start") (call $exit (i32.const 0))))
"#;

fn list(lines: &[&str]) -> AllowedImports {
    lines.join("\n").parse().unwrap()
}

fn not_allowed(module: &str, name: &str) -> ImportNotAllowed {
    ImportNotAllowed {
        module: module.to_owned(),
        name: name.to_owned(),
    }
}

#[test]
fn a_list_has_one_import_for_each_line() {
    let allowed = "wasi_snapshot_preview1.fd_write\nwasix_32v1.sock_open\n"
        .parse::<AllowedImports>()
        .unwrap();
    assert!(allowed.contains("wasix_32v1", "sock_open"));
    assert!(!allowed.contains("wasix_32v1", "fd_write"));
    assert!(!allowed.contains("wasix_32v1", "sock_open_raw"));
    assert!(!allowed.contains("wasix_32v1", "sock"));

    assert_eq!("".parse::<AllowedImports>(), Err(ImportListError::Empty));
    for (text, number, line) in [
        ("\n", 1, ""),
        ("wasix_32v1.sock_open\n\n", 2, ""),
        ("wasix_32v1", 1, "wasix_32v1"),
        (".sock_open", 1, ".sock_open"),
        ("wasix_32v1.", 1, "wasix_32v1."),
        ("a.b.c", 1, "a.b.c"),
        ("wasix_32v1.*", 1, "wasix_32v1.*"),
        ("wasix_32v1.sock_open ", 1, "wasix_32v1.sock_open "),
    ] {
        let line = line.to_owned();
        assert_eq!(
            text.parse::<AllowedImports>(),
            Err(ImportListError::NoImport { number, line }),
            "{text:?}"
        );
    }
}

#[test]
fn a_function_of_another_module_of_the_program_needs_no_line_and_one_of_the_host_does() {
    let mut store = Store::default();
    let module = Module::new(
        &store,
        r#"(module
            (import "env" "memory" (memory 1))
            (import "env" "of_the_program" (func))
            (import "env" "uv_cpu_info" (func)))"#,
    )
    .unwrap();
    let allowed = list(&["wasix_32v1.sock_open"]);
    let from_a_library = Function::new_typed(&mut store, || {});
    let from_the_host = Function::new_typed(&mut store, || {});

    let mut imports = imports! {
        "env" => {
            "of_the_program" => from_a_library.clone(),
            "uv_cpu_info" => from_a_library.clone(),
        }
    };
    let linked = functions_of_the_program(&module, &imports);
    assert_eq!(linked.len(), 2);
    assert_eq!(allowed.check(&module, &linked, &imports), Ok(()));

    // a part of the host puts its own function in the place of the one that the linker found
    imports.define("env", "uv_cpu_info", from_the_host);
    let wanted = Err(not_allowed("env", "uv_cpu_info"));
    assert_eq!(allowed.check(&module, &linked, &imports), wanted);
    assert_eq!(
        list(&["env.uv_cpu_info"]).check(&module, &linked, &imports),
        Ok(())
    );

    // without a linker each function comes from the host
    let wanted = Err(not_allowed("env", "of_the_program"));
    assert_eq!(allowed.check(&module, &BTreeMap::new(), &imports), wanted);
}

fn run(program: &str, allowed: AllowedImports, libraries: Option<&Path>) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = runtime.enter();
    let engine = Engine::default();
    let module = Module::new(&engine, program).unwrap();
    let mut runner = WasiRunner::new();
    runner.capabilities_mut().imports = Some(allowed);
    if let Some(libraries) = libraries {
        runner
            .with_mapped_directories([MappedDirectory {
                guest: "/libraries".to_owned(),
                host: libraries.to_owned(),
            }])
            .with_envs([("LD_LIBRARY_PATH", "/libraries")]);
    }
    runner
        .run_wasm(
            RuntimeOrEngine::Engine(engine),
            "program",
            module,
            ModuleHash::random(),
        )
        .map_err(|error| format!("{error:#}"))
}

#[test]
fn the_first_program_starts_only_when_all_its_functions_are_on_the_list() {
    let exit = "wasi_snapshot_preview1.proc_exit";
    run(WITH_A_SOCKET, list(&[exit, "wasix_32v1.sock_open"]), None).unwrap();

    let why = run(WITH_A_SOCKET, list(&[exit]), None).unwrap_err();
    assert!(why.contains("wasix_32v1.sock_open"), "{why}");
}

/// The program asks for `library.so`, and only the library wants a socket.
#[test]
fn a_library_is_compared_with_the_list_too() {
    let program = r#"
        (module
            (@dylink.0 (mem-info) (needed "library.so"))
            (import "env" "memory" (memory 1 1024))
            (import "env" "__indirect_function_table" (table 1 funcref))
            (import "env" "__stack_pointer" (global (mut i32)))
            (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
            (func (export "of_the_program"))
            (func (export "_start") (call $exit (i32.const 0))))
    "#;
    let library = r#"
        (module
            (@dylink.0 (mem-info))
            (import "env" "of_the_program" (func))
            (import "wasix_32v1" "sock_open" (func (param i32 i32 i32 i32) (result i32))))
    "#;
    let folder = tempfile::tempdir().unwrap();
    let library = wat2wasm(library.as_bytes()).unwrap();
    std::fs::write(folder.path().join("library.so"), library).unwrap();

    let exit = "wasi_snapshot_preview1.proc_exit";
    let both = list(&[exit, "wasix_32v1.sock_open"]);
    run(program, both, Some(folder.path())).unwrap();

    let why = run(program, list(&[exit]), Some(folder.path())).unwrap_err();
    assert!(why.contains("wasix_32v1.sock_open"), "{why}");
}

/// The environment of a program that can start `/bin/tool`.
async fn with_a_tool(allowed: AllowedImports) -> WasiEnv {
    let files = virtual_fs::mem_fs::FileSystem::default();
    files.create_dir(Path::new("/bin")).unwrap();
    let mut capabilities = Capabilities::default();
    capabilities.imports = Some(allowed);
    let mut builder = WasiEnvBuilder::new("shell")
        .engine(Engine::default())
        .capabilities(capabilities)
        .fs(Arc::new(files) as Arc<dyn FileSystem + Send + Sync>);
    builder.preopen_vfs_dirs(["/".to_string()]).unwrap();
    let env = builder.build().unwrap();

    let tool = wat2wasm(WITH_A_SOCKET.as_bytes()).unwrap();
    env.state
        .fs
        .root_fs
        .new_open_options()
        .create(true)
        .write(true)
        .open(Path::new("/bin/tool"))
        .unwrap()
        .write_all(&tool)
        .await
        .unwrap();
    env
}

/// `env` is taken from the shell, as `posix_spawn` does it. The second start takes the module from the cache.
#[tokio::test(flavor = "multi_thread")]
async fn a_program_that_the_guest_starts_is_compared_with_the_list_too() {
    let exit = "wasi_snapshot_preview1.proc_exit";
    let start = |env: &WasiEnv| {
        let factory = env.bin_factory.clone();
        let env = env.clone();
        async move { factory.spawn("/bin/tool".to_owned(), None, env).await }
    };

    let env = with_a_tool(list(&[exit, "wasix_32v1.sock_open"])).await;
    start(&env).await.unwrap().wait_finished().await.unwrap();

    let env = with_a_tool(list(&[exit])).await;
    for _ in 0..2 {
        match start(&env).await {
            Err(SpawnError::ImportNotAllowed(why)) => {
                assert_eq!(why, not_allowed("wasix_32v1", "sock_open"))
            }
            other => panic!("{other:?}"),
        }
    }
}
