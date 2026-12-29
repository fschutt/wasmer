use std::{fs::File, os::fd::AsRawFd, path::Path};

use virtual_fs::{FileSystem as _, FsError};

use super::{Access, HandedFolder, place};

#[test]
fn the_place_in_the_guest_is_an_absolute_path() {
    assert_eq!(place("/app"), Ok(("/app", Access::ReadAndWrite)));
    assert_eq!(place("/app/data:ro"), Ok(("/app/data", Access::ReadOnly)));
    assert_eq!(place("/a:b"), Ok(("/a:b", Access::ReadAndWrite)));
    for wrong in ["", ":ro", "app", ".", "/app/../etc", "ro"] {
        assert!(place(wrong).is_err(), "{wrong:?}");
    }
}

#[tokio::test]
async fn a_folder_is_handed_over_and_stays_the_same_when_it_is_moved() {
    let host = tempfile::tempdir().unwrap();
    let site = host.path().join("site");
    std::fs::create_dir(&site).unwrap();
    std::fs::write(site.join("page.html"), "page").unwrap();
    let handle = File::open(&site).unwrap();
    let mount = |access: &str| {
        format!("{}:/app{access}", handle.as_raw_fd())
            .parse::<HandedFolder>()
            .unwrap()
            .mount()
            .unwrap()
    };
    let writes = mount("");
    let reads = mount(":ro");
    assert_eq!(
        (writes.guest.as_str(), reads.guest.as_str()),
        ("/app", "/app")
    );
    std::fs::rename(&site, host.path().join("elsewhere")).unwrap();

    for mount in [&writes, &reads] {
        let page = mount.fs.metadata(Path::new("/page.html")).unwrap();
        assert!(page.is_file());
        assert!(mount.fs.metadata(Path::new("/../elsewhere")).is_err());
    }
    let new = Path::new("/new");
    assert_eq!(reads.fs.create_dir(new), Err(FsError::PermissionDenied));
    assert_eq!(writes.fs.create_dir(new), Ok(()));
    assert!(host.path().join("elsewhere/new").is_dir());
}

#[tokio::test]
async fn a_file_is_no_folder() {
    let file = tempfile::tempfile().unwrap();
    let folder: HandedFolder = format!("{}:/app", file.as_raw_fd()).parse().unwrap();
    assert!(folder.mount().is_err());
}
