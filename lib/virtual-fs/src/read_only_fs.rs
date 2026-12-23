//! A file system that only reads: whatever the inner file system holds can be listed, read and measured, and every call that would
//! change it is refused with `PermissionDenied`. That holds for its open files too: WASIX deletes, cuts and touches a file that is
//! open through the open file and not by its name.

use std::{
    io,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use tokio::io::{AsyncRead, AsyncSeek, AsyncWrite, ReadBuf};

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

    fn list_dir(&self, path: &Path) -> Result<Vec<ListedEntry>> {
        self.fs.list_dir(path)
    }

    fn set_mode(&self, _path: &Path, _mode: u32) -> Result<()> {
        Err(FsError::PermissionDenied)
    }

    fn set_owner(&self, _path: &Path, _uid: u32, _gid: u32) -> Result<()> {
        Err(FsError::PermissionDenied)
    }

    fn set_times(&self, _path: &Path, _atime: Option<u64>, _mtime: Option<u64>) -> Result<()> {
        Err(FsError::PermissionDenied)
    }

    fn statfs(&self, path: &Path) -> Result<FsStats> {
        self.fs.statfs(path).map(FsStats::read_only)
    }

    fn links_from_own_root(&self) -> bool {
        self.fs.links_from_own_root()
    }

    fn lock_key_at(&self, path: &Path) -> Option<FileKey> {
        self.fs.lock_key_at(path)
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
        let file = self
            .fs
            .new_open_options()
            .options(conf.clone())
            .open(path)?;
        Ok(Box::new(ReadOnlyFile(file)))
    }
}

/// An open file of a [`ReadOnlyFileSystem`]: it can be read, measured and locked.
#[derive(Debug)]
struct ReadOnlyFile(Box<dyn VirtualFile + Send + Sync + 'static>);

fn refused() -> io::Error {
    io::ErrorKind::PermissionDenied.into()
}

impl VirtualFile for ReadOnlyFile {
    fn last_accessed(&self) -> u64 {
        self.0.last_accessed()
    }

    fn last_modified(&self) -> u64 {
        self.0.last_modified()
    }

    fn created_time(&self) -> u64 {
        self.0.created_time()
    }

    fn set_times(&mut self, _atime: Option<u64>, _mtime: Option<u64>) -> Result<()> {
        Err(FsError::PermissionDenied)
    }

    fn size(&self) -> u64 {
        self.0.size()
    }

    fn host_identity(&self) -> Option<HostFileIdentity> {
        self.0.host_identity()
    }

    fn settle_host_file(&self) -> bool {
        self.0.settle_host_file()
    }

    fn sync(&mut self, data_only: bool) -> Result<()> {
        self.0.sync(data_only)
    }

    #[cfg(unix)]
    fn host_file(&mut self) -> Result<Option<crate::HostFile>> {
        Ok(self.0.host_file()?.map(|file| crate::HostFile {
            writable: false,
            ..file
        }))
    }

    fn set_len(&mut self, _new_size: u64) -> Result<()> {
        Err(FsError::PermissionDenied)
    }

    fn set_mode(&mut self, _mode: u32) -> Result<()> {
        Err(FsError::PermissionDenied)
    }

    fn fs_stats(&self) -> Result<FsStats> {
        self.0.fs_stats().map(FsStats::read_only)
    }

    fn unlink(&mut self) -> Result<()> {
        Err(FsError::PermissionDenied)
    }

    fn is_open(&self) -> bool {
        self.0.is_open()
    }

    fn links(&self) -> Option<u64> {
        self.0.links()
    }

    fn stat(&self) -> Result<OpenFileStat> {
        self.0.stat()
    }

    fn lock_key(&self) -> Option<FileKey> {
        self.0.lock_key()
    }

    fn write_from_mmap(&mut self, _offset: u64, _len: u64) -> io::Result<()> {
        Err(refused())
    }

    fn copy_reference(
        &mut self,
        _src: Box<dyn VirtualFile + Send + Sync + 'static>,
    ) -> BoxFuture<'_, io::Result<()>> {
        Box::pin(async { Err(refused()) })
    }

    fn copy_from_owned_buffer(&mut self, _src: &OwnedBuffer) -> BoxFuture<'_, io::Result<()>> {
        Box::pin(async { Err(refused()) })
    }

    fn as_owned_buffer(&self) -> Option<OwnedBuffer> {
        self.0.as_owned_buffer()
    }

    fn poll_read_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        Pin::new(&mut *self.0).poll_read_ready(cx)
    }

    fn poll_write_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        Poll::Ready(Err(refused()))
    }
}

impl AsyncRead for ReadOnlyFile {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.0).poll_read(cx, buf)
    }
}

impl AsyncSeek for ReadOnlyFile {
    fn start_seek(mut self: Pin<&mut Self>, position: io::SeekFrom) -> io::Result<()> {
        Pin::new(&mut *self.0).start_seek(position)
    }

    fn poll_complete(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        Pin::new(&mut *self.0).poll_complete(cx)
    }
}

impl AsyncWrite for ReadOnlyFile {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(Err(refused()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use std::{path::Path, sync::Arc};

    use tokio::io::AsyncReadExt;

    use crate::{FileSystem, FsError, OwnedBuffer, ReadOnlyFileSystem, VirtualFile, mem_fs};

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
        // an open file refuses as well: WASIX changes a file that is open through it
        let mut file = ro.new_open_options().read(true).open("/d/f").unwrap();
        assert_eq!(file.unlink(), Err(FsError::PermissionDenied));
        assert_eq!(file.set_len(0), Err(FsError::PermissionDenied));
        assert_eq!(file.set_mode(0o777), Err(FsError::PermissionDenied));
        assert_eq!(
            file.set_times(Some(1), Some(1)),
            Err(FsError::PermissionDenied)
        );
        assert!(file.copy_from_owned_buffer(&OwnedBuffer::from_bytes(b"x".as_slice())).await.is_err());
        {
            use tokio::io::AsyncWriteExt;
            assert!(file.write_all(b"x").await.is_err());
        }
        assert_eq!(file.size(), 4);
        assert_eq!(
            ro.set_mode(Path::new("/d/f"), 0o777),
            Err(FsError::PermissionDenied)
        );
        assert!(inner.metadata(Path::new("/d/new")).is_err());
        assert!(inner.metadata(Path::new("/d/f")).unwrap().is_file());
    }
}
