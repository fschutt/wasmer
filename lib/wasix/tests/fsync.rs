#![cfg(not(target_family = "wasm"))]
//! `fsync` and `fdatasync` of a program reach the file system, and a file
//! opened with `O_SYNC` or `O_DSYNC` is synced after every write.

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use futures::future::BoxFuture;
use tokio::io::{AsyncRead, AsyncSeek, AsyncWrite, ReadBuf};
use virtual_fs::{
    FileOpener, FileSystem, Metadata, OpenOptions, OpenOptionsConfig, ReadDir, Result, VirtualFile,
    mem_fs,
};
use wasmer::Module;
use wasmer_types::ModuleHash;
use wasmer_wasix::runners::wasi::{RuntimeOrEngine, WasiRunner};

type Log = Arc<Mutex<Vec<String>>>;

/// A file system that writes down what it is asked to put on its disk.
#[derive(Debug, Clone, Default)]
struct Disk {
    files: mem_fs::FileSystem,
    log: Log,
}

impl FileSystem for Disk {
    fn readlink(&self, path: &Path) -> Result<PathBuf> {
        self.files.readlink(path)
    }
    fn read_dir(&self, path: &Path) -> Result<ReadDir> {
        self.files.read_dir(path)
    }
    fn create_dir(&self, path: &Path) -> Result<()> {
        self.files.create_dir(path)
    }
    fn remove_dir(&self, path: &Path) -> Result<()> {
        self.files.remove_dir(path)
    }
    fn rename<'a>(&'a self, from: &'a Path, to: &'a Path) -> BoxFuture<'a, Result<()>> {
        self.files.rename(from, to)
    }
    fn metadata(&self, path: &Path) -> Result<Metadata> {
        self.files.metadata(path)
    }
    fn symlink_metadata(&self, path: &Path) -> Result<Metadata> {
        self.files.symlink_metadata(path)
    }
    fn remove_file(&self, path: &Path) -> Result<()> {
        self.files.remove_file(path)
    }
    fn new_open_options(&self) -> OpenOptions<'_> {
        OpenOptions::new(self)
    }
    fn sync_dir(&self, path: &Path) -> Result<()> {
        self.log
            .lock()
            .unwrap()
            .push(format!("folder {}", path.display()));
        Ok(())
    }
}

impl FileOpener for Disk {
    fn open(
        &self,
        path: &Path,
        conf: &OpenOptionsConfig,
    ) -> Result<Box<dyn VirtualFile + Send + Sync + 'static>> {
        Ok(Box::new(DiskFile {
            file: self
                .files
                .new_open_options()
                .options(conf.clone())
                .open(path)?,
            name: path.file_name().unwrap().to_string_lossy().into_owned(),
            log: self.log.clone(),
        }))
    }
}

#[derive(Debug)]
struct DiskFile {
    file: Box<dyn VirtualFile + Send + Sync + 'static>,
    name: String,
    log: Log,
}

impl VirtualFile for DiskFile {
    fn last_accessed(&self) -> u64 {
        self.file.last_accessed()
    }
    fn last_modified(&self) -> u64 {
        self.file.last_modified()
    }
    fn created_time(&self) -> u64 {
        self.file.created_time()
    }
    fn size(&self) -> u64 {
        self.file.size()
    }
    fn set_len(&mut self, new_size: u64) -> Result<()> {
        self.file.set_len(new_size)
    }
    fn unlink(&mut self) -> Result<()> {
        self.file.unlink()
    }
    fn sync(&mut self, data_only: bool) -> Result<()> {
        let what = if data_only { "bytes" } else { "all" };
        self.log
            .lock()
            .unwrap()
            .push(format!("{what} of {} at {}", self.name, self.file.size()));
        Ok(())
    }
    fn poll_read_ready(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut *self.file).poll_read_ready(cx)
    }
    fn poll_write_ready(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut *self.file).poll_write_ready(cx)
    }
}

impl AsyncRead for DiskFile {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.file).poll_read(cx, buf)
    }
}

impl AsyncWrite for DiskFile {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut *self.file).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.file).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.file).poll_shutdown(cx)
    }
}

