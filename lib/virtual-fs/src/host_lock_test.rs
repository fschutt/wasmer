use std::{fs, os::unix::fs::PermissionsExt, path::Path, sync::Arc};

use tokio::runtime::Handle;

use super::*;
use crate::{FileSystem, VirtualFile};

const SHARED: HostLockMode = HostLockMode::Shared;
const EXCLUSIVE: HostLockMode = HostLockMode::Exclusive;

fn range(mode: HostLockMode, start: i64, end: i64) -> HostRangeLock {
    HostRangeLock { mode, start, end }
}

/// One more open of `path`, with what carries its locks.
fn carrier(path: &Path) -> HostLockFile {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    HostLockFile::of(&file).unwrap().unwrap()
}

fn is_held(result: Result<(), HostLockError>) -> bool {
    matches!(result, Err(HostLockError::Held))
}

#[test]
fn a_lock_on_the_whole_file_keeps_another_open_of_it_out_until_it_is_given_back() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("lock");
    fs::write(&path, b"").unwrap();
    let (one, other) = (carrier(&path), carrier(&path));

    one.flock(SHARED).unwrap();
    other.flock(SHARED).unwrap();
    assert!(is_held(one.flock(EXCLUSIVE)));
    // the failed change took the shared lock of `one` with it
    other.flock(EXCLUSIVE).unwrap();
    assert!(is_held(one.flock(SHARED)));
    other.flock_release().unwrap();
    one.flock(EXCLUSIVE).unwrap();
    drop(one);
    other.flock(EXCLUSIVE).unwrap();
}

#[test]
fn locks_on_ranges_exclude_only_where_they_meet() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("lock");
    fs::write(&path, b"").unwrap();
    let (one, other) = (carrier(&path), carrier(&path));

    one.lock_range(range(EXCLUSIVE, 10, 19)).unwrap();
    other.lock_range(range(EXCLUSIVE, 0, 9)).unwrap();
    other.lock_range(range(EXCLUSIVE, 20, i64::MAX)).unwrap();
    assert!(is_held(other.lock_range(range(SHARED, 19, 19))));
    assert_eq!(
        other.range_held(range(SHARED, 0, i64::MAX)).unwrap(),
        Some(range(EXCLUSIVE, 10, 19))
    );
    assert_eq!(
        one.range_held(range(SHARED, 100, 200)).unwrap(),
        Some(range(EXCLUSIVE, 20, i64::MAX))
    );
    assert_eq!(one.range_held(range(EXCLUSIVE, 10, 19)).unwrap(), None);

    one.unlock_range(12, 13).unwrap();
    other.lock_range(range(EXCLUSIVE, 12, 13)).unwrap();
    assert!(is_held(other.lock_range(range(EXCLUSIVE, 14, 14))));
    drop(one);
    other.lock_range(range(EXCLUSIVE, 0, i64::MAX)).unwrap();
}

#[test]
fn a_file_that_is_open_for_reading_only_carries_shared_locks_on_ranges() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("lock");
    fs::write(&path, b"").unwrap();
    let reader = HostLockFile::of(&fs::File::open(&path).unwrap())
        .unwrap()
        .unwrap();

    reader.lock_range(range(SHARED, 0, 0)).unwrap();
    assert!(matches!(
        reader.lock_range(range(EXCLUSIVE, 0, 0)),
        Err(HostLockError::NotOpenForIt)
    ));
    reader.flock(EXCLUSIVE).unwrap();
}

#[test]
fn a_file_that_cannot_be_opened_again_carries_its_locks_itself() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("lock");
    let made = fs::File::create(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();

    let carrier = HostLockFile::of(&made).unwrap().unwrap();
    carrier.lock_range(range(EXCLUSIVE, 0, 0)).unwrap();
    carrier.flock(EXCLUSIVE).unwrap();
}

#[test]
fn a_file_without_a_name_can_be_locked() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("lock");
    fs::write(&path, b"").unwrap();
    let (one, other) = (
        fs::File::open(&path).unwrap(),
        fs::File::open(&path).unwrap(),
    );
    fs::remove_file(&path).unwrap();

    let one = HostLockFile::of(&one).unwrap().unwrap();
    let other = HostLockFile::of(&other).unwrap().unwrap();
    one.flock(EXCLUSIVE).unwrap();
    assert!(is_held(other.flock(SHARED)));
}

#[test]
fn what_is_no_regular_file_has_no_locks() {
    let null = fs::File::open("/dev/null").unwrap();
    assert!(HostLockFile::of(&null).unwrap().is_none());
}

fn open(fs: &dyn FileSystem, path: &str) -> Box<dyn VirtualFile + Send + Sync> {
    fs.new_open_options().read(true).open(path).unwrap()
}

/// The files of a volume that is read-only belong to somebody else, who must not be held up by
/// a program that can read them.
#[tokio::test]
async fn only_a_volume_that_can_be_written_gives_locks_of_the_host() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().canonicalize().unwrap();
    fs::write(root.join("lock"), b"").unwrap();
    let volume = crate::host_fs::FileSystem::new(Handle::current(), &root).unwrap();

    let file = open(&volume, "/lock");
    let first = file.host_lock_file().unwrap().unwrap();
    let again = file.host_lock_file().unwrap().unwrap();
    assert!(Arc::ptr_eq(&first, &again), "one description for each file");

    let read_only = crate::ReadOnlyFileSystem::new(Arc::new(volume));
    let file = open(&read_only, "/lock");
    assert!(file.lock_key().is_some());
    assert!(file.host_lock_file().unwrap().is_none());

    let memory = crate::mem_fs::FileSystem::default();
    memory
        .new_open_options()
        .write(true)
        .create(true)
        .open("/lock")
        .unwrap();
    assert!(open(&memory, "/lock").host_lock_file().unwrap().is_none());
}
