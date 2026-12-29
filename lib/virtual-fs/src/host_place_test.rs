use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use tempfile::TempDir;
use tokio::runtime::Handle;

use crate::{FileOpener, FileSystem, FsError, ListedEntry, OpenOptionsConfig, host_fs};

/// A volume with a file, a folder and links, and beside it a file of the machine.
fn beside_a_secret() -> (TempDir, host_fs::FileSystem) {
    let top = TempDir::new().unwrap();
    let volume = top.path().join("volume");
    std::fs::create_dir_all(volume.join("folder")).unwrap();
    std::fs::create_dir(top.path().join("outside")).unwrap();
    std::fs::write(top.path().join("outside/file"), b"secret").unwrap();
    std::fs::write(volume.join("folder/file"), b"inside").unwrap();
    for (target, link) in [
        ("../outside", "out"),
        ("folder", "in"),
        ("nowhere", "dangling"),
    ] {
        std::os::unix::fs::symlink(target, volume.join(link)).unwrap();
    }
    std::os::unix::fs::symlink(top.path().join("outside"), volume.join("absolute")).unwrap();
    std::os::unix::fs::symlink(volume.join("folder"), volume.join("folder/host")).unwrap();
    let fs = host_fs::FileSystem::new(Handle::current(), &volume).unwrap();
    // else the engine would go on with paths that anybody can bend
    let place = crate::host_place::Volume::new(&volume.canonicalize().unwrap());
    assert!(place.is_confined());
    (top, fs)
}

/// The same volume as a folder that somebody else has opened.
fn handed(top: &TempDir) -> host_fs::FileSystem {
    let folder = std::fs::File::open(top.path().join("volume")).unwrap();
    host_fs::FileSystem::of_folder(Handle::current(), folder.into()).unwrap()
}

fn reading() -> OpenOptionsConfig {
    let fs = crate::empty_fs::EmptyFileSystem::default();
    fs.new_open_options().read(true).get_config()
}

#[tokio::test]
async fn no_call_follows_a_link_out_of_the_volume() {
    let (top, by_path) = beside_a_secret();
    let by_handle = handed(&top);
    for (link, fs) in [
        ("/out", &by_path),
        ("/absolute", &by_path),
        ("/out", &by_handle),
        ("/absolute", &by_handle),
    ] {
        let (link, file) = (Path::new(link), Path::new(link).join("file"));
        assert!(fs.open(&file, &reading()).is_err());
        assert!(fs.metadata(&file).is_err() && fs.metadata(link).is_err());
        assert!(fs.symlink_metadata(&file).is_err());
        assert!(fs.read_dir(link).is_err() && fs.list_dir(link).is_err());
        assert!(fs.create_dir(&link.join("made")).is_err());
        assert!(fs.remove_file(&file).is_err());
        assert!(fs.set_mode(&file, 0o777).is_err() && fs.set_mode(link, 0o777).is_err());
        assert!(fs.set_times(&file, None, Some(1)).is_err());
        assert!(fs.hard_link(&file, Path::new("/stolen")).is_err());
        assert!(fs.readlink(&file).is_err() && fs.remove_dir(&file).is_err());
        assert!(fs.rename(&file, Path::new("/stolen")).await.is_err());
        assert!(
            fs.create_symlink(Path::new("x"), &link.join("made"))
                .is_err()
        );
        assert!(fs.statfs(link).is_err() && fs.sync_dir(link).is_err());
        // the link itself is a thing of the volume
        assert!(fs.symlink_metadata(link).unwrap().file_type().is_symlink());
    }
    let left: Vec<_> = std::fs::read_dir(top.path().join("outside"))
        .unwrap()
        .collect();
    assert_eq!(left.len(), 1);
    assert_eq!(
        std::fs::read(top.path().join("outside/file")).unwrap(),
        b"secret"
    );
}

#[tokio::test]
async fn links_that_stay_inside_work_and_their_targets_are_those_of_the_guest() {
    let (_top, fs) = beside_a_secret();
    assert_eq!(fs.metadata(Path::new("/in/file")).unwrap().len, 6);
    let target = |link: &str| fs.readlink(Path::new(link)).unwrap();
    assert_eq!(target("/in"), Path::new("folder"));
    // made on the host with a path of the host
    assert_eq!(target("/folder/host"), Path::new("../folder"));
    // made by a guest: as written, also when nothing is there
    fs.create_symlink(Path::new("/work/file"), Path::new("/new"))
        .unwrap();
    assert_eq!(target("/new"), Path::new("/work/file"));
    assert_eq!(
        fs.metadata(Path::new("/new")).unwrap_err(),
        FsError::EntryNotFound
    );
    // a link that leads nowhere is moved and removed like any other name
    fs.rename(Path::new("/dangling"), Path::new("/moved"))
        .await
        .unwrap();
    fs.remove_file(Path::new("/moved")).unwrap();
}