impl AsyncSeek for DiskFile {
    fn start_seek(mut self: Pin<&mut Self>, position: std::io::SeekFrom) -> std::io::Result<()> {
        Pin::new(&mut *self.file).start_seek(position)
    }
    fn poll_complete(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<u64>> {
        Pin::new(&mut *self.file).poll_complete(cx)
    }
}

const DSYNC: i32 = 2;
const NONBLOCK: i32 = 4;
const SYNC: i32 = 16;

fn program(engine: &wasmer::Engine) -> Module {
    let text = r#"
    (module
        (import "wasi_snapshot_preview1" "path_open"
            (func $open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
        (import "wasi_snapshot_preview1" "fd_write"
            (func $write (param i32 i32 i32 i32) (result i32)))
        (import "wasi_snapshot_preview1" "fd_sync" (func $sync (param i32) (result i32)))
        (import "wasi_snapshot_preview1" "fd_datasync" (func $datasync (param i32) (result i32)))
        (import "wasi_snapshot_preview1" "fd_fdstat_set_flags"
            (func $setfl (param i32 i32) (result i32)))
        (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
        (memory (export "memory") 1)
        (data (i32.const 0) "disk/plain")
        (data (i32.const 32) "disk/dsync")
        (data (i32.const 64) "disk/sync.")
        (data (i32.const 96) "disk")
        (data (i32.const 128) "\a0\00\00\00\05\00\00\00") ;; five bytes at 160
        (data (i32.const 160) "hello")
        (global $calls (mut i32) (i32.const 0))
        ;; a call that fails ends the program with 1000 times its number, plus the error
        (func $ok (param i32)
            (global.set $calls (i32.add (global.get $calls) (i32.const 1)))
            (if (local.get 0) (then
                (call $exit (i32.add (i32.mul (global.get $calls) (i32.const 1000)) (local.get 0))))))
        (func $file (param $name i32) (param $flags i32) (result i32)
            (call $ok (call $open (i32.const 3) (i32.const 0) (local.get $name) (i32.const 10)
                (i32.const 1) (i64.const 0x1fffffff) (i64.const 0x1fffffff) (local.get $flags) (i32.const 200)))
            (i32.load (i32.const 200)))
        (func $hello (param $fd i32)
            (call $ok (call $write (local.get $fd) (i32.const 128) (i32.const 1) (i32.const 204))))
        (func (export "_start") (local $fd i32)
            (local.set $fd (call $file (i32.const 0) (i32.const 0)))
            (call $hello (local.get $fd))
            (call $ok (call $datasync (local.get $fd)))
            (call $hello (local.get $fd))
            (call $ok (call $sync (local.get $fd)))
            (call $hello (local.get $fd))
            (local.set $fd (call $file (i32.const 32) (i32.const DSYNC)))
            (call $hello (local.get $fd))
            ;; fcntl(F_SETFL) does not take the flag away
            (call $ok (call $setfl (local.get $fd) (i32.const NONBLOCK)))
            (call $hello (local.get $fd))
            (local.set $fd (call $file (i32.const 64) (i32.const SYNC)))
            (call $hello (local.get $fd))
            (call $ok (call $open (i32.const 3) (i32.const 0) (i32.const 96) (i32.const 4)
                (i32.const 2) (i64.const 0x4012) (i64.const 0x4012) (i32.const 0) (i32.const 200)))
            (call $ok (call $sync (i32.load (i32.const 200))))))
    "#
    .replace("NONBLOCK", &NONBLOCK.to_string())
    .replace("DSYNC", &DSYNC.to_string())
    .replace("SYNC", &SYNC.to_string());
    Module::new(engine, text).unwrap()
}

#[test]
fn a_program_that_syncs_reaches_the_disk() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = runtime.enter();
    let disk = Disk::default();
    let engine = wasmer::Engine::default();
    let module = program(&engine);

    WasiRunner::new()
        .with_mount("/disk".to_string(), Arc::new(disk.clone()))
        .run_wasm(
            RuntimeOrEngine::Engine(engine),
            "fsync",
            module,
            ModuleHash::random(),
        )
        .unwrap();

    assert_eq!(
        *disk.log.lock().unwrap(),
        [
            "bytes of plain at 5",
            "all of plain at 10",
            // The third write of `plain` is on nobody's disk: nobody asked.
            "bytes of dsync at 5",
            "bytes of dsync at 10",
            "all of sync. at 5",
            "folder /",
        ]
    );
}
