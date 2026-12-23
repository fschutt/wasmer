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
    assert!(host.writable && !host.may_shrink);
    let object = File::from(host.fd);

    // Written through the object (as a mapping does), read by any handle.
    object.write_all_at(b"HELLO", 0).unwrap();
    assert_eq!(text(&mut file).await, "HELLO world");
    assert_eq!(text(&mut open(&fs, false)).await, "HELLO world");

    // Written, grown and cut by a handle, seen in the object.
    file.seek(io::SeekFrom::End(0)).await.unwrap();
    file.write_all(b"!!").await.unwrap();
    let bytes = |at: u64, len: usize| {
        let mut bytes = vec![1u8; len];
        object.read_exact_at(&mut bytes, at).unwrap();
        bytes
    };
    assert_eq!(bytes(0, 13), b"HELLO world!!");
    // Cut short: the page stays, and is zero behind the end.
    file.set_len(5).unwrap();
    assert_eq!(object.metadata().unwrap().len(), 65536);
    assert_eq!(bytes(5, 65531), vec![0; 65531]);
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
    assert_ne!(
        ino(&mut a),
        ino(&mut open(&other, true)),
        "another file system"
    );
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
    let mut bytes = [1u8; 3];
    object.read_exact_at(&mut bytes, 0).unwrap();
    assert_eq!(bytes, [0; 3]);
    assert_eq!(fs.metadata(Path::new("/f")).unwrap().len(), 0);
}

#[test]
fn the_object_never_gets_shorter() {
    let mut host = HostBytes::new(&[7; 200_000], None).unwrap();
    let size = |host: &HostBytes| host.file.metadata().unwrap().len();
    assert_eq!(size(&host), 4 * 65536);
    host.set_len(10).unwrap();
    assert_eq!((host.len(), size(&host)), (10, 4 * 65536));
    // What comes back after it was cut is zero.
    host.set_len(150_000).unwrap();
    let mut back = vec![1u8; 200_000];
    assert_eq!(host.read_at(&mut back, 0).unwrap(), 150_000);
    assert!(back[..10].iter().all(|&b| b == 7) && back[10..150_000].iter().all(|&b| b == 0));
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

#[tokio::test]
async fn a_long_hole_takes_no_memory() {
    use std::os::unix::fs::MetadataExt;
    const LONG: u64 = 1 << 40;
    let fs = FileSystem::default();
    let mut file = open(&fs, true);
    file.write_all(b"abc").await.unwrap();
    // One hole by a write far behind the end, one by the length of the file.
    file.seek(io::SeekFrom::Start(LONG)).await.unwrap();
    file.write_all(b"end").await.unwrap();
    file.set_len(2 * LONG).unwrap();
    assert_eq!(file.size(), 2 * LONG);
    let object = File::from(file.host_file().unwrap().unwrap().fd);
    assert!(object.metadata().unwrap().blocks() * 512 <= 1 << 20);

    let mut bytes = [1u8; 4];
    file.rewind().await.unwrap();
    file.read_exact(&mut bytes).await.unwrap();
    assert_eq!(&bytes, b"abc\0");
    file.seek(io::SeekFrom::Start(LONG - 1)).await.unwrap();
    file.read_exact(&mut bytes).await.unwrap();
    assert_eq!(&bytes, b"\0end");

    // Cut short and made longer again: what was behind the cut is gone.
    file.set_len(1).unwrap();
    file.set_len(2 * LONG).unwrap();
    file.seek(io::SeekFrom::Start(LONG)).await.unwrap();
    file.read_exact(&mut bytes[..3]).await.unwrap();
    assert_eq!(&bytes[..3], [0; 3]);
}
