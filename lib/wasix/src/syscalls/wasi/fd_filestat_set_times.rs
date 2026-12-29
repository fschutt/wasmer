use super::*;
use crate::syscalls::*;

/// ### `fd_filestat_set_times()`
/// Set timestamp metadata on a file
/// Inputs:
/// - `Timestamp st_atim`
///     Last accessed time
/// - `Timestamp st_mtim`
///     Last modified time
/// - `Fstflags fst_flags`
///     Bit-vector for controlling which times get set
#[instrument(level = "trace", skip_all, fields(%fd, %st_atim, %st_mtim), ret)]
pub fn fd_filestat_set_times(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    fd: WasiFd,
    st_atim: Timestamp,
    st_mtim: Timestamp,
    fst_flags: Fstflags,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;

    wasi_try_ok!(fd_filestat_set_times_internal(
        &mut ctx, fd, st_atim, st_mtim, fst_flags
    ));
    let env = ctx.data();

    #[cfg(feature = "journal")]
    if env.enable_journal {
        JournalEffector::save_fd_set_times(&mut ctx, fd, st_atim, st_mtim, fst_flags).map_err(
            |err| {
                tracing::error!("failed to save file set times event - {}", err);
                WasiError::Exit(ExitCode::from(Errno::Fault))
            },
        )?;
    }

    Ok(Errno::Success)
}

pub(crate) fn fd_filestat_set_times_internal(
    ctx: &mut FunctionEnvMut<'_, WasiEnv>,
    fd: WasiFd,
    st_atim: Timestamp,
    st_mtim: Timestamp,
    fst_flags: Fstflags,
) -> Result<(), Errno> {
    let env = ctx.data();
    let (_, mut state) = unsafe { env.get_memory_and_wasi_state(&ctx, 0) };
    let fd_entry = state.fs.get_fd(fd)?;

    if !fd_entry
        .inner
        .rights
        .contains(Rights::FD_FILESTAT_SET_TIMES)
    {
        return Err(Errno::Access);
    }

    set_inode_times(state, &fd_entry.inode, st_atim, st_mtim, fst_flags)
}

/// Sets the times that `fst_flags` names on the file, folder or symbolic link
/// behind `inode`. They are noted there only once the file has them.
pub(crate) fn set_inode_times(
    state: &WasiState,
    inode: &InodeGuard,
    st_atim: Timestamp,
    st_mtim: Timestamp,
    fst_flags: Fstflags,
) -> Result<(), Errno> {
    let atime = wanted_time(
        fst_flags.contains(Fstflags::SET_ATIM),
        fst_flags.contains(Fstflags::SET_ATIM_NOW),
        st_atim,
    )?;
    let mtime = wanted_time(
        fst_flags.contains(Fstflags::SET_MTIM),
        fst_flags.contains(Fstflags::SET_MTIM_NOW),
        st_mtim,
    )?;
    if atime.is_none() && mtime.is_none() {
        return Ok(());
    }

    let guard = inode.read();
    match guard.deref() {
        // An open handle first: it also reaches a file that was unlinked.
        Kind::File {
            handle: Some(handle),
            ..
        } => handle.write().unwrap().set_times(atime, mtime),
        Kind::File { path, .. } | Kind::Dir { path, .. } => {
            state.fs.root_fs.set_times(path, atime, mtime)
        }
        Kind::Symlink {
            path_to_symlink, ..
        } => {
            let path = crate::fs::PosixPath::new("/")
                .join(&crate::fs::PosixPath::from_path(path_to_symlink))
                .into_path_buf();
            match state.fs.root_fs.set_times(&path, atime, mtime) {
                // a link that only this process has
                Err(FsError::EntryNotFound) if state.fs.ephemeral_symlink_at(&path).is_some() => {
                    Ok(())
                }
                // GNU tar and cp go on without the times of links on a system that says ENOSYS
                Err(FsError::Unsupported) => return Err(Errno::Nosys),
                other => other,
            }
        }
        // no file behind it: the times noted below are all it has
        _ => Ok(()),
    }
    .map_err(fs_error_into_wasi_err)?;

    let mut stat = inode.stat.write().unwrap();
    stat.st_atim = atime.unwrap_or(stat.st_atim);
    stat.st_mtim = mtime.unwrap_or(stat.st_mtim);
    Ok(())
}

/// The time that a pair of flags asks for: the given one, the present one or none.
fn wanted_time(set: bool, set_now: bool, time: Timestamp) -> Result<Option<Timestamp>, Errno> {
    match (set, set_now) {
        (true, true) => Err(Errno::Inval),
        (true, false) => Ok(Some(time)),
        (false, true) => get_current_time_in_nanos().map(Some),
        (false, false) => Ok(None),
    }
}
