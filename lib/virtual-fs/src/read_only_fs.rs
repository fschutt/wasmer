//! A file system that only reads: whatever the inner file system holds can be listed, read and measured, and every call that would
//! change it is refused with `PermissionDenied`.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::*;

#[derive(Debug)]
pub struct ReadOnlyFileSystem {
    fs: Arc<dyn FileSystem + Send + Sync + 'static>,
}

impl ReadOnlyFileSystem {
    /// The file system `fs`, read only.
    pub fn new(fs: Arc<dyn FileSystem + Send + Sync + 'static>) -> Self {
        Self { fs }
    }
}

impl FileSystem for ReadOnlyFileSystem {
    fn readlink(&self, path: &Path) -> Result<PathBuf> {
        self.fs.readlink(path)
    }

    fn read_dir(&self, path: &Path) -> Result<ReadDir> {
        self.fs.read_dir(path)
    }

    fn create_dir(&self, _path: &Path) -> Result<()> {
        Err(FsError::PermissionDenied)
    }

    fn create_symlink(&self, _source: &Path, _target: &Path) -> Result<()> {
        Err(FsError::PermissionDenied)
    }

    fn hard_link(&self, _source: &Path, _target: &Path) -> Result<()> {
        Err(FsError::PermissionDenied)
    }

    fn remove_dir(&self, _path: &Path) -> Result<()> {
        Err(FsError::PermissionDenied)
    }

    fn rename<'a>(&'a self, _from: &'a Path, _to: &'a Path) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Err(FsError::PermissionDenied) })
    }

    fn metadata(&self, path: &Path) -> Result<Metadata> {
        self.fs.metadata(path)
    }

    fn symlink_metadata(&self, path: &Path) -> Result<Metadata> {
        self.fs.symlink_metadata(path)
    }

    fn remove_file(&self, _path: &Path) -> Result<()> {
        Err(FsError::PermissionDenied)
    }

    fn new_open_options(&self) -> OpenOptions<'_> {
        OpenOptions::new(self)
    }
}

impl FileOpener for ReadOnlyFileSystem {
    fn open(
        &self,
        path: &Path,
        conf: &OpenOptionsConfig,
    ) -> Result<Box<dyn VirtualFile + Send + Sync + 'static>> {
        if conf.write || conf.append || conf.truncate || conf.create || conf.create_new {
            return Err(FsError::PermissionDenied);
        }
        self.fs.new_open_options().options(conf.clone()).open(path)
    }
}

#[cfg(test)]
mod tests {
    use std::{path::Path, sync::Arc};

    use tokio::io::AsyncReadExt;

    use crate::{FileSystem, FsError, ReadOnlyFileSystem, mem_fs};

    #[tokio::test]
    async fn a_read_only_file_system_reads_and_refuses_every_change() {
        let inner = mem_fs::FileSystem::default();
        inner.create_dir(Path::new("/d")).unwrap();
        {
            use tokio::io::AsyncWriteExt;
            let mut file = inner
                .new_open_options()
                .create(true)
                .write(true)
                .open("/d/f")
                .unwrap();
            file.write_all(b"seed").await.unwrap();
        }
        let ro = ReadOnlyFileSystem::new(Arc::new(inner.clone()));
        // reading works
        assert!(ro.metadata(Path::new("/d/f")).unwrap().is_file());
        assert_eq!(ro.read_dir(Path::new("/d")).unwrap().count(), 1);
        let mut text = Vec::new();
        ro.new_open_options()
            .read(true)
            .open("/d/f")
            .unwrap()
            .read_to_end(&mut text)
            .await
            .unwrap();
        assert_eq!(text, b"seed");
        // every change is refused, and the inner file system keeps what it had
        assert_eq!(
            ro.create_dir(Path::new("/e")),
            Err(FsError::PermissionDenied)
        );
        assert_eq!(
            ro.remove_file(Path::new("/d/f")),
            Err(FsError::PermissionDenied)
        );
        assert_eq!(
            ro.remove_dir(Path::new("/d")),
            Err(FsError::PermissionDenied)
        );
        assert_eq!(
            ro.rename(Path::new("/d/f"), Path::new("/d/g")).await,
            Err(FsError::PermissionDenied)
        );
        assert_eq!(
            ro.create_symlink(Path::new("f"), Path::new("/d/l")),
            Err(FsError::PermissionDenied)
        );
        for options in [
            ro.new_open_options().write(true).open("/d/f"),
            ro.new_open_options().append(true).open("/d/f"),
            ro.new_open_options()
                .truncate(true)
                .write(true)
                .open("/d/f"),
            ro.new_open_options().create(true).read(true).open("/d/new"),
            ro.new_open_options()
                .create_new(true)
                .write(true)
                .open("/d/new"),
        ] {
            assert_eq!(options.err(), Some(FsError::PermissionDenied));
        }
        assert!(inner.metadata(Path::new("/d/new")).is_err());
        assert!(inner.metadata(Path::new("/d/f")).unwrap().is_file());
    }
}
