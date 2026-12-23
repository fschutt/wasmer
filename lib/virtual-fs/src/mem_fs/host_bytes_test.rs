use std::path::Path;

use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use super::*;
use crate::{FileSystem as _, VirtualFile, mem_fs::FileSystem};

type Handle = Box<dyn VirtualFile + Send + Sync>;

fn open(fs: &FileSystem, write: bool) -> Handle {
    fs.new_open_options()
        .read(true)
        .write(write)
        .create(write)
        .open(Path::new("/f"))
        .unwrap()
}

async fn text(file: &mut Handle) -> String {
    let mut all = String::new();
    file.rewind().await.unwrap();
    file.read_to_string(&mut all).await.unwrap();
    all
}

#[tokio::test]
async fn a_mapped_file_and_its_handles_show_the_same_bytes() {
    let fs = FileSystem::default();
    let mut file = open(&fs, true);
    file.write_all(b"hello world").await.unwrap();
    let host = file.host_file().unwrap().unwrap();
    assert!(host.writable);
    let object = File::from(host.fd);

    // Written through the object (as a mapping does), read by any handle.
    object.write_all_at(b"HELLO", 0).unwrap();
    assert_eq!(text(&mut file).await, "HELLO world");
    assert_eq!(text(&mut open(&fs, false)).await, "HELLO world");

    // Written, grown and cut by a handle, seen in the object.
    file.seek(io::SeekFrom::End(0)).await.unwrap();
    file.write_all(b"!!").await.unwrap();
    assert_eq!(object.metadata().unwrap().len(), 13);
    file.set_len(5).unwrap();
    assert_eq!(object.metadata().unwrap().len(), 5);
    assert_eq!(file.size(), 5);
    file.set_len(8).unwrap();
    assert_eq!(text(&mut file).await, "HELLO\0\0\0");
}

#[tokio::test]
async fn every_open_of_a_file_gets_the_same_object() {
    use std::os::unix::fs::MetadataExt;
    let fs = FileSystem::default();
    let ino = |file: &mut Handle| {
        let host = file.host_file().unwrap().unwrap();
        File::from(host.fd).metadata().unwrap().ino()
    };
    let (mut a, mut b) = (open(&fs, true), open(&fs, true));
    assert_eq!(ino(&mut a), ino(&mut b));
    let other = FileSystem::default();
    assert_ne!(ino(&mut a), ino(&mut open(&other, true)), "another file system");
}

#[tokio::test]
async fn a_handle_for_reading_says_so() {
    let fs = FileSystem::default();
    drop(open(&fs, true));
    assert!(!open(&fs, false).host_file().unwrap().unwrap().writable);
}

#[tokio::test]
async fn opening_with_truncate_empties_the_object() {
    let fs = FileSystem::default();
    let mut file = open(&fs, true);
    file.write_all(b"old").await.unwrap();
    let object = File::from(file.host_file().unwrap().unwrap().fd);
    fs.new_open_options()
        .write(true)
        .truncate(true)
        .open(Path::new("/f"))
        .unwrap();
    assert_eq!(object.metadata().unwrap().len(), 0);
}

#[test]
fn zeros_stay_sparse() {
    use std::os::unix::fs::MetadataExt;
    let mut bytes = vec![0u8; 8 << 20];
    bytes[3 << 20] = 7;
    let host = HostBytes::new(&bytes, None).unwrap();
    let mut back = vec![1u8; bytes.len()];
    assert_eq!(host.read_at(&mut back, 0).unwrap(), bytes.len());
    assert!(back == bytes);
    assert!(host.file.metadata().unwrap().blocks() * 512 <= 128 << 10);
    assert_eq!(host.read_at(&mut back, bytes.len() + 1).unwrap(), 0);
}
