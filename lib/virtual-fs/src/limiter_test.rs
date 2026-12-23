//! A file in memory grows by what a program asks for: what is not there is an
//! error of the program, and the file stays as it was.

use std::io;

use tokio::io::AsyncWriteExt;

use crate::{FileSystem as _, FsError, VirtualFile, mem_fs::FileSystem};

fn new_file(fs: &FileSystem) -> Box<dyn VirtualFile + Send + Sync> {
    fs.new_open_options()
        .write(true)
        .create_new(true)
        .open("/file")
        .unwrap()
}

/// The longest file there is; no store holds it.
const HUGE: u64 = i64::MAX as u64;

#[tokio::test]
async fn a_file_larger_than_the_memory_is_refused() {
    let fs = FileSystem::default();
    let mut file = new_file(&fs);
    file.write_all(b"abc").await.unwrap();
    assert_eq!(file.set_len(HUGE), Err(FsError::StorageFull));
    assert_eq!(file.size(), 3);

    use tokio::io::AsyncSeekExt;
    file.seek(io::SeekFrom::Start(HUGE)).await.unwrap();
    let err = file.write_all(b"d").await.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::StorageFull);
    assert_eq!(file.size(), 3);

    file.seek(io::SeekFrom::End(0)).await.unwrap();
    file.write_all(b"def").await.unwrap();
    assert_eq!(file.size(), 6);
}

#[test]
fn a_full_store_keeps_its_name_as_an_io_error() {
    let err = io::Error::from(FsError::StorageFull);
    assert_eq!(err.kind(), io::ErrorKind::StorageFull);
    assert_eq!(FsError::from(err), FsError::StorageFull);
}

#[cfg(feature = "tracking")]
mod tracking {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use super::*;
    use crate::limiter::FsMemoryLimiter;

    const LIMIT: usize = 1 << 20;

    #[derive(Debug, Default)]
    struct Limit(AtomicUsize);

    impl FsMemoryLimiter for Limit {
        fn on_grow(&self, grown_bytes: usize) -> Result<(), FsError> {
            let used = self.0.fetch_add(grown_bytes, Ordering::SeqCst) + grown_bytes;
            if used > LIMIT {
                self.0.fetch_sub(grown_bytes, Ordering::SeqCst);
                return Err(FsError::StorageFull);
            }
            Ok(())
        }

        fn on_shrink(&self, shrunk_bytes: usize) {
            let before = self.0.fetch_sub(shrunk_bytes, Ordering::SeqCst);
            assert!(before >= shrunk_bytes, "gave back more than it took");
        }
    }

    #[tokio::test]
    async fn the_limiter_is_asked_before_the_file_grows() {
        let limit = Arc::new(Limit::default());
        let fs = FileSystem::default();
        fs.set_memory_limiter(limit.clone());
        let mut file = new_file(&fs);
        assert_eq!(file.set_len(8 * LIMIT as u64), Err(FsError::StorageFull));
        assert_eq!((file.size(), limit.0.load(Ordering::SeqCst)), (0, 0));

        // Up to the limit in small pieces, though twice the room is not allowed.
        for _ in 0..LIMIT / 4096 {
            file.write_all(&[1; 4096]).await.unwrap();
        }
        assert_eq!(file.size(), LIMIT as u64);
        assert!(file.write_all(&[1]).await.is_err());
        assert_eq!(limit.0.load(Ordering::SeqCst), LIMIT);

        drop(file);
        fs.remove_file("/file".as_ref()).unwrap();
        assert_eq!(limit.0.load(Ordering::SeqCst), 0);
    }
}
