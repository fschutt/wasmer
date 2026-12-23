use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use tempfile::TempDir;
use tokio::runtime::Handle;

use crate::{FileOpener, FileSystem, FsError, OpenOptionsConfig, host_fs};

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

fn reading() -> OpenOptionsConfig {
    let fs = crate::empty_fs::EmptyFileSystem::default();
    fs.new_open_options().read(true).get_config()
}

#[tokio::test]
async fn no_call_follows_a_link_out_of_the_volume() {
    let (top, fs) = beside_a_secret();
    for link in ["/out", "/absolute"] {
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

/// The short way to the metadata says what the place of the path says.
#[tokio::test]
async fn metadata_is_that_of_the_place() {
    use std::os::unix::fs::MetadataExt;

    let (top, _fs) = beside_a_secret();
    let volume = crate::host_place::Volume::new(&top.path().join("volume").canonicalize().unwrap());
    let same = |a: std::io::Result<std::fs::Metadata>, b: std::io::Result<std::fs::Metadata>| {
        let what = |md: std::fs::Metadata| {
            let times = (md.mtime(), md.mtime_nsec(), md.created().ok());
            (md.dev(), md.ino(), md.mode(), md.len(), md.nlink(), times)
        };
        assert_eq!(
            a.map(what).map_err(|e| e.kind()),
            b.map(what).map_err(|e| e.kind())
        );
    };
    std::os::unix::fs::symlink("round", top.path().join("volume/round")).unwrap();
    for path in [
        "",
        "folder",
        "folder/file",
        "in",
        "in/file",
        "in/in",
        "folder/host",
        "folder/host/file",
        "out",
        "out/file",
        "absolute",
        "absolute/file",
        "dangling",
        "dangling/file",
        "round",
        "round/file",
        "gone",
        "gone/file",
        "folder/gone",
        "folder/file/below",
    ] {
        let path = Path::new(path);
        same(
            volume.metadata(path),
            volume.target(path).and_then(std::fs::metadata),
        );
        same(
            volume.symlink_metadata(path),
            volume.entry(path).and_then(std::fs::symlink_metadata),
        );
    }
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
