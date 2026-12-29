#![cfg(not(target_family = "wasm"))]

use std::{path::Path, sync::Arc};

use virtual_fs::{AsyncReadExt, AsyncWriteExt, FileSystem, mem_fs};
use wasmer::Module;
use wasmer_types::ModuleHash;
use wasmer_wasix::runners::{
    MappedDirectory,
    wasi::{RuntimeOrEngine, WasiRunner},
};

/// Runs a program that gives `/data/first.txt` a second name twice, and removes one of the
/// two names each time. `mount` puts the folder `/data` into the runner. At the end the
/// file is there as `/data/second.txt` only.
///
/// The exit code names the check that failed:
/// 1 `path_link`, 2 and 3 `path_filestat_get` of the two names, 4 the two names have different inodes,
/// 5 `path_unlink_file` of the new name, 6 the new name is still there, 7 the old name is gone,
/// 8 the second `path_link`, 9 `path_unlink_file` of the old name, 10 the old name is still there,
/// 11 the new name is gone.
fn link_and_unlink(mount: impl FnOnce(&mut WasiRunner)) {
    let engine = wasmer::Engine::default();
    let module = Module::new(
        &engine,
        r#"
        (module
            (import "wasi_snapshot_preview1" "path_link"
                (func $link (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
            (import "wasi_snapshot_preview1" "path_unlink_file"
                (func $unlink (param i32 i32 i32) (result i32)))
            (import "wasi_snapshot_preview1" "path_filestat_get"
                (func $stat (param i32 i32 i32 i32 i32) (result i32)))
            (import "wasi_snapshot_preview1" "proc_exit"
                (func $exit (param i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "/data/first.txt")
            (data (i32.const 32) "/data/second.txt")

            (func $check (param $id i32) (param $got i32) (param $want i32)
                (if (i32.ne (local.get $got) (local.get $want))
                    (then (call $exit (local.get $id)))))

            (func $stat_first (param $buf i32) (result i32)
                (call $stat (i32.const 3) (i32.const 0) (i32.const 0) (i32.const 15) (local.get $buf)))
            (func $stat_second (param $buf i32) (result i32)
                (call $stat (i32.const 3) (i32.const 0) (i32.const 32) (i32.const 16) (local.get $buf)))
            (func $link_first_to_second (result i32)
                (call $link (i32.const 3) (i32.const 0) (i32.const 0) (i32.const 15)
                            (i32.const 3) (i32.const 32) (i32.const 16)))

            (func (export "_start")
                ;; the new name has the inode of the old name
                (call $check (i32.const 1) (call $link_first_to_second) (i32.const 0))
                (call $check (i32.const 2) (call $stat_first (i32.const 128)) (i32.const 0))
                (call $check (i32.const 3) (call $stat_second (i32.const 256)) (i32.const 0))
                (if (i64.ne (i64.load (i32.const 136)) (i64.load (i32.const 264)))
                    (then (call $exit (i32.const 4))))

                ;; removing the new name leaves the old name
                (call $check (i32.const 5)
                    (call $unlink (i32.const 3) (i32.const 32) (i32.const 16)) (i32.const 0))
                (call $check (i32.const 6) (call $stat_second (i32.const 256)) (i32.const 44)) ;; ENOENT
                (call $check (i32.const 7) (call $stat_first (i32.const 128)) (i32.const 0))

                ;; removing the old name leaves the new name
                (call $check (i32.const 8) (call $link_first_to_second) (i32.const 0))
                (call $check (i32.const 9)
                    (call $unlink (i32.const 3) (i32.const 0) (i32.const 15)) (i32.const 0))
                (call $check (i32.const 10) (call $stat_first (i32.const 128)) (i32.const 44))
                (call $check (i32.const 11) (call $stat_second (i32.const 256)) (i32.const 0)))
        )
        "#,
    )
    .unwrap();

    let mut runner = WasiRunner::new();
    mount(&mut runner);
    let result = runner.run_wasm(
        RuntimeOrEngine::Engine(engine),
        "hard-link",
        module,
        ModuleHash::random(),
    );
    if let Err(error) = result {
        panic!("a check of the program failed: {error:?}");
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
}

#[test]
fn a_host_hard_link_keeps_the_inode_and_unlink_removes_the_name_that_it_names() {
    let runtime = runtime();
    let _guard = runtime.enter();
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("first.txt"), "content").unwrap();

    link_and_unlink(|runner| {
        runner.with_mapped_directories([MappedDirectory {
            guest: "/data".into(),
            host: root.path().to_path_buf(),
        }]);
    });

    assert!(!root.path().join("first.txt").exists());
    assert_eq!(
        std::fs::read_to_string(root.path().join("second.txt")).unwrap(),
        "content"
    );
}

/// `ln first.txt second.txt; rm first.txt` in the file system in memory: the first name
/// is gone, also for the next program that looks into the folder.
#[test]
fn a_hard_link_in_memory_behaves_as_one_on_the_host() {
    let runtime = runtime();
    let _guard = runtime.enter();
    let fs = mem_fs::FileSystem::default();
    let mut first = fs
        .new_open_options()
        .create_new(true)
        .write(true)
        .open("/first.txt")
        .unwrap();
    runtime.block_on(first.write_all(b"content")).unwrap();
    drop(first);

    link_and_unlink(|runner| {
        runner.with_mount("/data".to_string(), Arc::new(fs.clone()));
    });

    assert!(fs.metadata(Path::new("/first.txt")).is_err());
    let mut second = fs
        .new_open_options()
        .read(true)
        .open("/second.txt")
        .unwrap();
    let mut text = String::new();
    runtime.block_on(second.read_to_string(&mut text)).unwrap();
    assert_eq!(text, "content");
}
