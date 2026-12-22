use std::path::Path;

use virtual_fs::{FileSystem, FsError};

use crate::VIRTUAL_ROOT_FD;

use super::*;

impl JournalEffector {
    pub fn save_path_create_directory(
        ctx: &mut FunctionEnvMut<'_, WasiEnv>,
        fd: Fd,
        path: String,
    ) -> anyhow::Result<()> {
        Self::save_event(
            ctx,
            JournalEntry::CreateDirectoryV1 {
                fd,
                path: path.into(),
            },
        )
    }

    pub fn apply_path_create_directory(
        ctx: &mut FunctionEnvMut<'_, WasiEnv>,
        fd: Fd,
        path: &str,
    ) -> anyhow::Result<()> {
        // see `VIRTUAL_ROOT_FD` for details as to why this exists
        if fd == VIRTUAL_ROOT_FD {
            match ctx.data().state.fs.root_fs.create_dir(Path::new(path)) {
                // The file system may have outlived the program that made the directory.
                Ok(()) | Err(FsError::AlreadyExists) => {}
                Err(err) => return Err(err.into()),
            }
        } else {
            crate::syscalls::path_create_directory_internal(ctx, fd, path).map_err(|err| {
                anyhow::format_err!(
                    "journal restore error: failed to create directory path (fd={fd}, path={path}) - {err}")
            })?;
        }
        Ok(())
    }
}