/// A thread puts a link out of the volume where the folder was, again and again.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_that_becomes_a_link_leads_nowhere() {
    let (top, fs) = beside_a_secret();
    let volume = top.path().join("volume");
    std::os::unix::fs::symlink("../outside", volume.join("evil")).unwrap();
    static STOP: AtomicBool = AtomicBool::new(false);
    let swap = std::thread::spawn({
        let volume = volume.clone();
        move || {
            while !STOP.load(Ordering::Relaxed) {
                for (from, to) in [
                    ("folder", "now"),
                    ("now", "folder"),
                    ("evil", "now"),
                    ("now", "evil"),
                ] {
                    std::fs::rename(volume.join(from), volume.join(to)).unwrap();
                }
            }
        }
    });
    let mut inside = 0;
    for _ in 0..20_000 {
        if let Ok(mut file) = fs.open(Path::new("/now/file"), &reading()) {
            let mut text = String::new();
            tokio::io::AsyncReadExt::read_to_string(&mut file, &mut text)
                .await
                .unwrap();
            assert_eq!(text, "inside");
            inside += 1;
        }
    }
    STOP.store(true, Ordering::Relaxed);
    swap.join().unwrap();
    assert!(inside > 0, "the thread was never seen");
}

fn listed(fs: &host_fs::FileSystem, folder: &str) -> Vec<ListedEntry> {
    let mut entries = fs.list_dir(Path::new(folder)).unwrap();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    entries
}

/// Only the open folder is known, so it can be moved on the host while a guest works in it.
#[tokio::test]
async fn a_handed_folder_works_without_its_path() {
    let (top, by_path) = beside_a_secret();
    let fs = handed(&top);
    assert_eq!(listed(&fs, "/"), listed(&by_path, "/"));
    std::fs::rename(top.path().join("volume"), top.path().join("moved")).unwrap();

    let path = Path::new;
    fs.create_dir(path("/made")).unwrap();
    fs.rename(path("/folder/file"), path("/made/file"))
        .await
        .unwrap();
    fs.hard_link(path("/made/file"), path("/second")).unwrap();
    fs.create_symlink(path("made/file"), path("/link")).unwrap();
    fs.set_mode(path("/second"), 0o640).unwrap();
    fs.sync_dir(path("/made")).unwrap();

    let file = fs.metadata(path("/link")).unwrap();
    assert_eq!((file.len, file.links), (6, Some(2)));
    assert_eq!(file.mode.map(|mode| mode & 0o777), Some(0o640));
    assert_eq!(fs.readlink(path("/link")).unwrap(), path("made/file"));
    assert!(fs.statfs(path("/made")).unwrap().blocks > 0);
    let moved = top.path().join("moved");
    assert_eq!(std::fs::read(moved.join("second")).unwrap(), b"inside");

    assert_eq!(
        fs.remove_dir(path("/made")),
        Err(FsError::DirectoryNotEmpty)
    );
    fs.remove_file(path("/made/file")).unwrap();
    fs.remove_dir(path("/made")).unwrap();
    assert!(!moved.join("made").exists());
    // the volume itself is there already, and it is not removed
    assert_eq!(fs.create_dir(path("/")), Err(FsError::AlreadyExists));
    assert!(fs.remove_dir(path("/")).is_err());
}

#[tokio::test]
async fn an_open_file_is_no_volume() {
    let file = tempfile::tempfile().unwrap();
    assert!(host_fs::FileSystem::of_folder(Handle::current(), file.into()).is_err());
}

/// The names and types that come from the system itself are those that the standard library reads.
#[tokio::test]
async fn a_folder_is_listed_with_the_types_and_numbers_of_its_entries() {
    let (top, fs) = beside_a_secret();
    let volume = top.path().join("volume");
    let _socket = std::os::unix::net::UnixListener::bind(volume.join("socket")).unwrap();
    for number in 0..2_000 {
        std::fs::write(volume.join(format!("folder/{number}")), b"").unwrap();
    }
    for folder in ["/", "/folder"] {
        let on_the_host = volume.join(folder.trim_start_matches('/'));
        let mut wanted = host_fs::listed_by_the_host(&on_the_host).unwrap();
        wanted.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(listed(&fs, folder), wanted);
        let with_metadata = fs.read_dir(Path::new(folder)).unwrap();
        assert_eq!(with_metadata.count(), wanted.len());
    }
}
