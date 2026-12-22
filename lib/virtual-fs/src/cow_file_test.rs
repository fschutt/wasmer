use std::path::Path;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{CopyOnWriteFile, CowState};
use crate::{BufferFile, FileSystem, VirtualFile, mem_fs};

#[tokio::test]
async fn a_copy_on_write_file_keeps_the_lower_key_after_the_copy() {
    let fs = mem_fs::FileSystem::default();
    let path = Path::new("/lower.txt");
    let mut lower = fs
        .new_open_options()
        .create(true)
        .write(true)
        .read(true)
        .open(path)
        .unwrap();
    lower.write_all(b"lower data").await.unwrap();
    let lower_key = lower.lock_key();
    assert!(lower_key.is_some());

    let lower = fs.new_open_options().read(true).open(path).unwrap();
    let mut file = CopyOnWriteFile::new(lower);
    assert_eq!(file.lock_key(), lower_key);

    file.start_copy();
    let mut buf = [0u8; 5];
    file.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"lower");
    assert!(matches!(file.state, CowState::Copied(_)));

    assert_eq!(file.lock_key(), lower_key);
}

#[test]
fn a_copy_on_write_file_over_a_keyless_file_has_no_key() {
    let file = CopyOnWriteFile::new(Box::new(BufferFile::default()));

    assert_eq!(file.lock_key(), None);
}
