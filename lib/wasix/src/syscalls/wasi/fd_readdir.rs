use super::*;
use crate::fs::{Inode, PosixPath};
use crate::syscalls::*;

/// ### `fd_readdir()`
/// Read data from directory specified by file descriptor
/// Inputs:
/// - `Fd fd`
///     File descriptor from which directory data will be read
/// - `void *buf`
///     Buffer where directory entries are stored
/// - `u32 buf_len`
///     Length of data in `buf`
/// - `Dircookie cookie`
///     Where the directory reading should start from
/// Output:
/// - `u32 *bufused`
///     The Number of bytes stored in `buf`; if less than `buf_len` then entire
///     directory has been read
#[instrument(level = "trace", skip_all, fields(%fd), ret)]
pub fn fd_readdir<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    fd: WasiFd,
    buf: WasmPtr<u8, M>,
    buf_len: M::Offset,
    cookie: Dircookie,
    bufused: WasmPtr<M::Offset, M>,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;

    let env = ctx.data();
    let (memory, mut state) = unsafe { env.get_memory_and_wasi_state(&ctx, 0) };
    // TODO: figure out how this is supposed to work;
    // is it supposed to pack the buffer full every time until it can't? or do one at a time?

    let buf_arr = wasi_try_mem_ok!(buf.slice(&memory, buf_len));
    let bufused_ref = bufused.deref(&memory);
    let working_dir = wasi_try_ok!(state.fs.get_fd(fd));
    if !working_dir.inner.rights.contains(Rights::FD_READDIR) {
        return Ok(Errno::Access);
    }
    // The listing belongs to the open file description that `working_dir` holds, so a descriptor
    // that closes while this call runs takes it along, and a new descriptor never sees it.
    let cached = if cookie != 0 {
        working_dir.inner.readdir.lock().unwrap().clone()
    } else {
        None
    };
    let entries: std::sync::Arc<Vec<(String, Filetype, u64)>> = {
        let guard = working_dir.inode.read();
        match guard.deref() {
            Kind::Dir { path, entries, .. } => {
                trace!("reading dir {:?}", path);
                // A read that continues at a cookie uses the listing of the call before.
                if let Some(listing) = cached {
                    listing
                } else {
                    // TODO: refactor this code
                    // we need to support multiple calls,
                    // simple and obviously correct implementation for now:
                    // maintain consistent order via lexacographic sorting
                    let mut entry_vec: Vec<(String, Filetype, u64)> =
                        wasi_try_ok!(state.fs_list_dir(path))
                            .into_iter()
                            .map(|entry| {
                                let name = entry
                                    .name
                                    .into_string()
                                    .unwrap_or_else(|name| name.to_string_lossy().into_owned());
                                let file_type =
                                    virtual_file_type_to_wasi_file_type(entry.file_type);
                                let ino = entry
                                    .file_id
                                    .unwrap_or_else(|| entry_ino(path, &name, file_type));
                                (name, file_type, ino)
                            })
                            .collect();
                    if !entries.is_empty() {
                        let missing: Vec<(String, Filetype, u64)> = {
                            let known: std::collections::HashSet<&str> =
                                entry_vec.iter().map(|(name, _, _)| name.as_str()).collect();
                            entries
                                .iter()
                                .filter(|(name, _)| !known.contains(name.as_str()))
                                .map(|(name, inode)| {
                                    let stat = inode.stat.read().unwrap();
                                    (name.clone(), stat.st_filetype, stat.st_ino)
                                })
                                .collect()
                        };
                        entry_vec.extend(missing);
                    }
                    // adding . and .. special folders
                    // TODO: inode
                    entry_vec.push((".".to_string(), Filetype::Directory, 0));
                    entry_vec.push(("..".to_string(), Filetype::Directory, 0));
                    entry_vec.sort_by(|a, b| a.0.cmp(&b.0));
                    let listing = std::sync::Arc::new(entry_vec);
                    *working_dir.inner.readdir.lock().unwrap() = Some(listing.clone());
                    listing
                }
            }
            Kind::Root { entries } => {
                trace!("reading root");
                let sorted_entries = {
                    let mut entry_vec: Vec<(String, InodeGuard)> = entries
                        .iter()
                        .map(|(a, b)| (a.clone(), b.clone()))
                        .collect();
                    entry_vec.sort_by(|a, b| a.0.cmp(&b.0));
                    entry_vec
                };
                std::sync::Arc::new(
                    sorted_entries
                        .into_iter()
                        .map(|(name, inode)| {
                            let stat = inode.stat.read().unwrap();
                            (
                                format!("/{}", inode.name.read().unwrap().as_ref()),
                                stat.st_filetype,
                                stat.st_ino,
                            )
                        })
                        .collect::<Vec<_>>(),
                )
            }
            Kind::File { .. }
            | Kind::Symlink { .. }
            | Kind::Buffer { .. }
            | Kind::Socket { .. }
            | Kind::PipeRx { .. }
            | Kind::PipeTx { .. }
            | Kind::DuplexPipe { .. }
            | Kind::EventNotifications { .. }
            | Kind::Epoll { .. } => return Ok(Errno::Notdir),
        }
    };

    let packed = pack_dirents(&entries, cookie, buf_len.into());
    wasi_try_mem_ok!(
        buf_arr
            .subslice(0..packed.len() as u64)
            .write_slice(&packed)
    );
    let buf_idx: M::Offset = wasi_try_ok!(packed.len().try_into().map_err(|_| Errno::Overflow));
    wasi_try_mem_ok!(bufused_ref.write(buf_idx));
    Ok(Errno::Success)
}

