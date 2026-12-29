//! The file of a compiled module.
//!
//! It is opened once. The code that is mapped, the debug information and the bytes of
//! `serialize` all come from this one open file. So they belong together, also when another
//! file has got its name since, and a file that came open from another program needs no path.

use std::{
    fs::File,
    io::{self, Read as _, Seek as _},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};

#[derive(Clone)]
pub(crate) struct ArtifactFile {
    /// Behind a lock, because its copies share one position for reading.
    file: Arc<Mutex<File>>,
    /// Where a debugger finds the symbols.
    #[cfg_attr(not(all(unix, feature = "compiler")), allow(dead_code))]
    pub(crate) path: Option<PathBuf>,
}

impl ArtifactFile {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        Ok(Self {
            file: Arc::new(Mutex::new(File::open(path)?)),
            path: Some(path.to_path_buf()),
        })
    }

    /// A file that is open already. Its path is not known here.
    pub(crate) fn from_open(file: File) -> Self {
        Self {
            file: Arc::new(Mutex::new(file)),
            path: None,
        }
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, File> {
        self.file.lock().unwrap()
    }

    /// The whole file, from its first byte.
    pub(crate) fn read(&self) -> io::Result<Vec<u8>> {
        let mut file = self.lock();
        file.rewind()?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    }
}
