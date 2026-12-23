#![cfg(any(target_os = "linux", target_os = "macos"))]
//! The locks of a program hold between instances of the engine that have the same folder of the
//! host, and between them and a program of the host. When the process of an instance is killed,
//! they are gone.

use std::{
    env, fs, io,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant},
};

use wasmer::Module;
use wasmer_types::ModuleHash;
use wasmer_wasix::runners::{
    MappedDirectory,
    wasi::{RuntimeOrEngine, WasiRunner},
};

const INSTANCES: usize = 4;
const ROUNDS: usize = 1000;

/// Which lock the program takes.
#[derive(Debug, Clone, Copy)]
enum Lock {
    /// `fd_flock`: `LOCK_EX`, `LOCK_UN`.
    Flock,
    /// `fd_lock_range`: `F_SETLKW` with a lock to write on the first eight bytes.
    Range,
}

impl Lock {
    /// Asks for the same lock as a program of the host, without waiting. It stays until `file`
    /// is closed.
    fn held_elsewhere(self, file: &fs::File) -> bool {
        // SAFETY: calls on an open descriptor; the record is one of the C library.
        let result = unsafe {
            match self {
                Lock::Flock => libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB),
                Lock::Range => {
                    let mut record: libc::flock = std::mem::zeroed();
                    record.l_type = libc::F_WRLCK as _;
                    record.l_whence = libc::SEEK_SET as _;
                    record.l_len = 8;
                    libc::fcntl(file.as_raw_fd(), libc::F_OFD_SETLK, &record)
                }
            }
        };
        if result == 0 {
            return false;
        }
        let error = io::Error::last_os_error();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{error}");
        true
    }
}

/// When the program gives the lock back.
#[derive(Debug, Clone, Copy)]
enum Hold {
    /// After each of `ROUNDS` changes.
    EachRound,
    /// Never: after the first change it does nothing any more, and does not end.
    ForEver,
}

