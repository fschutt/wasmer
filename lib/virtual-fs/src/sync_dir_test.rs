//! `FileSystem::sync_dir`: the host file system flushes a directory, the
//! mount table forwards to the file system mounted at a path, file systems
//! with nothing to flush succeed.

use std::path::Path;
use std::sync::Arc;

use tempfile::TempDir;
use tokio::runtime::Handle;

use crate::{FileSystem, FsError, host_fs, mem_fs, mount_fs::MountFileSystem};

/// A host file system over a temporary directory with a directory
/// `pg_xact` and a file `file`.
fn host(temp: &TempDir) -> host_fs::FileSystem {
    std::fs::create_dir(temp.path().join("pg_xact")).unwrap();
    std::fs::write(temp.path().join("file"), b"x").unwrap();
    host_fs::FileSystem::new(Handle::current(), temp.path()).unwrap()
}

#[tokio::test]
async fn host_fs_syncs_directories_only() {
    let temp = TempDir::new().unwrap();
    let fs = host(&temp);
    assert_eq!(fs.sync_dir(Path::new("/")), Ok(()));
    assert_eq!(fs.sync_dir(Path::new("/pg_xact")), Ok(()));
    assert_eq!(
        fs.sync_dir(Path::new("/file")),
        Err(FsError::BaseNotDirectory)
    );
    assert_eq!(
        fs.sync_dir(Path::new("/missing")),
        Err(FsError::EntryNotFound)
    );
}

#[tokio::test]
async fn mount_forwards_to_the_mounted_fs() {
    let temp = TempDir::new().unwrap();
    let root = MountFileSystem::new();
    root.mount("/data", Arc::new(host(&temp))).unwrap();
    // The mount point, a directory in it, and a made-up parent.
    assert_eq!(root.sync_dir(Path::new("/data")), Ok(()));
    assert_eq!(root.sync_dir(Path::new("/data/pg_xact")), Ok(()));
    assert_eq!(root.sync_dir(Path::new("/")), Ok(()));
    // Only the host file system knows these: the call reached it.
    assert_eq!(
        root.sync_dir(Path::new("/data/file")),
        Err(FsError::BaseNotDirectory)
    );
    assert_eq!(
        root.sync_dir(Path::new("/data/missing")),
        Err(FsError::EntryNotFound)
    );
}

#[test]
fn memory_fs_has_nothing_to_flush() {
    let fs = mem_fs::FileSystem::default();
    fs.create_dir(Path::new("/d")).unwrap();
    assert_eq!(fs.sync_dir(Path::new("/d")), Ok(()));
    let shared: Arc<dyn FileSystem + Send + Sync> = Arc::new(fs);
    assert_eq!(shared.sync_dir(Path::new("/d")), Ok(()));
}
