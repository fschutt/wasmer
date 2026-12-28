#![cfg(target_os = "linux")]

//! Paths that end with no name (`.`, `..`, `/`, nothing) or with a slash, for every call
//! that makes, moves or removes the entry a path ends with. The kernel of this machine
//! gets the same call on a copy of the same tree: the error and what is left have to be
//! the same. Each call has a time limit, because `rmdir("folder/.")` once waited for
//! itself, and then every program that came to that folder waited too.

use std::{ffi::CString, fs, path::Path, sync::mpsc, time::Duration};

use wasmer::Module;
use wasmer_types::ModuleHash;
use wasmer_wasix::runners::{
    MappedDirectory,
    wasi::{RuntimeOrEngine, WasiRunner},
};
use wasmer_wasix::{WasiError, WasiRuntimeError};

const LIMIT: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, Debug)]
enum Call {
    Rmdir,
    Unlink,
    RenameFrom,
    RenameFileTo,
    RenameFolderTo,
    LinkFrom,
    LinkTo,
    Symlink,
}

const CALLS: [Call; 8] = [
    Call::Rmdir,
    Call::Unlink,
    Call::RenameFrom,
    Call::RenameFileTo,
    Call::RenameFolderTo,
    Call::LinkFrom,
    Call::LinkTo,
    Call::Symlink,
];

impl Call {
    /// The two paths of the call; `path` is the one that is tried.
    fn paths(self, path: &str) -> (&str, &str) {
        match self {
            Call::Rmdir | Call::Unlink => (path, ""),
            Call::RenameFrom | Call::LinkFrom => (path, "/data/new"),
            Call::RenameFileTo | Call::LinkTo => ("/data/file", path),
            Call::RenameFolderTo => ("/data/full", path),
            Call::Symlink => ("file", path),
        }
    }
}

/// Relative ones start in `/data/a`.
const PATHS: [&str; 24] = [
    "",
    "/",
    ".",
    "./",
    "..",
    "../",
    "/data/a/.",
    "/data/a/./",
    "/data/a/..",
    "/data/a/",
    "/data/full/.",
    "/data/full/here/",
    "/data/full/here/.",
    "/data/to-a/",
    "/data/to-a/.",
    "/data/file/",
    "/data/file/.",
    "/data/none/",
    "/data/none/.",
    "/data/none/..",
    // names below a link to a folder
    "/data/full/here/inside",
    "/data/full/here/new",
    "/data/to-a/new",
    "/data/file/new",
];

/// Where the engine still says something else than the kernel: a slash behind the name of
/// something that is no folder. One that is mended has to go from this list.
const OTHER_ANSWERS: &[(Call, &str)] = &[
    (Call::Unlink, "/data/full/here/"),
    (Call::Unlink, "/data/to-a/"),
    (Call::RenameFrom, "/data/full/here/"),
    (Call::RenameFrom, "/data/to-a/"),
    (Call::RenameFileTo, "/data/a/"),
    (Call::RenameFileTo, "/data/full/here/"),
    (Call::RenameFileTo, "/data/to-a/"),
    (Call::RenameFileTo, "/data/file/"),
    (Call::RenameFileTo, "/data/none/"),
    (Call::LinkTo, "/data/none/"),
    (Call::Symlink, "/data/none/"),
];

fn tree(root: &Path) {
    fs::create_dir(root.join("a")).unwrap();
    fs::create_dir(root.join("full")).unwrap();
    fs::write(root.join("full/inside"), "inside").unwrap();
    fs::write(root.join("file"), "content").unwrap();
    std::os::unix::fs::symlink(".", root.join("full/here")).unwrap();
    std::os::unix::fs::symlink("a", root.join("to-a")).unwrap();
}

fn left(root: &Path) -> Vec<String> {
    let mut names = Vec::new();
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            let name = path.strip_prefix(root).unwrap().display().to_string();
            let kind = fs::symlink_metadata(&path).unwrap().file_type();
            if kind.is_symlink() {
                names.push(format!(
                    "{name} -> {}",
                    fs::read_link(&path).unwrap().display()
                ));
            } else if kind.is_dir() {
                names.push(format!("{name}/"));
                folders.push(path);
            } else {
                names.push(format!("{name}: {}", fs::read_to_string(&path).unwrap()));
            }
        }
    }
    names.sort();
    names
}

