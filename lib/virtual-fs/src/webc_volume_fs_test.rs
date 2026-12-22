use std::collections::BTreeMap;
use std::path::Path;

use wasmer_package::utils::from_bytes;
use webc::PathSegment;
use webc::v3::write::{DirEntry, Directory, FileEntry, SymlinkEntry};

use super::WebcVolumeFileSystem;
use crate::{FileKey, FileSystem};

/// A volume with a directory, two files and two symlinks:
///
/// ```text
/// /bin/perl      "perl"
/// /bin/other     "other"
/// /perl -> bin/perl
/// /bindir -> bin
/// ```
fn lock_fs() -> WebcVolumeFileSystem {
    let ts = webc::v3::Timestamps::default();
    let file = |bytes: &'static [u8]| DirEntry::File(FileEntry::borrowed(bytes, ts));
    let link = |target: &'static str| DirEntry::Symlink(SymlinkEntry::borrowed(target, ts));
    let seg = |s: &str| PathSegment::parse(s).unwrap();

    let bin = Directory::new(
        BTreeMap::from_iter([(seg("perl"), file(b"perl")), (seg("other"), file(b"other"))]),
        ts,
    );
    let root = Directory::new(
        BTreeMap::from_iter([
            (seg("bin"), DirEntry::Dir(bin)),
            (seg("perl"), link("bin/perl")),
            (seg("bindir"), link("bin")),
        ]),
        ts,
    );

    let manifest = webc::metadata::Manifest::default();
    let mut writer = webc::v3::write::Writer::new(webc::v3::ChecksumAlgorithm::Sha256)
        .write_manifest(&manifest)
        .unwrap()
        .write_atoms(BTreeMap::new())
        .unwrap();
    writer.write_volume("atom", root).unwrap();
    let webc = writer.finish(webc::v3::SignatureAlgorithm::None).unwrap();
    let container = from_bytes(webc).unwrap();
    let volume = container.volumes()["atom"].clone();

    WebcVolumeFileSystem::new(volume)
}

fn open_key(fs: &WebcVolumeFileSystem, path: &str) -> Option<FileKey> {
    fs.new_open_options()
        .read(true)
        .open(path)
        .unwrap()
        .lock_key()
}

#[test]
fn two_opens_of_one_file_give_the_same_volume_key() {
    let fs = lock_fs();

    let first = open_key(&fs, "/bin/perl").unwrap();
    let second = open_key(&fs, "/bin/perl").unwrap();

    assert_eq!(first, second);
    assert!(matches!(first, FileKey::Volume { ref path, .. } if &**path == "/bin/perl"));
}

#[test]
fn different_files_of_one_volume_give_different_keys() {
    let fs = lock_fs();

    assert_ne!(open_key(&fs, "/bin/perl"), open_key(&fs, "/bin/other"));
}

#[test]
fn a_file_opened_through_a_symlink_has_the_key_of_its_target() {
    let fs = lock_fs();

    assert_eq!(open_key(&fs, "/perl"), open_key(&fs, "/bin/perl"));
    assert_eq!(open_key(&fs, "/bindir/perl"), open_key(&fs, "/bin/perl"));
    assert_eq!(
        open_key(&fs, "/bin/../bin/./perl"),
        open_key(&fs, "/bin/perl")
    );
}

#[test]
fn a_clone_of_the_filesystem_gives_the_same_keys() {
    let fs = lock_fs();
    let clone = fs.clone();

    assert_eq!(open_key(&fs, "/bin/perl"), open_key(&clone, "/bin/perl"));
}

#[test]
fn a_second_filesystem_on_the_same_volume_gives_other_keys() {
    let fs = lock_fs();
    let second = WebcVolumeFileSystem::new(fs.volume().clone());

    assert_ne!(open_key(&fs, "/bin/perl"), open_key(&second, "/bin/perl"));
}

#[test]
fn the_key_at_a_path_matches_the_key_of_an_open_file() {
    let fs = lock_fs();

    assert_eq!(
        fs.lock_key_at(Path::new("/perl")),
        open_key(&fs, "/bin/perl")
    );
}

#[test]
fn directories_have_a_key_at_their_path() {
    let fs = lock_fs();

    let bin = fs.lock_key_at(Path::new("/bin")).unwrap();

    assert_eq!(fs.lock_key_at(Path::new("/bindir")), Some(bin.clone()));
    assert_ne!(fs.lock_key_at(Path::new("/")), Some(bin));
    assert!(fs.lock_key_at(Path::new("/")).is_some());
}

#[test]
fn a_missing_path_has_no_key() {
    let fs = lock_fs();

    assert_eq!(fs.lock_key_at(Path::new("/bin/missing")), None);
}
