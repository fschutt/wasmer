//! Files with several names: `ln a b` in the file system in memory.

use std::path::Path;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::{FileSystem as _, FsError, OverlayFileSystem, mem_fs::FileSystem, ops};

/// A file system with the folder `/d` and the file `/a`, in which `one` is written.
async fn with_a_file() -> FileSystem {
    let fs = FileSystem::default();
    fs.create_dir(Path::new("/d")).unwrap();
    ops::write(&fs, "/a", b"one").await.unwrap();
    fs
}

async fn text(fs: &FileSystem, path: &str) -> Result<String, FsError> {
    ops::read_to_string(fs, path).await
}

fn link(fs: &FileSystem, source: &str, target: &str) -> Result<(), FsError> {
    fs.hard_link(Path::new(source), Path::new(target))
}

fn remove(fs: &FileSystem, path: &str) -> Result<(), FsError> {
    fs.remove_file(Path::new(path))
}

fn links(fs: &FileSystem, path: &str) -> Option<u64> {
    fs.metadata(Path::new(path)).unwrap().links
}

/// The files, folders and links that the file system keeps, the root included.
fn kept(fs: &FileSystem) -> usize {
    fs.inner.read().unwrap().storage.len()
}

#[tokio::test]
async fn both_names_lead_to_the_same_bytes() {
    let fs = with_a_file().await;
    link(&fs, "/a", "/d/b").unwrap();

    ops::write(&fs, "/d/b", b"two").await.unwrap();

    assert_eq!(text(&fs, "/a").await.unwrap(), "two");
    let (a, b) = (
        fs.metadata(Path::new("/a")).unwrap(),
        fs.metadata(Path::new("/d/b")).unwrap(),
    );
    assert_eq!((a.links, b.links), (Some(2), Some(2)));
    assert_eq!(a.file_id, b.file_id);
    let listed: Vec<_> = fs
        .read_dir(Path::new("/d"))
        .unwrap()
        .map(|entry| entry.unwrap())
        .map(|entry| (entry.path(), entry.metadata().unwrap().links))
        .collect();
    assert_eq!(listed, [(Path::new("/d/b").to_path_buf(), Some(2))]);
}

/// `ln a b; rm a` and `ln a b; rm b`: the name that was removed is gone, and the other
/// one still has the file.
#[tokio::test]
async fn each_name_can_go_first() {
    for (gone, left) in [("/a", "/b"), ("/b", "/a")] {
        let fs = with_a_file().await;
        link(&fs, "/a", "/b").unwrap();

        remove(&fs, gone).unwrap();

        assert_eq!(text(&fs, gone).await, Err(FsError::EntryNotFound));
        assert_eq!(text(&fs, left).await.unwrap(), "one");
        assert_eq!(links(&fs, left), Some(1));
        assert_eq!(kept(&fs), 3, "the root, /d and the file");

        remove(&fs, left).unwrap();
        assert_eq!(kept(&fs), 2, "the file went with its last name");
    }
}

#[tokio::test]
async fn an_open_file_outlives_both_names() {
    let fs = with_a_file().await;
    link(&fs, "/a", "/b").unwrap();
    let mut open = fs
        .new_open_options()
        .read(true)
        .write(true)
        .open("/a")
        .unwrap();
    assert_eq!(open.links(), Some(2));

    remove(&fs, "/a").unwrap();
    remove(&fs, "/b").unwrap();

    assert_eq!(open.links(), Some(0));
    let mut read = String::new();
    open.read_to_string(&mut read).await.unwrap();
    open.write_all(b" more").await.unwrap();
    assert_eq!(read, "one");
    assert_eq!(kept(&fs), 3);
    drop(open);
    assert_eq!(kept(&fs), 2, "the file went with its last handle");
}

/// The place of a file is given to the next new file once it is free. While one name is
/// left it is not free, also when a handle to the file was closed in between.
#[tokio::test]
async fn a_closed_handle_does_not_free_a_file_that_has_a_name() {
    let fs = with_a_file().await;
    link(&fs, "/a", "/b").unwrap();
    let open = fs.new_open_options().read(true).open("/a").unwrap();
    remove(&fs, "/a").unwrap();
    drop(open);

    ops::write(&fs, "/c", b"another file").await.unwrap();

    assert_eq!(text(&fs, "/b").await.unwrap(), "one");
}