/// The name of the error that the kernel gives for the call in `root`, with `root` as `/data`.
fn kernel(root: &Path, call: Call, path: &str) -> String {
    let own = |path: &str| match path.strip_prefix("/data") {
        Some(rest) => CString::new(format!("{}{rest}", root.display())).unwrap(),
        None => CString::new(path).unwrap(),
    };
    let (first, second) = call.paths(path);
    let (first, second) = (own(first), own(second));
    let folder = CString::new(root.join("a").to_str().unwrap()).unwrap();
    // SAFETY: the paths are strings of C that live until the end of the function
    let done = unsafe {
        let base = libc::open(folder.as_ptr(), libc::O_DIRECTORY | libc::O_CLOEXEC);
        assert!(base >= 0);
        let (first, second) = (first.as_ptr(), second.as_ptr());
        let done = match call {
            Call::Rmdir => libc::unlinkat(base, first, libc::AT_REMOVEDIR),
            Call::Unlink => libc::unlinkat(base, first, 0),
            Call::RenameFrom | Call::RenameFileTo | Call::RenameFolderTo => {
                libc::renameat(base, first, base, second)
            }
            Call::LinkFrom | Call::LinkTo => libc::linkat(base, first, base, second, 0),
            Call::Symlink => libc::symlinkat(first, base, second),
        };
        let error = std::io::Error::last_os_error();
        libc::close(base);
        if done == 0 { Ok(()) } else { Err(error) }
    };
    match done.map_err(|error| error.raw_os_error().unwrap()) {
        Ok(()) => "success".to_string(),
        Err(libc::EBUSY) => "busy".to_string(),
        Err(libc::EEXIST) => "exist".to_string(),
        Err(libc::EINVAL) => "inval".to_string(),
        Err(libc::EISDIR) => "isdir".to_string(),
        Err(libc::ENOENT) => "noent".to_string(),
        Err(libc::ENOTDIR) => "notdir".to_string(),
        Err(libc::ENOTEMPTY) => "notempty".to_string(),
        Err(libc::EPERM) => "perm".to_string(),
        Err(other) => format!("errno {other}"),
    }
}

fn errno_name(code: i32) -> String {
    match code {
        0 => "success".to_string(),
        10 => "busy".to_string(),
        20 => "exist".to_string(),
        28 => "inval".to_string(),
        31 => "isdir".to_string(),
        44 => "noent".to_string(),
        54 => "notdir".to_string(),
        55 => "notempty".to_string(),
        63 => "perm".to_string(),
        other if other > 100 => format!("no folder to start from, errno {}", other - 100),
        other => format!("wasi errno {other}"),
    }
}

