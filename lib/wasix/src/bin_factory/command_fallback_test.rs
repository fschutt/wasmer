//! A spawn of `/bin/<name>` or `/usr/bin/<name>` with no file there runs the
//! package command registered under `<name>`. A package mounted at `/bin`
//! (gawk, m4 and make do this) hides the files the other packages' commands
//! would get, and `popen`/`system` still spawn `/bin/sh -c ...`.

use std::{path::Path, sync::Arc};

use once_cell::sync::OnceCell;
use shared_buffer::OwnedBuffer;
use virtual_fs::{AsyncWriteExt, FileSystem, Pipe, RootFileSystemBuilder, TmpFileSystem};
use wasmer::Engine;
use wasmer_config::package::PackageId;
use wasmer_types::ModuleHash;

use crate::{
    SpawnError, WasiEnv, WasiEnvBuilder,
    bin_factory::{BinaryPackage, BinaryPackageCommand},
    os::task::{TaskJoinHandle, thread::WasiThreadHandle},
};

/// A WASI command that writes "ok\n" to stdout and exits 0: the `sh -c 'echo ok'` of this test.
const ECHO_OK: &str = r#"(module
  (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 16) "ok\n")
  (func (export "_start")
    (i32.store (i32.const 0) (i32.const 16))
    (i32.store (i32.const 4) (i32.const 3))
    (drop (call $fd_write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)))))"#;

fn package_with_sh() -> BinaryPackage {
    let id = PackageId::new_named("test/sh", "1.0.0".parse().unwrap());
    let atom = wasmer::wat2wasm(ECHO_OK.as_bytes()).unwrap().into_owned();
    let command = BinaryPackageCommand::new(
        "sh".to_string(),
        serde_json::from_value(serde_json::json!({
            "runner": "wasi",
            "annotations": { "wasi": { "atom": "sh" } }
        }))
        .unwrap(),
        OwnedBuffer::from(atom),
        ModuleHash::random(),
        None,
        id.clone(),
        id.clone(),
    );
    BinaryPackage {
        id,
        package_ids: vec![],
        webc_version: webc::Version::V3,
        when_cached: None,
        entrypoint_cmd: Some("sh".to_string()),
        hash: OnceCell::new(),
        package_mounts: None,
        commands: vec![command],
        uses: vec![],
        additional_host_mapped_directories: vec![],
    }
}

/// An env whose stdout is the returned pipe, with an empty file system mounted
/// at each of `mounts` before `sh`'s package is used.
async fn env_with_sh(mounts: &[(&str, Arc<TmpFileSystem>)]) -> (WasiEnv, Pipe) {
    let (stdout, seen) = Pipe::channel();
    let env = WasiEnvBuilder::new("parent")
        .engine(Engine::default())
        .stdout(Box::new(stdout))
        .fs(
            Arc::new(RootFileSystemBuilder::default().build_tmp_ext(&["/bin"]))
                as Arc<dyn FileSystem + Send + Sync>,
        )
        .build()
        .unwrap();
    for (path, fs) in mounts {
        env.state
            .fs
            .root_fs
            .root()
            .mount(Path::new(path), fs.clone())
            .unwrap();
    }
    env.use_package_async(&package_with_sh()).await.unwrap();
    (env, seen)
}

/// Spawns `path` as `proc_spawn` does: a forked env with its own args. The
/// returned thread handle keeps the child's process alive; hold it until the
/// child has finished.
async fn spawn(
    env: &WasiEnv,
    path: &str,
    args: &[&str],
) -> Result<(TaskJoinHandle, WasiThreadHandle), SpawnError> {
    let (mut child, handle) = env.fork().unwrap();
    let mut state = env.state.fork();
    state.args = std::sync::Mutex::new(args.iter().map(|a| a.to_string()).collect());
    child.state = Arc::new(state);
    let task = env.bin_factory.spawn(path.to_string(), None, child).await?;
    Ok((task, handle))
}

#[tokio::test]
async fn a_bin_path_without_a_file_runs_the_registered_command() {
    let (env, mut seen) = env_with_sh(&[("/bin", Arc::new(TmpFileSystem::new()))]).await;
    // The mount hides the file, as `--use gawk` does on 7.6.0.
    assert!(env.state.fs.root_fs.metadata(Path::new("/bin/sh")).is_err());

    let (mut task, _child) = spawn(&env, "/bin/sh", &["/bin/sh", "-c", "echo ok"])
        .await
        .expect("/bin/sh must run the registered sh");
    let code = task.wait_finished().await.unwrap();
    assert!(code.is_success(), "{code:?}");

    let mut out = [0u8; 8];
    let n = seen.try_read(&mut out).unwrap_or(0);
    assert_eq!(&out[..n], b"ok\n");
}

#[tokio::test]
async fn a_usr_bin_path_without_a_file_runs_the_registered_command() {
    let (env, _seen) = env_with_sh(&[("/usr/bin", Arc::new(TmpFileSystem::new()))]).await;
    assert!(
        env.state
            .fs
            .root_fs
            .metadata(Path::new("/usr/bin/sh"))
            .is_err()
    );
    let (mut task, _child) = spawn(&env, "/usr/bin/sh", &["sh"]).await.unwrap();
    assert!(task.wait_finished().await.unwrap().is_success());
}

#[tokio::test]
async fn a_name_nobody_registered_is_not_found() {
    let (env, _seen) = env_with_sh(&[("/bin", Arc::new(TmpFileSystem::new()))]).await;
    let Err(err) = spawn(&env, "/bin/bash", &["bash"]).await else {
        panic!("/bin/bash ran")
    };
    assert!(matches!(err, SpawnError::BinaryNotFound { .. }), "{err:?}");
    // Only /bin and /usr/bin stand for command names.
    let Err(err) = spawn(&env, "/opt/sh", &["sh"]).await else {
        panic!("/opt/sh ran")
    };
    assert!(matches!(err, SpawnError::BinaryNotFound { .. }), "{err:?}");
}

#[tokio::test]
async fn a_file_that_does_not_load_is_no_reason_to_run_the_command() {
    let usr_bin = Arc::new(TmpFileSystem::new());
    let (env, _seen) = env_with_sh(&[("/usr/bin", usr_bin.clone())]).await;
    let mut file = usr_bin
        .new_open_options()
        .write(true)
        .create(true)
        .open(Path::new("/sh"))
        .unwrap();
    file.write_all(b"not a program").await.unwrap();
    drop(file);
    assert!(spawn(&env, "/usr/bin/sh", &["sh"]).await.is_err());
}