#[tokio::test]
async fn a_new_name_takes_no_place_that_is_taken() {
    let fs = with_a_file().await;
    ops::write(&fs, "/b", b"other").await.unwrap();

    assert_eq!(link(&fs, "/a", "/b"), Err(FsError::AlreadyExists));
    assert_eq!(link(&fs, "/a", "/d"), Err(FsError::AlreadyExists));
    assert_eq!(link(&fs, "/a", "/a"), Err(FsError::AlreadyExists));
    assert_eq!(link(&fs, "/none", "/c"), Err(FsError::EntryNotFound));
    assert_eq!(link(&fs, "/a", "/none/c"), Err(FsError::EntryNotFound));
    assert_eq!(link(&fs, "/d", "/e"), Err(FsError::PermissionDenied));

    assert_eq!(text(&fs, "/b").await.unwrap(), "other");
    assert_eq!(links(&fs, "/a"), Some(1));
}

/// As rename(2): with two names of one file `mv a b` does nothing, and a rename onto
/// another file takes one name away from that one.
#[tokio::test]
async fn renames_move_one_name() {
    let fs = with_a_file().await;
    link(&fs, "/a", "/b").unwrap();
    ops::write(&fs, "/c", b"other").await.unwrap();
    link(&fs, "/c", "/d/c").unwrap();

    fs.rename(Path::new("/a"), Path::new("/b")).await.unwrap();
    assert_eq!(text(&fs, "/a").await.unwrap(), "one");
    assert_eq!(links(&fs, "/b"), Some(2));

    fs.rename(Path::new("/b"), Path::new("/c")).await.unwrap();
    assert_eq!(text(&fs, "/c").await.unwrap(), "one");
    assert_eq!(text(&fs, "/b").await, Err(FsError::EntryNotFound));
    assert_eq!(text(&fs, "/d/c").await.unwrap(), "other");
    assert_eq!((links(&fs, "/a"), links(&fs, "/d/c")), (Some(2), Some(1)));

    fs.rename(Path::new("/c"), Path::new("/d/e")).await.unwrap();
    assert_eq!(text(&fs, "/d/e").await.unwrap(), "one");
    assert_eq!(links(&fs, "/a"), Some(2));
}

/// In one folder with `b` before `a`, `mv a b` removes the first name, so `a` moves up.
#[tokio::test]
async fn a_rename_onto_an_earlier_name_of_the_folder() {
    let fs = FileSystem::default();
    for name in ["/b", "/a", "/c"] {
        ops::write(&fs, name, name.as_bytes()).await.unwrap();
    }

    fs.rename(Path::new("/a"), Path::new("/b")).await.unwrap();

    assert_eq!(text(&fs, "/b").await.unwrap(), "/a");
    assert_eq!(text(&fs, "/c").await.unwrap(), "/c");
    assert_eq!(text(&fs, "/a").await, Err(FsError::EntryNotFound));
}

#[tokio::test]
async fn a_symbolic_link_can_have_two_names() {
    let fs = with_a_file().await;
    fs.create_symlink(Path::new("a"), Path::new("/s")).unwrap();
    link(&fs, "/s", "/t").unwrap();

    remove(&fs, "/s").unwrap();

    assert_eq!(fs.readlink(Path::new("/t")).unwrap(), Path::new("a"));
    remove(&fs, "/t").unwrap();
    assert_eq!(kept(&fs), 3);
}

/// Of a file in the layer below, which is read-only, `ln` can make no second name.
#[tokio::test]
async fn an_overlay_links_what_its_upper_layer_has() {
    let below = with_a_file().await;
    let overlay = OverlayFileSystem::new(FileSystem::default(), [below]);
    ops::write(&overlay, "/u", b"upper").await.unwrap();

    let link = |source: &str, target: &str| overlay.hard_link(Path::new(source), Path::new(target));
    assert_eq!(link("/a", "/b"), Err(FsError::Unsupported));
    assert_eq!(link("/none", "/b"), Err(FsError::EntryNotFound));
    assert_eq!(link("/u", "/a"), Err(FsError::AlreadyExists));

    // A file of the layer below is deleted, and its name is used again.
    overlay.remove_file(Path::new("/a")).unwrap();
    assert_eq!(link("/none", "/a"), Err(FsError::EntryNotFound));
    assert!(!ops::exists(&overlay, "/a"), "it stays deleted");
    link("/u", "/a").unwrap();
    overlay.remove_file(Path::new("/u")).unwrap();
    assert_eq!(ops::read_to_string(&overlay, "/a").await.unwrap(), "upper");
}
