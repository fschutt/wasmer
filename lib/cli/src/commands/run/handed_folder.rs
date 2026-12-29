//! `--folder=HANDLE:GUEST[:ro]`: a folder that the program which starts this one has opened, at a place of the guest.
//!
//! Example: a runner opens the files of a website and a folder for uploads, and starts the engine with
//! `--folder=4:/app:ro --folder=5:/app/uploads`. The guest reads the first and writes to the second. The engine needs no
//! right to open a path of the host for that, so a lock around it may close every path.

use std::{
    os::fd::OwnedFd,
    path::{Component, Path},
    str::FromStr,
    sync::Arc,
};

use anyhow::{Context, Result};
use tokio::runtime::Handle;
use virtual_fs::{FileSystem, ReadOnlyFileSystem, host_fs};
use wasmer_wasix::runners::MountedDirectory;

use super::handed::handed;

/// What the guest may do with the files of a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    ReadAndWrite,
    ReadOnly,
}

#[derive(Debug, Clone)]
pub struct HandedFolder {
    folder: Arc<OwnedFd>,
    guest: String,
    access: Access,
}

/// The place in the guest and the access, out of `/app:ro`.
fn place(text: &str) -> Result<(&str, Access), String> {
    let (guest, access) = match text.strip_suffix(":ro") {
        Some(guest) => (guest, Access::ReadOnly),
        None => (text, Access::ReadAndWrite),
    };
    let mut parts = Path::new(guest).components();
    let absolute = parts.next() == Some(Component::RootDir);
    if !absolute || !parts.all(|part| matches!(part, Component::Normal(_))) {
        return Err(format!(
            "{guest:?} is no absolute path of the guest; an example is 4:/app:ro"
        ));
    }
    Ok((guest, access))
}

impl FromStr for HandedFolder {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let (number, rest) = text
            .split_once(':')
            .ok_or("this is HANDLE:GUEST or HANDLE:GUEST:ro, for example 4:/app:ro")?;
        let (guest, access) = place(rest)?;
        Ok(Self {
            folder: Arc::new(handed(number)?),
            guest: guest.to_owned(),
            access,
        })
    }
}

impl HandedFolder {
    /// The folder as a part of the guest's file system.
    pub fn mount(&self) -> Result<MountedDirectory> {
        let files = self
            .folder
            .try_clone()
            .and_then(|folder| host_fs::FileSystem::of_folder(Handle::current(), folder))
            .with_context(|| format!("--folder: the handle for {}", self.guest))?;
        let files: Arc<dyn FileSystem + Send + Sync> = match self.access {
            Access::ReadAndWrite => Arc::new(files),
            Access::ReadOnly => Arc::new(ReadOnlyFileSystem::new(Arc::new(files))),
        };
        Ok(MountedDirectory {
            guest: self.guest.clone(),
            fs: files,
        })
    }
}

#[cfg(test)]
#[path = "handed_folder_test.rs"]
mod tests;
