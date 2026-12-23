use std::fs;

use super::*;
use crate::{fs::NoEntryName, syscalls::*};

/// Returns Errno::Notemtpy if directory is not empty
#[instrument(level = "trace", skip_all, fields(%fd, path = field::Empty), ret)]
pub fn path_remove_directory<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    fd: WasiFd,
    path: WasmPtr<u8, M>,
    path_len: M::Offset,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;

    // TODO check if fd is a dir, ensure it's within sandbox, etc.
    let env = ctx.data();
    let (memory, mut state, _inodes) = unsafe { env.get_memory_and_wasi_state_and_inodes(&ctx, 0) };

    let base_dir = wasi_try_ok!(state.fs.get_dir_fd(fd));
    let path_str = unsafe { get_input_str_ok!(&memory, path, path_len) };
    Span::current().record("path", path_str.as_str());

    wasi_try_ok!(path_remove_directory_internal(
        &mut ctx, fd, base_dir, &path_str
    ));
    let env = ctx.data();

    #[cfg(feature = "journal")]
    if env.enable_journal {
        wasi_try_ok!(
            JournalEffector::save_path_remove_directory(&mut ctx, fd, path_str).map_err(|err| {
                tracing::error!("failed to save remove directory event - {}", err);
                Errno::Fault
            })
        )
    }

    Ok(Errno::Success)
}

pub(crate) fn path_remove_directory_internal(
    ctx: &mut FunctionEnvMut<'_, WasiEnv>,
    fd: WasiFd,
    base_dir: Fd,
    path: &str,
) -> Result<(), Errno> {
    let env = ctx.data();
    let (memory, state, inodes) = unsafe { env.get_memory_and_wasi_state_and_inodes(&ctx, 0) };

    let (parent_inode, owner, dir_name) =
        state
            .fs
            .get_owned_parent_of_entry(inodes, fd, path, true, |no_name| match no_name {
                NoEntryName::Root => Errno::Busy,
                NoEntryName::Dot => Errno::Inval,
                NoEntryName::DotDot => Errno::Notempty,
            })?;
    state
        .fs
        .check_path_right(&base_dir, &owner, Rights::PATH_REMOVE_DIRECTORY)?;

    // The look at the path puts a folder that no program of this engine has named yet
    // into its parent, and what somebody else took out of it since keeps it no longer.
    // Without the slash at the end: a link is not a folder, and `link/` must not take
    // away the folder that it leads to.
    let entry_path = path.trim_end_matches('/');
    let child_inode = state.fs.get_inode_at_path(inodes, fd, entry_path, false)?;
    if std::ptr::eq::<crate::fs::InodeVal>(&*child_inode, &*parent_inode) {
        // Both are locked below, and a lock that is taken twice waits for itself.
        return Err(Errno::Inval);
    }
    if let Kind::Dir { entries, .. } = child_inode.write().deref_mut() {
        entries.retain(|_, entry| !state.fs.is_deleted_outside(entry));
    }

    let mut guard = parent_inode.write();
    match guard.deref_mut() {
        Kind::Dir {
            entries: parent_entries,
            ..
        } => {
            {
                let Kind::Dir {
                    entries: ref child_entries,
                    path: ref child_path,
                    ..
                } = *child_inode.read()
                else {
                    return Err(Errno::Notdir);
                };

                if !child_entries.is_empty() {
                    return Err(Errno::Notempty);
                }

                if let Err(e) = state.fs_remove_dir(child_path) {
                    tracing::warn!(path = ?child_path, error = ?e, "failed to remove directory");
                    return Err(e);
                }
            }

            parent_entries.remove(&dir_name);

            Ok(())
        }
        Kind::Root { .. } => {
            trace!("directories directly in the root node can not be removed");
            Err(Errno::Access)
        }
        _ => {
            trace!("path is not a directory");
            Err(Errno::Notdir)
        }
    }
}