/// The inode number of an entry of the folder `dir`, the same number that `stat` reports for it.
///
/// For an entry that its file system gave no number: then the number of a file or a folder is a
/// hash of its path, and it is known without asking for more.
/// A libc takes an inode of 0 as unknown and calls `fstatat` for the entry, so every entry gets
/// the number that its `fstatat` would give. Other kinds (links, devices, pipes) stay 0.
fn entry_ino(dir: &Path, name: &str, file_type: Filetype) -> u64 {
    if !matches!(file_type, Filetype::RegularFile | Filetype::Directory) {
        return 0;
    }
    let path = PosixPath::from_path(dir).join(&PosixPath::new(name));
    Inode::from_path(path.as_str()).as_u64()
}

/// Packs the entries from `cookie` on into at most `buf_len` bytes, as `fd_readdir` returns them:
/// a header and the name of each entry. The entry that does not fit is cut at the end of the
/// buffer and nothing follows it.
fn pack_dirents(entries: &[(String, Filetype, u64)], cookie: u64, buf_len: u64) -> Vec<u8> {
    let header_len = std::mem::size_of::<Dirent>();
    let mut out: Vec<u8> = Vec::with_capacity(buf_len.min(16 * 1024) as usize);
    for (next_cookie, (name, file_type, ino)) in
        (cookie + 1..).zip(entries.iter().skip(cookie as usize))
    {
        let dirent = Dirent {
            d_next: next_cookie,
            d_ino: *ino,
            d_namlen: name.len() as u32,
            d_type: *file_type,
        };
        let header = dirent_to_le_bytes(&dirent);
        let room = (buf_len - out.len() as u64) as usize;
        let take = room.min(header_len);
        out.extend_from_slice(&header[..take]);
        if take != header_len {
            break;
        }
        let room = (buf_len - out.len() as u64) as usize;
        let take = room.min(name.len());
        out.extend_from_slice(&name.as_bytes()[..take]);
        if take != name.len() {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries() -> Vec<(String, Filetype, u64)> {
        vec![
            ("a".to_string(), Filetype::Directory, 7),
            ("bcd".to_string(), Filetype::RegularFile, 9),
        ]
    }

    #[test]
    fn the_inode_of_an_entry_is_the_one_that_stat_reports() {
        let want = |path: &str| Inode::from_path(path).as_u64();
        assert_eq!(
            entry_ino(Path::new("/a/dir"), "x.txt", Filetype::RegularFile),
            want("/a/dir/x.txt")
        );
        assert_eq!(
            entry_ino(Path::new("/a/dir"), "sub", Filetype::Directory),
            want("/a/dir/sub")
        );
        assert_eq!(
            entry_ino(Path::new("/"), "top", Filetype::RegularFile),
            want("/top")
        );
        assert_ne!(
            entry_ino(Path::new("/a/dir"), "x.txt", Filetype::RegularFile),
            0
        );
    }

    #[test]
    fn links_and_special_files_keep_the_inode_zero() {
        for file_type in [
            Filetype::SymbolicLink,
            Filetype::CharacterDevice,
            Filetype::BlockDevice,
            Filetype::SocketStream,
            Filetype::Unknown,
        ] {
            assert_eq!(entry_ino(Path::new("/a"), "x", file_type), 0);
        }
    }

    fn header(next: u64, ino: u64, namlen: u32, file_type: Filetype) -> Vec<u8> {
        dirent_to_le_bytes(&Dirent {
            d_next: next,
            d_ino: ino,
            d_namlen: namlen,
            d_type: file_type,
        })
    }

    #[test]
    fn packs_every_entry_when_the_buffer_is_big_enough() {
        let h = std::mem::size_of::<Dirent>();
        let out = pack_dirents(&entries(), 0, 4096);
        let mut want = header(1, 7, 1, Filetype::Directory);
        want.extend_from_slice(b"a");
        want.extend(header(2, 9, 3, Filetype::RegularFile));
        want.extend_from_slice(b"bcd");
        assert_eq!(out.len(), 2 * h + 4);
        assert_eq!(out, want);
    }

    #[test]
    fn starts_at_the_cookie() {
        let h = std::mem::size_of::<Dirent>();
        let out = pack_dirents(&entries(), 1, 4096);
        let mut want = header(2, 9, 3, Filetype::RegularFile);
        want.extend_from_slice(b"bcd");
        assert_eq!(out.len(), h + 3);
        assert_eq!(out, want);
        assert!(pack_dirents(&entries(), 2, 4096).is_empty());
        assert!(pack_dirents(&entries(), 99, 4096).is_empty());
    }

    #[test]
    fn cuts_the_header_at_the_end_of_the_buffer() {
        let full = header(1, 7, 1, Filetype::Directory);
        let out = pack_dirents(&entries(), 0, 10);
        assert_eq!(out, full[..10]);
    }

    #[test]
    fn cuts_the_name_at_the_end_of_the_buffer() {
        let h = std::mem::size_of::<Dirent>();
        let out = pack_dirents(&entries(), 1, h as u64 + 2);
        let mut want = header(2, 9, 3, Filetype::RegularFile);
        want.extend_from_slice(b"bc");
        assert_eq!(out, want);
    }

    #[test]
    fn stops_after_an_exact_fit_and_after_a_buffer_of_zero() {
        let h = std::mem::size_of::<Dirent>();
        let out = pack_dirents(&entries(), 0, h as u64 + 1);
        assert_eq!(out.len(), h + 1);
        assert!(pack_dirents(&entries(), 0, 0).is_empty());
    }
}
