use std::{io, os::fd::OwnedFd, path::PathBuf, sync::Arc};

use virtual_fs::host_fs;
use wasmer::{Engine, Module};

use super::{CacheError, ModuleCache, ModuleHash, filesystem::file_of};
use crate::runtime::task_manager::tokio::TokioTaskManager;

/// The modules in a folder of compiled code that another program has opened for this one.
///
/// Example: a server compiles the apps of all its websites into one folder. Each engine gets this
/// folder open and only reads it, so the engine of one website cannot change the code of another. A
/// module that has no file there is compiled and lives as long as the program that asked for it.
#[derive(Debug, Clone)]
pub struct HandedCache {
    folder: host_fs::FileSystem,
    task_manager: Arc<TokioTaskManager>,
}

impl HandedCache {
    /// # Errors
    ///
    /// When it is no folder, and on a system that cannot be told to stay below it.
    pub fn new(folder: OwnedFd, task_manager: Arc<TokioTaskManager>) -> io::Result<Self> {
        let folder = host_fs::FileSystem::of_folder(task_manager.runtime_handle(), folder)?;
        Ok(Self {
            folder,
            task_manager,
        })
    }

    /// Runs `work` where it may wait for the disk. The caller can be on a thread without tokio.
    async fn on_the_disk<T: Send + 'static>(
        &self,
        work: impl FnOnce(&host_fs::FileSystem) -> T + Send + 'static,
    ) -> T {
        let folder = self.folder.clone();
        self.task_manager
            .runtime_handle()
            .spawn_blocking(move || work(&folder))
            .await
            .unwrap()
    }
}

fn file(key: ModuleHash, engine: &Engine) -> PathBuf {
    file_of(key, &engine.deterministic_id(), &engine.artifact_format())
}

fn load(
    folder: &host_fs::FileSystem,
    path: PathBuf,
    engine: &Engine,
) -> Result<Module, CacheError> {
    let file = match folder.open_host_file(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(CacheError::NotFound),
        Err(error) => return Err(CacheError::FileRead { path, error }),
    };
    // SAFETY: whoever handed the folder over has put the modules there, or has checked them.
    unsafe { Module::deserialize_from_open_file(engine, file) }.map_err(CacheError::Deserialize)
}

#[async_trait::async_trait]
impl ModuleCache for HandedCache {
    #[tracing::instrument(level = "debug", skip_all, fields(% key))]
    async fn load(&self, key: ModuleHash, engine: &Engine) -> Result<Module, CacheError> {
        let path = file(key, engine);
        let engine = engine.clone();
        let loaded = self
            .on_the_disk(move |folder| load(folder, path, &engine))
            .await;
        match &loaded {
            Ok(_) | Err(CacheError::NotFound) => {}
            Err(why) => tracing::warn!(
                error = why as &dyn std::error::Error,
                "The compiled code in the handed folder cannot be used",
            ),
        }
        loaded
    }

    async fn contains(&self, key: ModuleHash, engine: &Engine) -> Result<bool, CacheError> {
        let path = file(key, engine);
        self.on_the_disk(move |folder| match folder.open_host_file(&path) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(CacheError::FileRead { path, error }),
        })
        .await
    }

    /// Writes no file: the folder belongs to the program that has opened it.
    async fn save(
        &self,
        key: ModuleHash,
        engine: &Engine,
        _module: &Module,
    ) -> Result<(), CacheError> {
        tracing::warn!(
            path = %file(key, engine).display(),
            "This module was compiled here, and the next start compiles it again: the handed folder has no code of it",
        );
        Ok(())
    }
}

#[cfg(test)]
#[path = "handed_test.rs"]
mod tests;