/// A program that opens `/data/a`, makes the call from there, looks at the folder again
/// and ends with the errno of the call.
fn program(call: Call, path: &str) -> String {
    let (first, second) = call.paths(path);
    let (one, two) = (first.len(), second.len());
    let made = match call {
        Call::Rmdir => format!("(call $rmdir (local.get $at) (i32.const 0) (i32.const {one}))"),
        Call::Unlink => format!("(call $unlink (local.get $at) (i32.const 0) (i32.const {one}))"),
        Call::RenameFrom | Call::RenameFileTo | Call::RenameFolderTo => format!(
            "(call $rename (local.get $at) (i32.const 0) (i32.const {one})
                           (local.get $at) (i32.const 100) (i32.const {two}))"
        ),
        Call::LinkFrom | Call::LinkTo => format!(
            "(call $link (local.get $at) (i32.const 0) (i32.const 0) (i32.const {one})
                         (local.get $at) (i32.const 100) (i32.const {two}))"
        ),
        Call::Symlink => format!(
            "(call $symlink (i32.const 0) (i32.const {one})
                            (local.get $at) (i32.const 100) (i32.const {two}))"
        ),
    };
    format!(
        r#"
        (module
            (import "wasi_snapshot_preview1" "path_open"
                (func $open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
            (import "wasi_snapshot_preview1" "path_remove_directory"
                (func $rmdir (param i32 i32 i32) (result i32)))
            (import "wasi_snapshot_preview1" "path_unlink_file"
                (func $unlink (param i32 i32 i32) (result i32)))
            (import "wasi_snapshot_preview1" "path_rename"
                (func $rename (param i32 i32 i32 i32 i32 i32) (result i32)))
            (import "wasi_snapshot_preview1" "path_link"
                (func $link (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
            (import "wasi_snapshot_preview1" "path_symlink"
                (func $symlink (param i32 i32 i32 i32 i32) (result i32)))
            (import "wasi_snapshot_preview1" "path_filestat_get"
                (func $stat (param i32 i32 i32 i32 i32) (result i32)))
            (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "{first}")
            (data (i32.const 100) "{second}")
            (data (i32.const 200) "/data/a")
            (func (export "_start") (local $at i32) (local $errno i32)
                ;; as a folder is opened for reading: every right but those that write to a file
                (local.set $errno
                    (call $open (i32.const 3) (i32.const 0) (i32.const 200) (i32.const 7)
                                (i32.const 2) (i64.const 0x1fbffebe) (i64.const 0x1fbffebe)
                                (i32.const 0) (i32.const 300)))
                (if (local.get $errno)
                    (then (call $exit (i32.add (i32.const 100) (local.get $errno)))))
                (local.set $at (i32.load (i32.const 300)))
                (local.set $errno {made})
                (drop (call $stat (i32.const 3) (i32.const 0) (i32.const 200) (i32.const 7)
                                  (i32.const 400)))
                (call $exit (local.get $errno))))
        "#
    )
}

/// The errno of the call in the engine, or why there is none.
fn engine_says(engine: &wasmer::Engine, root: &Path, call: Call, path: &str) -> String {
    let module = Module::new(engine, program(call, path)).unwrap();
    let (engine, host) = (engine.clone(), root.to_path_buf());
    let (tell, told) = mpsc::channel();
    // a call without an answer keeps its thread, and the test goes on
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = runtime.enter();
        let result = WasiRunner::new()
            .with_mapped_directories([MappedDirectory {
                guest: "/data".into(),
                host,
            }])
            .run_wasm(
                RuntimeOrEngine::Engine(engine),
                "path-names",
                module,
                ModuleHash::random(),
            );
        let said = match result {
            Ok(()) => errno_name(0),
            Err(error) => {
                let code = error.chain().find_map(|cause| {
                    cause
                        .downcast_ref::<WasiError>()
                        .and_then(|error| match error {
                            WasiError::Exit(code) => Some(code.raw()),
                            _ => None,
                        })
                        .or_else(|| {
                            let error = cause.downcast_ref::<WasiRuntimeError>()?;
                            error.as_exit_code().map(|code| code.raw())
                        })
                });
                code.map_or_else(|| format!("{error:?}"), errno_name)
            }
        };
        let _ = tell.send(said);
    });
    told.recv_timeout(LIMIT)
        .unwrap_or_else(|_| format!("no answer in {} s", LIMIT.as_secs()))
}

#[test]
fn a_path_that_ends_with_no_name_gets_the_answer_of_the_kernel() {
    let engine = wasmer::Engine::default();
    let mut wrong = Vec::new();
    let mut tried = 0;
    for call in CALLS {
        for path in PATHS {
            // not in /tmp: where that is a file system of its own, the
            // kernel answers for `/` that it is another device
            let folder = || tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
            let (ours, theirs) = (folder(), folder());
            tree(ours.path());
            tree(theirs.path());
            let want = kernel(theirs.path(), call, path);
            let got = engine_says(&engine, ours.path(), call, path);
            tried += 1;
            let same = got == want && left(ours.path()) == left(theirs.path());
            let known = OTHER_ANSWERS
                .iter()
                .any(|(c, p)| *c as u8 == call as u8 && *p == path);
            if same == known || got.starts_with("no answer") {
                wrong.push(format!(
                    "{call:?} {path:?}: the engine says {got}, the kernel {want}; left {:?}, by the kernel {:?}",
                    left(ours.path()),
                    left(theirs.path())
                ));
            }
        }
    }
    assert_eq!(tried, CALLS.len() * PATHS.len());
    assert!(
        wrong.is_empty(),
        "{} of {tried}:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}