/// Adds one to the number at the start of `/shared/counter`: reads it, writes it back, and has
/// the lock meanwhile.
fn program(engine: &wasmer::Engine, lock: Lock, hold: Hold) -> Module {
    let (take, give) = match lock {
        Lock::Flock => (
            "(call $flock (local.get $fd) (i32.const 2))",
            "(call $flock (local.get $fd) (i32.const 8))",
        ),
        Lock::Range => (
            "(call $range (local.get $fd) (i32.const 2) (i32.const 64))",
            "(call $range (local.get $fd) (i32.const 1) (i32.const 96))",
        ),
    };
    let text = r#"
    (module
        (import "wasi_snapshot_preview1" "path_open"
            (func $open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
        (import "wasi_snapshot_preview1" "fd_pread"
            (func $read (param i32 i32 i32 i64 i32) (result i32)))
        (import "wasi_snapshot_preview1" "fd_pwrite"
            (func $write (param i32 i32 i32 i64 i32) (result i32)))
        (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
        (import "wasix_32v1" "fd_flock" (func $flock (param i32 i32) (result i32)))
        (import "wasix_32v1" "fd_lock_range" (func $range (param i32 i32 i32) (result i32)))
        (memory (export "memory") 1)
        (data (i32.const 0) "shared/counter")
        (data (i32.const 32) "\80\00\00\00\08\00\00\00") ;; eight bytes at 128
        (data (i32.const 64) "\01") ;; a lock to write
        (data (i32.const 80) "\08") ;; of eight bytes
        (data (i32.const 96) "\02") ;; no lock
        (data (i32.const 112) "\08") ;; on eight bytes
        ;; an error ends the program with its number
        (func $ok (param i32)
            (if (local.get 0) (then (call $exit (local.get 0)))))
        (func (export "_start") (local $fd i32) (local $round i32)
            (call $ok (call $open (i32.const 3) (i32.const 0) (i32.const 0) (i32.const 14)
                (i32.const 0) (i64.const 0x1fffffff) (i64.const 0x1fffffff) (i32.const 0) (i32.const 200)))
            (local.set $fd (i32.load (i32.const 200)))
            (loop $again
                (call $ok TAKE)
                (call $ok (call $read (local.get $fd) (i32.const 32) (i32.const 1) (i64.const 0) (i32.const 204)))
                (i64.store (i32.const 128) (i64.add (i64.load (i32.const 128)) (i64.const 1)))
                (call $ok (call $write (local.get $fd) (i32.const 32) (i32.const 1) (i64.const 0) (i32.const 204)))
                AFTER
                (call $ok GIVE)
                (local.set $round (i32.add (local.get $round) (i32.const 1)))
                (br_if $again (i32.lt_u (local.get $round) (i32.const ROUNDS))))))
    "#
    .replace("TAKE", take)
    .replace("GIVE", give)
    .replace(
        "AFTER",
        match hold {
            Hold::EachRound => "",
            Hold::ForEver => "(loop $ever (br $ever))",
        },
    )
    .replace("ROUNDS", &ROUNDS.to_string());
    Module::new(engine, text).unwrap()
}

/// One instance of the engine, with a runtime and a table of locks of its own.
fn run(folder: &Path, lock: Lock, hold: Hold) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let _guard = runtime.enter();
    let engine = wasmer::Engine::default();
    let module = program(&engine, lock, hold);
    WasiRunner::new()
        .with_mapped_directories([MappedDirectory {
            host: folder.to_path_buf(),
            guest: "/shared".to_owned(),
        }])
        .run_wasm(
            RuntimeOrEngine::Engine(engine),
            "counter",
            module,
            ModuleHash::random(),
        )
}

fn number(counter: &Path) -> u64 {
    u64::from_le_bytes(fs::read(counter).unwrap().try_into().unwrap())
}

#[test]
fn several_instances_lose_no_change_of_a_shared_file() {
    for lock in [Lock::Flock, Lock::Range] {
        let (folder, counter) = folder();
        thread::scope(|scope| {
            let programs: Vec<_> = (0..INSTANCES)
                .map(|_| scope.spawn(|| run(folder.path(), lock, Hold::EachRound)))
                .collect();
            for program in programs {
                program.join().unwrap().unwrap();
            }
        });
        assert_eq!(number(&counter), (INSTANCES * ROUNDS) as u64, "{lock:?}");
    }
}

/// A new folder with a counter that is 0.
fn folder() -> (tempfile::TempDir, PathBuf) {
    let folder = tempfile::tempdir().unwrap();
    let counter = folder.path().join("counter");
    fs::write(&counter, 0u64.to_le_bytes()).unwrap();
    (folder, counter)
}

fn open(counter: &Path) -> fs::File {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(counter)
        .unwrap()
}

#[test]
fn a_program_waits_for_the_lock_of_a_program_of_the_host() {
    for lock in [Lock::Flock, Lock::Range] {
        let (folder, counter) = folder();
        let held = open(&counter);
        assert!(!lock.held_elsewhere(&held));
        thread::scope(|scope| {
            let program = scope.spawn(|| run(folder.path(), lock, Hold::EachRound));
            thread::sleep(Duration::from_millis(1500));
            assert!(!program.is_finished());
            // one that goes past the lock counts here
            assert_eq!(number(&counter), 0, "{lock:?}");
            drop(held);
            program.join().unwrap().unwrap();
        });
        assert_eq!(number(&counter), ROUNDS as u64, "{lock:?}");
    }
}

const KILLED: &str = "WASIX_HOST_LOCKS_KILLED";

/// This test starts itself again, as the process that takes the lock and is killed.
#[test]
fn the_locks_of_a_killed_engine_are_gone() {
    if let Some(order) = env::var_os(KILLED) {
        let order = order.into_string().unwrap();
        let (lock, folder) = order.split_once(' ').unwrap();
        let lock = match lock {
            "flock" => Lock::Flock,
            _ => Lock::Range,
        };
        run(Path::new(folder), lock, Hold::ForEver).unwrap();
        unreachable!("the program does not end");
    }
    for (lock, name) in [(Lock::Flock, "flock"), (Lock::Range, "range")] {
        let (folder, counter) = folder();
        let mut engine = Command::new(env::current_exe().unwrap())
            .args(["--exact", "the_locks_of_a_killed_engine_are_gone"])
            .env(KILLED, format!("{name} {}", folder.path().display()))
            .spawn()
            .unwrap();
        let begin = Instant::now();
        while number(&counter) == 0 {
            assert!(engine.try_wait().unwrap().is_none(), "it ended by itself");
            assert!(begin.elapsed() < Duration::from_secs(120));
            thread::sleep(Duration::from_millis(5));
        }
        let file = open(&counter);
        assert!(lock.held_elsewhere(&file), "{lock:?}");
        engine.kill().unwrap();
        engine.wait().unwrap();
        assert!(!lock.held_elsewhere(&file), "{lock:?}");
    }
}
