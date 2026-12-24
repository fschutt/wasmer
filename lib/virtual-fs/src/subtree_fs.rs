//! A view of one folder of a file system as a file system of its own: the path `/` of the view is the folder.
//!
//! Stacking a package mount over a folder that already has files needs the files of that folder as a file system: the view holds the
//! file system and the folder, and every path is joined to the folder before it is handed on.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::*;

#[derive(Debug)]
pub struct SubtreeFileSystem {
    fs: Arc<dyn FileSystem + Send + Sync + 'static>,
    root: PathBuf,
}

impl SubtreeFileSystem {
    /// The folder `root` of `fs` as a file system.
    pub fn new(fs: Arc<dyn FileSystem + Send + Sync + 'static>, root: impl Into<PathBuf>) -> Self {
        Self {
            fs,
            root: root.into(),
        }
    }

    /// The path in the inner file system: `/a` of the view is `root/a`; a path that leaves the view by `..` is refused.
    fn inner(&self, path: &Path) -> Result<PathBuf> {
        let mut joined = self.root.clone();
        let mut depth = 0usize;
        for part in path.components() {
            match part {
                std::path::Component::RootDir | std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    if depth == 0 {
                        return Err(FsError::InvalidInput);
                    }
                    depth -= 1;
                    joined.pop();
                }
                std::path::Component::Normal(name) => {
                    depth += 1;
                    joined.push(name);
                }
                std::path::Component::Prefix(_) => return Err(FsError::InvalidInput),
            }
        }
        Ok(joined)
    }
}

impl FileSystem for SubtreeFileSystem {
    fn readlink(&self, path: &Path) -> Result<PathBuf> {
        self.fs.readlink(&self.inner(path)?)
    }

    fn read_dir(&self, path: &Path) -> Result<ReadDir> {
        self.fs.read_dir(&self.inner(path)?)
    }

    fn check_list_dir(&self, path: &Path) -> Result<()> {
        self.fs.check_list_dir(&self.inner(path)?)
    }

    fn create_dir(&self, path: &Path) -> Result<()> {
        self.fs.create_dir(&self.inner(path)?)
    }

    fn create_symlink(&self, source: &Path, target: &Path) -> Result<()> {
        self.fs.create_symlink(source, &self.inner(target)?)
    }

    fn hard_link(&self, source: &Path, target: &Path) -> Result<()> {
        self.fs
            .hard_link(&self.inner(source)?, &self.inner(target)?)
    }

    fn remove_dir(&self, path: &Path) -> Result<()> {
        self.fs.remove_dir(&self.inner(path)?)
    }

    fn rename<'a>(&'a self, from: &'a Path, to: &'a Path) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let (from, to) = (self.inner(from)?, self.inner(to)?);
            self.fs.rename(&from, &to).await
        })
    }

    fn metadata(&self, path: &Path) -> Result<Metadata> {
        self.fs.metadata(&self.inner(path)?)
    }

    fn symlink_metadata(&self, path: &Path) -> Result<Metadata> {
        self.fs.symlink_metadata(&self.inner(path)?)
    }

    fn remove_file(&self, path: &Path) -> Result<()> {
        self.fs.remove_file(&self.inner(path)?)
    }

    fn new_open_options(&self) -> OpenOptions<'_> {
        OpenOptions::new(self)
    }
}

impl FileOpener for SubtreeFileSystem {
    fn open(
        &self,
        path: &Path,
        conf: &OpenOptionsConfig,
    ) -> Result<Box<dyn VirtualFile + Send + Sync + 'static>> {
        self.fs
            .new_open_options()
            .options(conf.clone())
            .open(self.inner(path)?)
    }
}

#[cfg(test)]
mod tests {
    use std::{path::Path, sync::Arc};

    use crate::{FileSystem, FsError, SubtreeFileSystem, mem_fs};

    #[tokio::test]
    async fn a_folder_of_a_file_system_is_a_file_system_of_its_own() {
        let inner = mem_fs::FileSystem::default();
        inner.create_dir(Path::new("/bin")).unwrap();
        inner
            .new_open_options()
            .create(true)
            .write(true)
            .open("/bin/sh")
            .unwrap();
        inner
            .new_open_options()
            .create(true)
            .write(true)
            .open("/other")
            .unwrap();
        let view = SubtreeFileSystem::new(Arc::new(inner.clone()), "/bin");
        assert!(view.metadata(Path::new("/sh")).unwrap().is_file());
        assert!(view.metadata(Path::new("/")).unwrap().is_dir());
        assert_eq!(
            view.metadata(Path::new("/other")).unwrap_err(),
            FsError::EntryNotFound
        );
        // a path cannot climb out of the folder
        assert_eq!(
            view.metadata(Path::new("/../other")).unwrap_err(),
            FsError::InvalidInput
        );
        // a file made in the view is made in the folder
        view.new_open_options()
            .create(true)
            .write(true)
            .open("/new")
            .unwrap();
        assert!(inner.metadata(Path::new("/bin/new")).unwrap().is_file());
        let names: Vec<String> = view
            .read_dir(Path::new("/"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.contains(&"sh".to_string())
                && names.contains(&"new".to_string())
                && !names.contains(&"other".to_string()),
            "{names:?}"
        );
    }
}
