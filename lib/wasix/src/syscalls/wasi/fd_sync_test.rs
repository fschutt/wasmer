use std::path::Path;

use virtual_fs::mem_fs;

use super::*;

/// A directory fsync succeeds where the file system has nothing to flush,
/// and a file system's error reaches the guest as its errno.
#[test]
fn sync_dir_maps_the_file_system_answer() {
    let fs = mem_fs::FileSystem::default();
    fs.create_dir(Path::new("/pg_xact")).unwrap();
    assert_eq!(sync_dir(&fs, Path::new("/pg_xact")), Errno::Success);

    #[derive(Debug)]
    struct NotADir;
    impl FileSystem for NotADir {
        fn readlink(&self, _: &Path) -> virtual_fs::Result<std::path::PathBuf> {
            Err(FsError::Unsupported)
        }
        fn read_dir(&self, _: &Path) -> virtual_fs::Result<virtual_fs::ReadDir> {
            Err(FsError::Unsupported)
        }
        fn create_dir(&self, _: &Path) -> virtual_fs::Result<()> {
            Err(FsError::Unsupported)
        }
        fn remove_dir(&self, _: &Path) -> virtual_fs::Result<()> {
            Err(FsError::Unsupported)
        }
        fn rename<'a>(
            &'a self,
            _: &'a Path,
            _: &'a Path,
        ) -> futures::future::BoxFuture<'a, virtual_fs::Result<()>> {
            Box::pin(async { Err(FsError::Unsupported) })
        }
        fn metadata(&self, _: &Path) -> virtual_fs::Result<virtual_fs::Metadata> {
            Err(FsError::Unsupported)
        }
        fn symlink_metadata(&self, _: &Path) -> virtual_fs::Result<virtual_fs::Metadata> {
            Err(FsError::Unsupported)
        }
        fn remove_file(&self, _: &Path) -> virtual_fs::Result<()> {
            Err(FsError::Unsupported)
        }
        fn new_open_options(&self) -> virtual_fs::OpenOptions<'_> {
            unreachable!("the test only syncs")
        }
        fn sync_dir(&self, _: &Path) -> virtual_fs::Result<()> {
            Err(FsError::BaseNotDirectory)
        }
    }
    assert_eq!(sync_dir(&NotADir, Path::new("/file")), Errno::Notdir);
}
