use std::{os::unix::fs::PermissionsExt, path::Path};

use tempfile::TempDir;
use tokio::runtime::Handle;

use crate::{FileOpener, FileSystem, FsError, OpenOptionsConfig, host_fs};

/// A volume with the file `key` and the folder `closed`, which has a file.
fn volume() -> (TempDir, host_fs::FileSystem) {
    let top = TempDir::new().unwrap();
    std::fs::write(top.path().join("key"), b"secret").unwrap();
    std::fs::create_dir(top.path().join("closed")).unwrap();
    std::fs::write(top.path().join("closed/file"), b"x").unwrap();
    let fs = host_fs::FileSystem::new(Handle::current(), top.path()).unwrap();
    (top, fs)
}

fn options() -> OpenOptionsConfig {
    crate::empty_fs::EmptyFileSystem::default()
        .new_open_options()
        .get_config()
}

fn to_read() -> OpenOptionsConfig {
    let mut options = options();
    options.read = true;
    options
}

fn to_write() -> OpenOptionsConfig {
    let mut options = options();
    options.write = true;
    options
}

fn mode_on_the_host(top: &TempDir, name: &str) -> u32 {
    let host = std::fs::metadata(top.path().join(name)).unwrap();
    host.permissions().mode() & 0o7777
}

fn shown(fs: &host_fs::FileSystem, path: &str) -> Option<u32> {
    fs.metadata(Path::new(path)).unwrap().mode
}

/// `chmod 000 key`, and later `chmod 600 key`.
#[tokio::test]
async fn a_file_that_its_owner_may_not_read_can_be_given_back() {
    let (top, fs) = volume();
    let key = Path::new("/key");
    fs.set_mode(key, 0).unwrap();
    assert_eq!(shown(&fs, "/key"), Some(0));
    assert_eq!(mode_on_the_host(&top, "key"), 0o400);
    let mut both = to_read();
    both.write = true;
    both.truncate = true;
    for refused in [to_read(), both] {
        assert_eq!(
            fs.open(key, &refused).unwrap_err(),
            FsError::PermissionDenied
        );
    }
    // the file was not emptied by the open that was refused
    assert_eq!(std::fs::read(top.path().join("key")).unwrap(), b"secret");

    // a list of the folder says the same as a look at the file, and a second name of the file too
    fs.hard_link(key, Path::new("/name")).unwrap();
    let listed = fs.read_dir(Path::new("/")).unwrap();
    let modes: Vec<_> = listed
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.path != Path::new("/closed"))
        .map(|entry| entry.metadata.unwrap().mode)
        .collect();
    assert_eq!(modes, [Some(0), Some(0)]);

    fs.set_mode(Path::new("/name"), 0o600).unwrap();
    assert_eq!(shown(&fs, "/key"), Some(0o600));
    assert!(fs.open(key, &to_read()).is_ok());
}

/// `chmod 200 key`: the guest can write the file and cannot read it. The mode goes over a name or over the open file.
#[tokio::test]
async fn the_right_to_write_stays_without_the_right_to_read() {
    let (top, fs) = volume();
    let key = Path::new("/key");
    let mut file = fs.open(key, &to_write()).unwrap();
    file.set_mode(0o200).unwrap();
    assert_eq!(shown(&fs, "/key"), Some(0o200));
    assert_eq!(mode_on_the_host(&top, "key"), 0o600);
    assert!(fs.open(key, &to_write()).is_ok());
    assert!(fs.open(key, &to_read()).is_err());

    let mut new = to_write();
    new.create_new = true;
    new.mode = Some(0o222);
    drop(fs.open(Path::new("/new"), &new).unwrap());
    assert_eq!(shown(&fs, "/new"), Some(0o222));
    assert!(fs.open(Path::new("/new"), &to_read()).is_err());
}

#[tokio::test]
async fn a_closed_folder_is_not_listed_and_its_files_are_reached_by_name() {
    let (top, fs) = volume();
    let closed = Path::new("/closed");
    let is_refused = |path: &Path| {
        let refused = FsError::PermissionDenied;
        fs.read_dir(path).unwrap_err() == refused
            && fs.list_dir(path).unwrap_err() == refused
            && fs.check_list_dir(path).unwrap_err() == refused
    };
    fs.set_mode(closed, 0o300).unwrap();
    assert!(is_refused(closed));
    assert_eq!(mode_on_the_host(&top, "closed"), 0o700);
    assert!(fs.open(Path::new("/closed/file"), &to_read()).is_ok());
    assert_eq!(fs.list_dir(Path::new("/")).unwrap().len(), 2);

    fs.set_mode(closed, 0o700).unwrap();
    assert_eq!(fs.list_dir(closed).unwrap().len(), 1);

    let made = Path::new("/made");
    fs.create_dir_mode(made, 0o333).unwrap();
    assert_eq!(shown(&fs, "/made"), Some(0o333));
    assert!(is_refused(made));
}

/// Somebody with a shell on the server gives the file another mode: that one counts.
#[tokio::test]
async fn a_mode_from_outside_takes_the_place_of_the_note() {
    let (top, fs) = volume();
    let key = Path::new("/key");
    fs.set_mode(key, 0).unwrap();
    let outside = std::fs::Permissions::from_mode(0o640);
    std::fs::set_permissions(top.path().join("key"), outside).unwrap();
    assert_eq!(shown(&fs, "/key"), Some(0o640));
    assert!(fs.open(key, &to_read()).is_ok());
}

/// The bits that give a program the rights of its owner are not for a guest.
#[tokio::test]
async fn a_guest_cannot_set_the_bits_that_change_the_user() {
    let (top, fs) = volume();
    fs.set_mode(Path::new("/key"), 0o6755).unwrap();
    assert_eq!(mode_on_the_host(&top, "key"), 0o755);
}

/// A file made on the host with the mode 0200, and a pipe that nobody writes to.
#[tokio::test]
async fn a_mode_and_times_reach_a_file_that_cannot_be_read() {
    const DAY: u64 = 86_400 * 1_000_000_000;
    let (top, fs) = volume();
    let only_write = std::fs::Permissions::from_mode(0o200);
    std::fs::set_permissions(top.path().join("key"), only_write).unwrap();
    let pipe = std::ffi::CString::new(top.path().join("pipe").to_str().unwrap()).unwrap();
    // SAFETY: `pipe` is a C string for the length of the call.
    assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
    for name in ["/key", "/pipe"] {
        let path = Path::new(name);
        fs.set_times(path, None, Some(DAY)).unwrap();
        assert_eq!(fs.metadata(path).unwrap().modified, DAY, "{name}");
        fs.set_mode(path, 0o640).unwrap();
        assert_eq!(shown(&fs, name), Some(0o640));
    }
}
