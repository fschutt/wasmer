//! A view of one directory of another [`FileSystem`], seen as its root.
//!
//! [`MountFileSystem::mount_union_with_source`](crate::MountFileSystem::mount_union_with_source)
//! uses it to put what is already visible at a path and a new mount's source
//! directory side by side in an [`OverlayFileSystem`](crate::OverlayFileSystem).

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::*;

#[derive(Debug, Clone)]
pub struct ScopedFileSystem {
    inner: Arc<dyn FileSystem + Send + Sync>,
    base: PathBuf,
}

impl ScopedFileSystem {
    /// `base` is the directory of `inner` that this file system shows as `/`.
    pub fn new(inner: Arc<dyn FileSystem + Send + Sync>, base: impl Into<PathBuf>) -> Self {
        let base = base.into();
        let base = Path::new("/").join(base.strip_prefix("/").unwrap_or(&base));
        Self { inner, base }
    }

    fn inner_path(&self, path: &Path) -> PathBuf {
        let relative = path.strip_prefix("/").unwrap_or(path);
        if relative.as_os_str().is_empty() {
            self.base.clone()
        } else {
            self.base.join(relative)
        }
    }

    fn outer_path(&self, path: &Path) -> PathBuf {
        match path.strip_prefix(&self.base) {
            Ok(relative) => Path::new("/").join(relative),
            Err(_) => path.to_path_buf(),
        }
    }
}

impl FileSystem for ScopedFileSystem {
    fn readlink(&self, path: &Path) -> Result<PathBuf> {
        self.inner.readlink(&self.inner_path(path))
    }

    fn read_dir(&self, path: &Path) -> Result<ReadDir> {
        let entries = self.inner.read_dir(&self.inner_path(path))?;
        Ok(ReadDir::new(
            entries
                .data
                .into_iter()
                .map(|entry| DirEntry {
                    path: self.outer_path(&entry.path),
                    metadata: entry.metadata,
                })
                .collect(),
        ))
    }

    fn create_dir(&self, path: &Path) -> Result<()> {
        self.inner.create_dir(&self.inner_path(path))
    }

    fn create_symlink(&self, source: &Path, target: &Path) -> Result<()> {
        self.inner.create_symlink(source, &self.inner_path(target))
    }

    fn hard_link(&self, source: &Path, target: &Path) -> Result<()> {
        self.inner
            .hard_link(&self.inner_path(source), &self.inner_path(target))
    }

    fn remove_dir(&self, path: &Path) -> Result<()> {
        self.inner.remove_dir(&self.inner_path(path))
    }

    fn rename<'a>(&'a self, from: &'a Path, to: &'a Path) -> BoxFuture<'a, Result<()>> {
        let from = self.inner_path(from);
        let to = self.inner_path(to);
        Box::pin(async move { self.inner.rename(&from, &to).await })
    }

    fn metadata(&self, path: &Path) -> Result<Metadata> {
        self.inner.metadata(&self.inner_path(path))
    }

    fn symlink_metadata(&self, path: &Path) -> Result<Metadata> {
        self.inner.symlink_metadata(&self.inner_path(path))
    }

    fn remove_file(&self, path: &Path) -> Result<()> {
        self.inner.remove_file(&self.inner_path(path))
    }

    fn new_open_options(&self) -> OpenOptions<'_> {
        OpenOptions::new(self)
    }
}

impl FileOpener for ScopedFileSystem {
    fn open(
        &self,
        path: &Path,
        conf: &OpenOptionsConfig,
    ) -> Result<Box<dyn VirtualFile + Send + Sync + 'static>> {
        self.inner
            .new_open_options()
            .options(conf.clone())
            .open(self.inner_path(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn scoped_view_maps_paths_both_ways() {
        let inner = mem_fs::FileSystem::default();
        inner.create_dir(Path::new("/bin")).unwrap();
        inner
            .new_open_options()
            .create(true)
            .write(true)
            .open(Path::new("/bin/sh"))
            .unwrap();
        let scoped = ScopedFileSystem::new(Arc::new(inner.clone()), "/bin");

        assert!(scoped.metadata(Path::new("/")).unwrap().is_dir());
        assert!(scoped.metadata(Path::new("/sh")).unwrap().is_file());
        let names: Vec<_> = scoped
            .read_dir(Path::new("/"))
            .unwrap()
            .map(|entry| entry.unwrap().path)
            .collect();
        assert_eq!(names, vec![PathBuf::from("/sh")]);

        scoped
            .new_open_options()
            .create(true)
            .write(true)
            .open(Path::new("/env"))
            .unwrap();
        assert!(inner.metadata(Path::new("/bin/env")).unwrap().is_file());
    }
}
