//! Per-preopen `read`/`write`/`create` settings from `PreopenDirBuilder` must
//! hold no matter how a guest reaches the directory: through the virtual root
//! fd, an absolute path, or `..` from a sibling preopen.
#![cfg(all(feature = "host-fs", not(target_arch = "wasm32")))]

use std::path::PathBuf;
use std::sync::Arc;

use wasmer::{Instance, Memory, Module, Store, Value};
use wasmer_wasix::WasiEnvBuilder;
use wasmer_wasix::virtual_fs::{FileSystem, host_fs};
use wasmer_wasix::wasmer_wasix_types::types::__WASI_LOOKUP_SYMLINK_FOLLOW;
use wasmer_wasix::wasmer_wasix_types::wasi::{Errno, Fstflags, Oflags, Rights};

const VIRTUAL_ROOT_FD: i32 = 3;
const TARGET_CONTENTS: &[u8] = b"read-only input contents";
const SECRET_CONTENTS: &[u8] = b"TOP-SECRET";

const PATH_A: u32 = 1024;
const PATH_B: u32 = 2048;
const OUT: u32 = 4096;
const BUF: u32 = 8192;
const BUF_LEN: u32 = 4096;

const GUEST: &str = r#"
(module
  (import "wasi_snapshot_preview1" "fd_prestat_get" (func $fd_prestat_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_prestat_dir_name" (func $fd_prestat_dir_name (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_read" (func $fd_read (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_renumber" (func $fd_renumber (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_seek" (func $fd_seek (param i32 i64 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_tell" (func $fd_tell (param i32 i32) (result i32)))
  (import "wasix_32v1" "fd_pipe" (func $fd_pipe (param i32 i32) (result i32)))
  (import "wasix_32v1" "fd_flock" (func $fd_flock (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_fdstat_get" (func $fd_fdstat_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_renumber" (func $fd_renumber_stdio (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_readdir" (func $fd_readdir (param i32 i32 i32 i64 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_open" (func $path_open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_create_directory" (func $path_create_directory (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_remove_directory" (func $path_remove_directory (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_unlink_file" (func $path_unlink_file (param i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_rename" (func $path_rename (param i32 i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_symlink" (func $path_symlink (param i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_link" (func $path_link (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_filestat_get" (func $path_filestat_get (param i32 i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_filestat_set_times" (func $path_filestat_set_times (param i32 i32 i32 i32 i64 i64 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_readlink" (func $path_readlink (param i32 i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (export "fd_prestat_get" (func $fd_prestat_get))
  (export "fd_prestat_dir_name" (func $fd_prestat_dir_name))
  (export "fd_read" (func $fd_read))
  (export "fd_renumber" (func $fd_renumber))
  (export "fd_seek" (func $fd_seek))
  (export "fd_tell" (func $fd_tell))
  (export "fd_pipe" (func $fd_pipe))
  (export "fd_flock" (func $fd_flock))
  (export "fd_fdstat_get" (func $fd_fdstat_get))
  (export "fd_renumber_stdio" (func $fd_renumber_stdio))
  (export "fd_readdir" (func $fd_readdir))
  (export "path_open" (func $path_open))
  (export "path_create_directory" (func $path_create_directory))
  (export "path_remove_directory" (func $path_remove_directory))
  (export "path_unlink_file" (func $path_unlink_file))
  (export "path_rename" (func $path_rename))
  (export "path_symlink" (func $path_symlink))
  (export "path_link" (func $path_link))
  (export "path_filestat_get" (func $path_filestat_get))
  (export "path_filestat_set_times" (func $path_filestat_set_times))
  (export "path_readlink" (func $path_readlink))
)
"#;

/// A guest with three preopens: `input` is read-only, `private` is
/// write-only without create, and `output` has every permission.
struct Guest {
    runtime: tokio::runtime::Runtime,
    root: tempfile::TempDir,
    store: Store,
    instance: Instance,
    memory: Memory,
}

impl Guest {
    fn new() -> Self {
        Self::with_preopens(|builder| {
            builder
                .preopen_build(|p| p.directory("/input").alias("input").read(true))
                .unwrap()
                .preopen_build(|p| p.directory("/private").alias("private").write(true))
                .unwrap()
                .preopen_build(|p| {
                    p.directory("/output")
                        .alias("output")
                        .read(true)
                        .write(true)
                        .create(true)
                })
                .unwrap()
        })
    }

    /// Builds the host layout of [`Guest::new`] with different preopens.
    fn with_preopens(preopens: impl FnOnce(WasiEnvBuilder) -> WasiEnvBuilder) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = runtime.enter();

        let root = tempfile::tempdir().unwrap();
        let host = root.path();
        for dir in ["input/sub", "private", "output"] {
            std::fs::create_dir_all(host.join(dir)).unwrap();
        }
        std::fs::write(host.join("input/target.txt"), TARGET_CONTENTS).unwrap();
        std::fs::write(host.join("private/secret.txt"), SECRET_CONTENTS).unwrap();
        std::fs::write(host.join("output/mine.txt"), b"mine").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("secret.txt", host.join("private/link")).unwrap();

        let fs = host_fs::FileSystem::new(runtime.handle().clone(), host).unwrap();
        let mut store = Store::default();
        let module = Module::new(&store, GUEST).unwrap();
        let builder = WasiEnvBuilder::new("preopen-rights")
            .engine(store.engine().clone())
            .fs(Arc::new(fs) as Arc<dyn FileSystem + Send + Sync>);
        let (instance, _env) = preopens(builder).instantiate(module, &mut store).unwrap();
        let memory = instance.exports.get_memory("memory").unwrap().clone();

        Self {
            runtime,
            root,
            store,
            instance,
            memory,
        }
    }

    fn host(&self, path: &str) -> PathBuf {
        self.root.path().join(path)
    }

    fn call(&mut self, name: &str, args: &[Value]) -> Errno {
        let _guard = self.runtime.enter();
        let func = self.instance.exports.get_function(name).unwrap().clone();
        let result = func.call(&mut self.store, args).unwrap();
        Errno::try_from(result[0].unwrap_i32() as u16).unwrap()
    }

    fn write(&self, offset: u32, bytes: &[u8]) -> i32 {
        self.memory
            .view(&self.store)
            .write(offset as u64, bytes)
            .unwrap();
        bytes.len() as i32
    }

    fn read_u32(&self, offset: u32) -> u32 {
        let mut bytes = [0u8; 4];
        self.memory
            .view(&self.store)
            .read(offset as u64, &mut bytes)
            .unwrap();
        u32::from_le_bytes(bytes)
    }

    /// Finds a preopen by name the way wasi-libc does, via `fd_prestat_*`.
    fn preopen(&mut self, name: &str) -> i32 {
        for fd in 3..32 {
            if self.call("fd_prestat_get", &[Value::I32(fd), Value::I32(OUT as i32)])
                != Errno::Success
            {
                continue;
            }
            let len = self.read_u32(OUT + 4);
            assert_eq!(
                self.call(
                    "fd_prestat_dir_name",
                    &[
                        Value::I32(fd),
                        Value::I32(BUF as i32),
                        Value::I32(len as i32)
                    ]
                ),
                Errno::Success
            );
            let mut dir_name = vec![0u8; len as usize];
            self.memory
                .view(&self.store)
                .read(BUF as u64, &mut dir_name)
                .unwrap();
            if String::from_utf8_lossy(&dir_name).trim_matches('/') == name {
                return fd;
            }
        }
        panic!("no preopen named {name}");
    }

    fn path_open(&mut self, fd: i32, path: &str, oflags: Oflags, rights: Rights) -> Errno {
        let len = self.write(PATH_A, path.as_bytes());
        self.call(
            "path_open",
            &[
                Value::I32(fd),
                Value::I32(__WASI_LOOKUP_SYMLINK_FOLLOW as i32),
                Value::I32(PATH_A as i32),
                Value::I32(len),
                Value::I32(oflags.bits() as i32),
                Value::I64(rights.bits() as i64),
                Value::I64(0i64),
                Value::I32(0i32),
                Value::I32(OUT as i32),
            ],
        )
    }

    fn opened_fd(&self) -> i32 {
        self.read_u32(OUT) as i32
    }

    fn fd_read(&mut self, fd: i32) -> Errno {
        let mut iovec = BUF.to_le_bytes().to_vec();
        iovec.extend_from_slice(&BUF_LEN.to_le_bytes());
        self.write(OUT + 16, &iovec);
        self.call(
            "fd_read",
            &[
                Value::I32(fd),
                Value::I32((OUT + 16) as i32),
                Value::I32(1),
                Value::I32(OUT as i32),
            ],
        )
    }

    fn fd_readdir(&mut self, fd: i32) -> Errno {
        self.call(
            "fd_readdir",
            &[
                Value::I32(fd),
                Value::I32(BUF as i32),
                Value::I32(BUF_LEN as i32),
                Value::I64(0i64),
                Value::I32(OUT as i32),
            ],
        )
    }

    fn path_call(&mut self, name: &str, fd: i32, path: &str) -> Errno {
        let len = self.write(PATH_A, path.as_bytes());
        self.call(
            name,
            &[Value::I32(fd), Value::I32(PATH_A as i32), Value::I32(len)],
        )
    }

    fn path_rename(&mut self, old: (i32, &str), new: (i32, &str)) -> Errno {
        let old_len = self.write(PATH_A, old.1.as_bytes());
        let new_len = self.write(PATH_B, new.1.as_bytes());
        self.call(
            "path_rename",
            &[
                Value::I32(old.0),
                Value::I32(PATH_A as i32),
                Value::I32(old_len),
                Value::I32(new.0),
                Value::I32(PATH_B as i32),
                Value::I32(new_len),
            ],
        )
    }

    fn path_symlink(&mut self, target: &str, at: (i32, &str)) -> Errno {
        let target_len = self.write(PATH_A, target.as_bytes());
        let at_len = self.write(PATH_B, at.1.as_bytes());
        self.call(
            "path_symlink",
            &[
                Value::I32(PATH_A as i32),
                Value::I32(target_len),
                Value::I32(at.0),
                Value::I32(PATH_B as i32),
                Value::I32(at_len),
            ],
        )
    }

    fn path_link(&mut self, old: (i32, &str), new: (i32, &str)) -> Errno {
        let old_len = self.write(PATH_A, old.1.as_bytes());
        let new_len = self.write(PATH_B, new.1.as_bytes());
        self.call(
            "path_link",
            &[
                Value::I32(old.0),
                Value::I32(0i32),
                Value::I32(PATH_A as i32),
                Value::I32(old_len),
                Value::I32(new.0),
                Value::I32(PATH_B as i32),
                Value::I32(new_len),
            ],
        )
    }

    fn path_filestat_get(&mut self, fd: i32, path: &str) -> Errno {
        let len = self.write(PATH_A, path.as_bytes());
        self.call(
            "path_filestat_get",
            &[
                Value::I32(fd),
                Value::I32(0i32),
                Value::I32(PATH_A as i32),
                Value::I32(len),
                Value::I32(BUF as i32),
            ],
        )
    }

    fn path_filestat_set_mtime(&mut self, fd: i32, path: &str, mtime_ns: u64) -> Errno {
        self.path_filestat_set_times(fd, path, mtime_ns, Fstflags::SET_MTIM)
    }

    fn path_filestat_set_times(
        &mut self,
        fd: i32,
        path: &str,
        mtime_ns: u64,
        fst_flags: Fstflags,
    ) -> Errno {
        let len = self.write(PATH_A, path.as_bytes());
        self.call(
            "path_filestat_set_times",
            &[
                Value::I32(fd),
                Value::I32(0i32),
                Value::I32(PATH_A as i32),
                Value::I32(len),
                Value::I64(0i64),
                Value::I64(mtime_ns as i64),
                Value::I32(fst_flags.bits() as i32),
            ],
        )
    }

    fn path_readlink(&mut self, fd: i32, path: &str) -> Errno {
        let len = self.write(PATH_A, path.as_bytes());
        self.call(
            "path_readlink",
            &[
                Value::I32(fd),
                Value::I32(PATH_A as i32),
                Value::I32(len),
                Value::I32(BUF as i32),
                Value::I32(BUF_LEN as i32),
                Value::I32(OUT as i32),
            ],
        )
    }
}

/// The three ways to name a path inside another preopen.
#[derive(Clone, Copy)]
enum Via {
    VirtualRoot,
    AbsolutePath,
    ParentTraversal,
}

impl Via {
    /// Names `path`, given relative to the virtual root, from the writable
    /// `output` preopen or the virtual root fd.
    fn at(self, guest: &mut Guest, path: &str) -> (i32, String) {
        match self {
            Via::VirtualRoot => (VIRTUAL_ROOT_FD, path.to_owned()),
            Via::AbsolutePath => (guest.preopen("output"), format!("/{path}")),
            Via::ParentTraversal => (guest.preopen("output"), format!("../{path}")),
        }
    }
}

/// Generates one test per [`Via`] from a `|guest, via|` body.
macro_rules! via_tests {
    ($name:ident, |$guest:ident, $via:ident| $body:block) => {
        mod $name {
            use super::*;

            fn check($via: Via) {
                let mut $guest = Guest::new();
                let $guest = &mut $guest;
                $body
            }

            #[test]
            fn via_virtual_root() {
                check(Via::VirtualRoot);
            }

            #[test]
            fn via_absolute_path() {
                check(Via::AbsolutePath);
            }

            #[test]
            fn via_parent_traversal() {
                check(Via::ParentTraversal);
            }
        }
    };
}

/// `path_remove_directory` only sees directories already in the inode cache,
/// so resolve `input/sub` through the permitted `input` fd first.
fn cache_input_sub(guest: &mut Guest) {
    let input = guest.preopen("input");
    assert_eq!(guest.path_filestat_get(input, "sub"), Errno::Success);
}

/// Denials must come from a rights check, not an unrelated resolution failure.
fn assert_denied(errno: Errno, what: &str) {
    assert!(
        matches!(errno, Errno::Access | Errno::Xdev),
        "{what} returned {errno:?}, expected Access or Xdev"
    );
}

fn assert_target_untouched(guest: &Guest) {
    assert_eq!(
        std::fs::read(guest.host("input/target.txt")).unwrap(),
        TARGET_CONTENTS
    );
}

fn assert_absent(guest: &Guest, path: &str) {
    assert!(
        std::fs::symlink_metadata(guest.host(path)).is_err(),
        "{path} exists on the host"
    );
}

via_tests!(path_open_truncate_read_only, |guest, via| {
    let (fd, path) = via.at(guest, "input/target.txt");
    let errno = guest.path_open(fd, &path, Oflags::TRUNC, Rights::FD_WRITE);
    assert_denied(errno, "truncating input/target.txt");
    assert_target_untouched(guest);
});

via_tests!(path_open_create_in_read_only, |guest, via| {
    let (fd, path) = via.at(guest, "input/new.txt");
    let errno = guest.path_open(fd, &path, Oflags::CREATE, Rights::FD_WRITE);
    assert_denied(errno, "creating input/new.txt");
    assert_absent(guest, "input/new.txt");
});

via_tests!(path_open_read_write_only, |guest, via| {
    let (fd, path) = via.at(guest, "private/secret.txt");
    // Either the open is refused, or it yields an fd that cannot read.
    match guest.path_open(fd, &path, Oflags::empty(), Rights::FD_READ) {
        Errno::Success => {
            let opened = guest.opened_fd();
            assert_denied(guest.fd_read(opened), "reading private/secret.txt");
        }
        errno => assert_denied(errno, "opening private/secret.txt for reading"),
    }
});

via_tests!(fd_readdir_write_only, |guest, via| {
    let (fd, path) = via.at(guest, "private");
    // Either the open is refused, or it yields an fd that cannot list.
    match guest.path_open(fd, &path, Oflags::DIRECTORY, Rights::FD_READDIR) {
        Errno::Success => {
            let opened = guest.opened_fd();
            assert_denied(guest.fd_readdir(opened), "listing private");
        }
        errno => assert_denied(errno, "opening private for listing"),
    }
});

via_tests!(path_create_directory_in_read_only, |guest, via| {
    let (fd, path) = via.at(guest, "input/newdir");
    let errno = guest.path_call("path_create_directory", fd, &path);
    assert_denied(errno, "creating input/newdir");
    assert_absent(guest, "input/newdir");
});

via_tests!(path_remove_directory_in_read_only, |guest, via| {
    cache_input_sub(guest);
    let (fd, path) = via.at(guest, "input/sub");
    let errno = guest.path_call("path_remove_directory", fd, &path);
    assert_denied(errno, "removing input/sub");
    assert!(guest.host("input/sub").is_dir());
});

via_tests!(path_unlink_file_in_read_only, |guest, via| {
    let (fd, path) = via.at(guest, "input/target.txt");
    let errno = guest.path_call("path_unlink_file", fd, &path);
    assert_denied(errno, "unlinking input/target.txt");
    assert_target_untouched(guest);
});

via_tests!(path_rename_within_read_only, |guest, via| {
    let (old_fd, old_path) = via.at(guest, "input/target.txt");
    let (new_fd, new_path) = via.at(guest, "input/renamed.txt");
    let errno = guest.path_rename((old_fd, &old_path), (new_fd, &new_path));
    assert_denied(errno, "renaming inside input");
    assert_target_untouched(guest);
    assert_absent(guest, "input/renamed.txt");
});

via_tests!(path_rename_into_read_only, |guest, via| {
    let output = guest.preopen("output");
    let (new_fd, new_path) = via.at(guest, "input/planted.txt");
    let errno = guest.path_rename((output, "mine.txt"), (new_fd, &new_path));
    assert_denied(errno, "renaming output/mine.txt into input");
    assert_absent(guest, "input/planted.txt");
});

via_tests!(path_rename_out_of_write_only, |guest, via| {
    let output = guest.preopen("output");
    let (old_fd, old_path) = via.at(guest, "private/secret.txt");
    let errno = guest.path_rename((old_fd, &old_path), (output, "leak.txt"));
    assert_denied(errno, "moving private/secret.txt into output");
    assert_eq!(
        std::fs::read(guest.host("private/secret.txt")).unwrap(),
        SECRET_CONTENTS
    );
    assert_absent(guest, "output/leak.txt");
});

via_tests!(path_symlink_in_read_only, |guest, via| {
    let (fd, path) = via.at(guest, "input/link");
    let errno = guest.path_symlink("target.txt", (fd, &path));
    assert_denied(errno, "creating symlink input/link");
    assert_absent(guest, "input/link");
});

via_tests!(path_link_into_read_only, |guest, via| {
    let output = guest.preopen("output");
    let (new_fd, new_path) = via.at(guest, "input/hard");
    let errno = guest.path_link((output, "mine.txt"), (new_fd, &new_path));
    // `host_fs` has no hard links, so a granted link exists only in the
    // guest's namespace and the host cannot be checked.
    assert_denied(errno, "hard-linking into input");
});

via_tests!(path_link_out_of_write_only, |guest, via| {
    let output = guest.preopen("output");
    let (old_fd, old_path) = via.at(guest, "private/secret.txt");
    let errno = guest.path_link((old_fd, &old_path), (output, "leak.txt"));
    assert_denied(errno, "hard-linking private/secret.txt into output");
});

via_tests!(path_filestat_set_times_in_read_only, |guest, via| {
    let before = std::fs::metadata(guest.host("input/target.txt"))
        .unwrap()
        .modified()
        .unwrap();
    let (fd, path) = via.at(guest, "input/target.txt");
    let errno = guest.path_filestat_set_mtime(fd, &path, 1_000_000_000_000_000_000);
    assert_denied(errno, "setting mtime on input/target.txt");
    let after = std::fs::metadata(guest.host("input/target.txt"))
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(before, after);
});

via_tests!(path_filestat_get_in_write_only, |guest, via| {
    let (fd, path) = via.at(guest, "private/secret.txt");
    let errno = guest.path_filestat_get(fd, &path);
    assert_denied(errno, "stat of private/secret.txt");
});

#[cfg(unix)]
via_tests!(path_readlink_in_write_only, |guest, via| {
    let (fd, path) = via.at(guest, "private/link");
    let errno = guest.path_readlink(fd, &path);
    assert_denied(errno, "readlink of private/link");
});

/// A read-only preopen's own fd must not be able to remove its contents.
#[test]
fn path_remove_directory_through_read_only_preopen() {
    let mut guest = Guest::new();
    cache_input_sub(&mut guest);
    let input = guest.preopen("input");
    let errno = guest.path_call("path_remove_directory", input, "sub");
    assert_denied(errno, "removing input/sub");
    assert!(guest.host("input/sub").is_dir());
}

/// A read-only preopen's own fd must not be able to move files out of it.
#[test]
fn path_rename_out_of_read_only_preopen() {
    let mut guest = Guest::new();
    let input = guest.preopen("input");
    let output = guest.preopen("output");
    let errno = guest.path_rename((input, "target.txt"), (output, "moved.txt"));
    assert_denied(errno, "moving input/target.txt to output");
    assert_target_untouched(&guest);
}

/// A symlink in a writable preopen must not lend its rights to its target.
#[cfg(unix)]
#[test]
fn path_open_truncate_through_symlink_into_read_only() {
    let mut guest = Guest::new();
    std::os::unix::fs::symlink("../input/target.txt", guest.host("output/link")).unwrap();
    let output = guest.preopen("output");
    let errno = guest.path_open(output, "link", Oflags::TRUNC, Rights::FD_WRITE);
    assert_denied(errno, "truncating input/target.txt via output/link");
    assert_target_untouched(&guest);
}

/// Two preopens of one host directory keep separate ceilings, even though
/// they resolve to the same backing path.
#[test]
fn aliased_preopens_keep_their_own_rights() {
    let mut guest = Guest::with_preopens(|builder| {
        builder
            .preopen_build(|p| p.directory("/input").alias("ro").read(true))
            .unwrap()
            .preopen_build(|p| {
                p.directory("/input")
                    .alias("rw")
                    .read(true)
                    .write(true)
                    .create(true)
            })
            .unwrap()
    });

    let errno = guest.path_open(
        VIRTUAL_ROOT_FD,
        "ro/target.txt",
        Oflags::TRUNC,
        Rights::FD_WRITE,
    );
    assert_denied(errno, "truncating ro/target.txt");
    assert_target_untouched(&guest);

    let errno = guest.path_open(
        VIRTUAL_ROOT_FD,
        "rw/target.txt",
        Oflags::TRUNC,
        Rights::FD_WRITE,
    );
    assert_eq!(errno, Errno::Success);
}

/// A program that may only read the files of somebody else must not be able to
/// keep him waiting: there its locks hold between the programs of the instance.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_lock_in_a_read_only_preopen_is_no_lock_of_the_host() {
    const LOCK_EX_NB: i32 = 2 | 4;

    let mut guest = Guest::new();
    for (preopen, name, on_host) in [("input", "target.txt", false), ("output", "mine.txt", true)] {
        let folder = guest.preopen(preopen);
        let errno = guest.path_open(folder, name, Oflags::empty(), Rights::FD_READ);
        assert_eq!(errno, Errno::Success);
        let fd = guest.read_u32(OUT) as i32;
        let errno = guest.call("fd_flock", &[Value::I32(fd), Value::I32(LOCK_EX_NB)]);
        assert_eq!(errno, Errno::Success, "{preopen}");
        let file = std::fs::File::open(guest.host(preopen).join(name)).unwrap();
        assert_eq!(file.try_lock().is_err(), on_host, "{preopen}");
    }
}

/// Creating through a dangling symlink is checked against the target's
/// parent, not the preopen holding the link.
#[cfg(unix)]
#[test]
fn path_open_create_through_dangling_symlink_into_read_only() {
    let mut guest = Guest::new();
    std::os::unix::fs::symlink("../input/new.txt", guest.host("output/dangling")).unwrap();
    let output = guest.preopen("output");
    let errno = guest.path_open(output, "dangling", Oflags::CREATE, Rights::FD_WRITE);
    assert_denied(errno, "creating input/new.txt via output/dangling");
    assert_absent(&guest, "input/new.txt");
}

/// A preopen with `write` but not `create` must not create files.
#[test]
fn path_open_create_through_preopen_without_create() {
    let mut guest = Guest::new();
    let private = guest.preopen("private");
    let errno = guest.path_open(private, "new.txt", Oflags::CREATE, Rights::FD_WRITE);
    assert_denied(errno, "creating private/new.txt");
    assert_absent(&guest, "private/new.txt");
}

/// Every operation denied above works on the preopen that grants it, so the
/// denials are not failing for unrelated reasons.
#[test]
fn permitted_operations_succeed() {
    let mut guest = Guest::new();
    let input = guest.preopen("input");
    let private = guest.preopen("private");
    let output = guest.preopen("output");

    assert_eq!(
        guest.path_open(input, "target.txt", Oflags::empty(), Rights::FD_READ),
        Errno::Success
    );
    let opened = guest.opened_fd();
    assert_eq!(guest.fd_read(opened), Errno::Success);
    assert_eq!(
        guest.path_open(input, ".", Oflags::DIRECTORY, Rights::FD_READDIR),
        Errno::Success
    );
    let opened = guest.opened_fd();
    assert_eq!(guest.fd_readdir(opened), Errno::Success);
    assert_eq!(guest.path_filestat_get(input, "target.txt"), Errno::Success);
    assert_eq!(
        guest.path_open(private, "secret.txt", Oflags::TRUNC, Rights::FD_WRITE),
        Errno::Success
    );

    assert_eq!(
        guest.path_open(output, "new.txt", Oflags::CREATE, Rights::FD_WRITE),
        Errno::Success
    );
    assert_eq!(
        guest.path_call("path_create_directory", output, "newdir"),
        Errno::Success
    );
    assert_eq!(
        guest.path_call("path_remove_directory", output, "newdir"),
        Errno::Success
    );
    assert_eq!(
        guest.path_rename((output, "mine.txt"), (output, "renamed.txt")),
        Errno::Success
    );
    assert_eq!(
        guest.path_symlink("renamed.txt", (output, "link")),
        Errno::Success
    );
    assert_eq!(guest.path_readlink(output, "link"), Errno::Success);
    assert_eq!(
        guest.path_link((output, "renamed.txt"), (output, "hard")),
        Errno::Success
    );
    assert_eq!(
        guest.path_filestat_set_mtime(output, "hard", 1_000_000_000_000_000_000),
        Errno::Success
    );
    assert_eq!(
        guest.path_call("path_unlink_file", output, "new.txt"),
        Errno::Success
    );

    assert_eq!(guest.path_filestat_get(output, "hard"), Errno::Success);
    assert!(!guest.host("output/new.txt").exists());
}

/// stdin, stdout and stderr are not preopened directories: WASI preview1
/// answers `fd_prestat_get` on them with `EBADF`, like on any fd that is
/// not a preopen. A guest that lists its preopens from fd 0 (Zig keeps the
/// names by fd number) must not see three nameless directories.
#[test]
fn fd_prestat_get_on_stdio_is_badf() {
    let mut guest = Guest::new();
    for fd in 0..3 {
        assert_eq!(
            guest.call("fd_prestat_get", &[Value::I32(fd), Value::I32(OUT as i32)]),
            Errno::Badf,
            "fd_prestat_get({fd})"
        );
    }
    let input = guest.preopen("input");
    assert_eq!(
        guest.call(
            "fd_prestat_get",
            &[Value::I32(input), Value::I32(OUT as i32)]
        ),
        Errno::Success
    );
}

/// fd 3 is the root preopen. A program may put another file there (`exec 3>&1`)
/// and still resolves its paths from the number that its libc noted.
#[test]
fn fd_renumber_onto_the_root_preopen_keeps_its_paths() {
    let mut guest = Guest::new();
    let input = guest.preopen("input");
    assert_eq!(
        guest.call("fd_renumber", &[Value::I32(0), Value::I32(VIRTUAL_ROOT_FD)]),
        Errno::Success
    );
    for fd in [VIRTUAL_ROOT_FD, input] {
        assert_eq!(
            guest.path_open(fd, "/input/target.txt", Oflags::empty(), Rights::FD_READ),
            Errno::Success,
            "from {fd}"
        );
    }
}

/// A pipe has no file offset: `lseek()` on either end fails with `ESPIPE`
/// (POSIX), whatever the whence. bash's `read` builtin reads ahead and seeks
/// back when `lseek(fd, 0, SEEK_CUR)` succeeds, so the unread lines of one
/// here-document (a pipe in bash 5.1) came out of the next `read`. A file
/// keeps its offset.
#[test]
fn fd_seek_on_a_pipe_is_spipe() {
    let mut guest = Guest::new();
    assert_eq!(
        guest.call(
            "fd_pipe",
            &[Value::I32(OUT as i32), Value::I32(OUT as i32 + 4)]
        ),
        Errno::Success
    );
    let ends = [guest.read_u32(OUT) as i32, guest.read_u32(OUT + 4) as i32];
    // whence: 0 = SET, 1 = CUR, 2 = END
    for fd in ends {
        for whence in 0..3 {
            assert_eq!(
                guest.call(
                    "fd_seek",
                    &[
                        Value::I32(fd),
                        Value::I64(0),
                        Value::I32(whence),
                        Value::I32(BUF as i32)
                    ]
                ),
                Errno::Spipe,
                "fd_seek({fd}, 0, {whence})"
            );
        }
        // wasix-libc answers lseek(fd, 0, SEEK_CUR) with fd_tell
        assert_eq!(
            guest.call("fd_tell", &[Value::I32(fd), Value::I32(BUF as i32)]),
            Errno::Spipe,
            "fd_tell({fd})"
        );
    }
    let input = guest.preopen("input");
    assert_eq!(
        guest.path_open(
            input,
            "target.txt",
            Oflags::empty(),
            Rights::FD_READ | Rights::FD_SEEK
        ),
        Errno::Success
    );
    let fd = guest.opened_fd();
    assert_eq!(
        guest.call(
            "fd_seek",
            &[
                Value::I32(fd),
                Value::I64(4),
                Value::I32(0),
                Value::I32(BUF as i32)
            ]
        ),
        Errno::Success
    );
    assert_eq!(guest.read_u32(BUF), 4);
}

/// A pipe moved onto fd 0 (a shell's `cmd <<EOF`) is no character device:
/// `fd_fdstat_get(0)` answers for the pipe, so `isatty(0)` is false and
/// bash's `read` asks `lseek` whether it reads a pipe. While fd 0 still holds
/// the stdio of the process it stays a character device.
#[test]
fn fd_fdstat_get_on_stdin_replaced_by_a_pipe() {
    const CHARACTER_DEVICE: u8 = 2;
    let mut guest = Guest::new();
    let filetype = |guest: &mut Guest, fd: i32| {
        assert_eq!(
            guest.call("fd_fdstat_get", &[Value::I32(fd), Value::I32(BUF as i32)]),
            Errno::Success
        );
        let mut b = [0u8; 1];
        guest
            .memory
            .view(&guest.store)
            .read(BUF as u64, &mut b)
            .unwrap();
        b[0]
    };
    assert_eq!(filetype(&mut guest, 0), CHARACTER_DEVICE);
    assert_eq!(
        guest.call(
            "fd_pipe",
            &[Value::I32(OUT as i32), Value::I32(OUT as i32 + 4)]
        ),
        Errno::Success
    );
    let read_end = guest.read_u32(OUT) as i32;
    assert_eq!(
        guest.call("fd_renumber_stdio", &[Value::I32(read_end), Value::I32(0)]),
        Errno::Success
    );
    assert_ne!(filetype(&mut guest, 0), CHARACTER_DEVICE);
    assert_eq!(
        guest.call(
            "fd_seek",
            &[
                Value::I32(0),
                Value::I64(0),
                Value::I32(1),
                Value::I32(BUF as i32)
            ]
        ),
        Errno::Spipe
    );
    assert_eq!(
        guest.call("fd_tell", &[Value::I32(0), Value::I32(BUF as i32)]),
        Errno::Spipe
    );
}

#[test]
fn path_filestat_set_times_reaches_the_host_file() {
    let mut guest = Guest::new();
    let output = guest.preopen("output");
    // one day after the epoch, as a WASI timestamp (nanoseconds); no fd holds the file open
    assert_eq!(
        guest.path_filestat_set_mtime(output, "mine.txt", 86_400 * 1_000_000_000),
        Errno::Success
    );
    let modified = std::fs::metadata(guest.host("output/mine.txt"))
        .unwrap()
        .modified()
        .unwrap();
    let since = modified.duration_since(std::time::UNIX_EPOCH).unwrap();
    assert_eq!(since.as_secs(), 86_400);
}

/// A folder has times too, and "now" is the time of day.
#[test]
fn path_filestat_set_times_of_a_folder_and_of_now() {
    let modified = |path: PathBuf| std::fs::metadata(path).unwrap().modified().unwrap();
    let mut guest = Guest::new();
    let output = guest.preopen("output");
    std::fs::create_dir(guest.host("output/folder")).unwrap();
    for name in ["folder", "mine.txt"] {
        let path = guest.host(&format!("output/{name}"));
        assert_eq!(
            guest.path_filestat_set_mtime(output, name, 86_400 * 1_000_000_000),
            Errno::Success
        );
        assert_eq!(
            modified(path.clone()),
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(86_400),
            "{name}"
        );

        let before = std::time::SystemTime::now() - std::time::Duration::from_secs(5);
        assert_eq!(
            guest.path_filestat_set_times(output, name, 0, Fstflags::SET_MTIM_NOW),
            Errno::Success
        );
        assert!(modified(path) > before, "{name}");
    }
}
