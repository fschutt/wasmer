//! `mmap`, `munmap`, `mprotect`, `msync` and `madvise` done by the engine
//! (DESIGN-v2 section 3; the ABI is in docs/wasix-mmap.md).
//!
//! `MAP_SHARED` maps an object of the host over the range: a new one, or the
//! bytes of a file. A fork child maps the same object, and so does every
//! program of the run that maps the same file; each sees the others' writes.
//! `MAP_PRIVATE` is the process' own.

use super::*;
use crate::state::mmap::{MAP_PAGE, MapKind, MapSource, MmapTable, Region};
use crate::syscalls::*;
use wasmer::ObjectSharing;

/// `PROT_*`, `MAP_*`, `MS_*` and `MADV_*` values of the ABI (those of
/// wasix-libc, which are Linux's generic ones).
pub(crate) mod abi {
    pub const PROT_READ: u32 = 1;
    pub const PROT_WRITE: u32 = 2;
    pub const PROT_EXEC: u32 = 4;
    pub const MAP_SHARED: u32 = 0x01;
    pub const MAP_PRIVATE: u32 = 0x02;
    pub const MAP_SHARED_VALIDATE: u32 = 0x03;
    pub const MAP_TYPE: u32 = 0x0f;
    pub const MAP_FIXED: u32 = 0x10;
    pub const MAP_ANONYMOUS: u32 = 0x20;
    pub const MAP_NORESERVE: u32 = 0x4000;
    pub const MAP_POPULATE: u32 = 0x8000;
    pub const MAP_FIXED_NOREPLACE: u32 = 0x10_0000;
    /// Flags that are accepted and change nothing here.
    pub const MAP_HINTS: u32 = MAP_NORESERVE | MAP_POPULATE;
    pub const MS_ASYNC: u32 = 1;
    pub const MS_INVALIDATE: u32 = 2;
    pub const MS_SYNC: u32 = 4;
    pub const MADV_NORMAL: u32 = 0;
    pub const MADV_RANDOM: u32 = 1;
    pub const MADV_SEQUENTIAL: u32 = 2;
    pub const MADV_WILLNEED: u32 = 3;
    pub const MADV_DONTNEED: u32 = 4;
    pub const MADV_FREE: u32 = 8;
    pub const MADV_DONTFORK: u32 = 10;
    pub const MADV_DOFORK: u32 = 11;
    pub const MADV_HUGEPAGE: u32 = 14;
    pub const MADV_NOHUGEPAGE: u32 = 15;
}
use abi::*;

/// A checked mapping request (pure, so it can be tested without a store).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MapRequest {
    pub kind: MapKind,
    /// `Some(addr)` for `MAP_FIXED` and `MAP_FIXED_NOREPLACE`.
    pub fixed: Option<u64>,
    pub noreplace: bool,
    /// The length rounded up to whole `MAP_PAGE`s.
    pub len: u64,
    pub prot: u32,
    /// A file mapping (no `MAP_ANONYMOUS`): `fd` and `offset` count.
    pub file: bool,
}

/// Check the arguments of `mmap`.
pub(crate) fn check_map(addr: u64, len: u64, prot: u32, flags: u32) -> Result<MapRequest, Errno> {
    if len == 0 || prot & !(PROT_READ | PROT_WRITE | PROT_EXEC) != 0 {
        return Err(Errno::Inval);
    }
    let known = MAP_TYPE | MAP_FIXED | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE | MAP_HINTS;
    let kind = match flags & MAP_TYPE {
        MAP_SHARED | MAP_SHARED_VALIDATE => MapKind::Shared,
        MAP_PRIVATE => MapKind::Private,
        _ => return Err(Errno::Inval),
    };
    if flags & MAP_TYPE == MAP_SHARED_VALIDATE && flags & !known != 0 {
        return Err(Errno::Notsup);
    }
    let file = flags & MAP_ANONYMOUS == 0;
    let len = round_up(len).ok_or(Errno::Nomem)?;
    let noreplace = flags & MAP_FIXED_NOREPLACE != 0;
    let fixed = if flags & (MAP_FIXED | MAP_FIXED_NOREPLACE) != 0 {
        if addr % MAP_PAGE != 0 {
            return Err(Errno::Inval);
        }
        addr.checked_add(len).ok_or(Errno::Nomem)?;
        Some(addr)
    } else {
        None
    };
    Ok(MapRequest {
        kind,
        fixed,
        noreplace,
        len,
        prot,
        file,
    })
}

/// How a file is mapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FilePlan {
    /// The host file itself (shared or private, as asked).
    Host,
    /// A copy of the bytes, taken now: files that live only in the engine.
    Snapshot,
}

/// Decide how to map a file: `readable` and `writable` are the rights of
/// the descriptor, `host` whether the engine can map the file itself.
pub(crate) fn plan_file_map(
    kind: MapKind,
    prot: u32,
    offset: u64,
    readable: bool,
    writable: bool,
    host: bool,
) -> Result<FilePlan, Errno> {
    if offset % MAP_PAGE != 0 {
        return Err(Errno::Inval);
    }
    if !readable {
        return Err(Errno::Access);
    }
    let shared_write = kind == MapKind::Shared && prot & PROT_WRITE != 0;
    if shared_write && !writable {
        return Err(Errno::Access);
    }
    if host {
        Ok(FilePlan::Host)
    } else if shared_write {
        // Writes would have to reach a file the host does not hold.
        Err(Errno::Nodev)
    } else {
        Ok(FilePlan::Snapshot)
    }
}

/// `mprotect` may not make a shared snapshot writable: its file would not
/// see the writes.
pub(crate) fn check_protect(regions: &[Region], prot: u32) -> Result<(), Errno> {
    if prot & PROT_WRITE != 0
        && regions
            .iter()
            .any(|r| r.kind == MapKind::Shared && r.source == MapSource::Snapshot)
    {
        return Err(Errno::Access);
    }
    Ok(())
}

/// The object a file mapping maps, and where its bytes come from: the bytes
/// of the file itself, or a snapshot of up to `len` bytes from `offset` on.
fn file_object(
    env: &WasiEnv,
    fd: WasiFd,
    req: &MapRequest,
    offset: u64,
) -> WasiResult<(wasmer::MemoryObject, MapSource)> {
    let entry = match env.state.fs.get_fd(fd) {
        Ok(entry) => entry,
        Err(_) => return Ok(Err(Errno::Badf)),
    };
    let handle = match &*entry.inode.read() {
        Kind::File {
            handle: Some(handle),
            ..
        } => handle.clone(),
        _ => return Ok(Err(Errno::Nodev)),
    };
    let rights = entry.inner.rights;
    let readable = rights.contains(Rights::FD_READ);
    let writable = rights.contains(Rights::FD_WRITE);
    let host = match host_object(env, &handle, writable) {
        Ok(host) => host,
        Err(errno) => return Ok(Err(errno)),
    };
    match plan_file_map(
        req.kind,
        req.prot,
        offset,
        readable,
        writable && host.as_ref().is_none_or(|(_, writable)| *writable),
        host.is_some(),
    ) {
        Ok(FilePlan::Host) => {
            if let Some((object, _)) = host {
                return Ok(Ok((object, MapSource::File)));
            }
        }
        Ok(FilePlan::Snapshot) => {}
        Err(errno) => return Ok(Err(errno)),
    }
    // A snapshot: the bytes that the mapping covers and the file has; the
    // rest of the object is sparse and reads as zero.
    let object = match wasmer::MemoryObject::new(req.len) {
        Ok(object) => object,
        Err(err) => return Ok(Err(mem_errno(err))),
    };
    let (target, len) = (object.clone(), req.len);
    let copied = __asyncify_light(env, None, async move {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        const CHUNK: u64 = 1 << 20;
        let mut file = handle.write().map_err(|_| Errno::Io)?;
        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(map_io_err)?;
        let mut chunk = vec![0u8; CHUNK.min(len) as usize];
        let mut at = 0;
        while at < len {
            let want = CHUNK.min(len - at) as usize;
            let got = file.read(&mut chunk[..want]).await.map_err(map_io_err)?;
            if got == 0 {
                break;
            }
            target.write_at(at, &chunk[..got]).map_err(mem_errno)?;
            at += got as u64;
        }
        Ok(())
    })?;
    Ok(copied.map(|()| (object, MapSource::Snapshot)))
}

/// How much of a private mapping of `len` bytes maps the file: the host
/// pages that hold bytes of it. The rest are zero pages: the end of the last
/// page of the guest reads as zero, also where the host's pages are smaller.
fn private_file_len(size: u64, offset: u64, len: u64) -> u64 {
    let page = host_page();
    size.saturating_sub(offset)
        .div_ceil(page)
        .saturating_mul(page)
        .min(len)
}

fn host_page() -> u64 {
    #[cfg(unix)]
    // SAFETY: `sysconf` only reads.
    if let Ok(page @ 1..) = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }) {
        return page;
    }
    MAP_PAGE
}

/// The bytes of an open file as an object of the host, and whether this
/// descriptor may change them; `None` when the host cannot hold them.
#[cfg(unix)]
fn host_object(
    env: &WasiEnv,
    handle: &std::sync::RwLock<Box<dyn VirtualFile + Send + Sync + 'static>>,
    writable: bool,
) -> Result<Option<(wasmer::MemoryObject, bool)>, Errno> {
    // A memory with a file mapping cannot be snapshotted safely (its pages
    // can fault), so journaling engines map copies only.
    #[cfg(feature = "journal")]
    if env.should_journal() {
        return Ok(None);
    }
    // Without the guarded copy a fault could reach the host: copy instead.
    if !wasmer::MemoryObject::files_mappable() {
        return Ok(None);
    }
    let file = handle.write().map_err(|_| Errno::Io)?.host_file();
    let file = match file {
        Ok(Some(file)) => file,
        Ok(None) => return Ok(None),
        Err(err) => return Err(fs_error_into_wasi_err(err)),
    };
    let writable = writable && file.writable;
    let object = wasmer::MemoryObject::from_fd(file.fd, writable).map_err(mem_errno)?;
    object.set_may_shrink(file.may_shrink);
    // Programs that opened the file apart have an object each: they wake
    // each other through one table for the file.
    let id = object.identity().map_err(map_io_err)?;
    object.attach(env.control_plane.file_futexes().table(id));
    Ok(Some((object, writable)))
}

#[cfg(not(unix))]
fn host_object(
    _env: &WasiEnv,
    _handle: &std::sync::RwLock<Box<dyn VirtualFile + Send + Sync + 'static>>,
    _writable: bool,
) -> Result<Option<(wasmer::MemoryObject, bool)>, Errno> {
    Ok(None)
}

/// Check an address range of `munmap`, `mprotect`, `msync` or `madvise`:
/// `addr` page-aligned, `len` rounded up to whole pages, and the end of the
/// range an address too (the calls of 64-bit memories take any number).
pub(crate) fn check_range(addr: u64, len: u64) -> Result<u64, Errno> {
    if addr % MAP_PAGE != 0 {
        return Err(Errno::Inval);
    }
    let len = round_up(len).ok_or(Errno::Nomem)?;
    addr.checked_add(len).ok_or(Errno::Nomem)?;
    Ok(len)
}

fn round_up(len: u64) -> Option<u64> {
    len.checked_add(MAP_PAGE - 1)
        .map(|l| l / MAP_PAGE * MAP_PAGE)
}

pub(super) fn mem_errno(err: MemoryError) -> Errno {
    match err {
        MemoryError::InvalidMemory { .. } => Errno::Inval,
        MemoryError::UnsupportedOperation { .. } => Errno::Notsup,
        _ => Errno::Nomem,
    }
}

/// Find the range for a new mapping of `len` bytes: `fixed` replaces what
/// is mapped there (objects come out, bytes are zero), otherwise a range an
/// earlier mapping left free, else the end of the memory grown for it.
pub(super) fn reserve(
    memory: &Memory,
    store: &mut impl AsStoreMut,
    table: &mut MmapTable,
    fixed: Option<u64>,
    len: u64,
) -> Result<u64, Errno> {
    match fixed {
        Some(at) => {
            let size = memory.view(&*store).data_size();
            if at.checked_add(len).is_none_or(|end| end > size) {
                return Err(Errno::Nomem);
            }
            memory
                .unmap_object(&mut *store, at, len)
                .and_then(|()| memory.discard(&mut *store, at, len))
                .map_err(mem_errno)?;
            table.remove(at, len);
            Ok(at)
        }
        None => match table.place(len) {
            Some(at) => Ok(at),
            None => {
                let pages = u32::try_from(len / MAP_PAGE).map_err(|_| Errno::Nomem)?;
                let prev = memory.grow(&mut *store, pages).map_err(|_| Errno::Nomem)?;
                let at = prev.bytes().0 as u64;
                table.grew(at, len);
                Ok(at)
            }
        },
    }
}

/// Give back a range [`reserve`] returned when the mapping failed after it.
pub(super) fn unreserve(table: &mut MmapTable, start: u64, len: u64) {
    table.insert(Region {
        start,
        len,
        kind: MapKind::Private,
        prot: 0,
        source: MapSource::Anonymous,
    });
    table.remove(start, len);
}

/// Unmap what is mapped over `start..start + len`: objects and files come
/// out, private pages become zero, and the table forgets the range.
pub(super) fn unmap_range(
    memory: &Memory,
    store: &mut impl AsStoreMut,
    table: &mut MmapTable,
    start: u64,
    len: u64,
) -> Result<(), Errno> {
    for piece in table.overlapping(start, len) {
        // A private mapping can hold a file too, and zero pages beside it.
        memory
            .unmap_object(&mut *store, piece.start, piece.len)
            .and_then(|()| match piece.kind {
                MapKind::Shared => Ok(()),
                MapKind::Private => memory.discard(&mut *store, piece.start, piece.len),
            })
            .map_err(mem_errno)?;
    }
    table.remove(start, len);
    Ok(())
}

/// ### `mmap()`
/// Map `len` bytes (rounded up to 64 KiB pages) of anonymous memory or of
/// the file `fd` from `offset` (a multiple of 64 KiB) on.
///
/// * `MAP_SHARED` anonymous: a new host object; a fork child maps the
///   same object.
/// * `MAP_PRIVATE` anonymous: zero pages of this process.
/// * A host file is mapped itself: shared, writes reach the file and a
///   fork child maps the same file; private, a fork child gets a copy.
///   Where the file shrinks later, wasm code that touches the pages past
///   its end traps, and syscalls that read or write them fail with
///   `Fault`.
/// * A file that lives only in the engine is copied now (a snapshot):
///   private, or shared without `PROT_WRITE` (and `mprotect` cannot add
///   it later). Shared and writable gives `Nodev`.
/// * Without `MAP_FIXED` the engine places the mapping: first in a range
///   an earlier mapping left free, else at the end of a memory grown for
///   it. `addr` is then only a hint and ignored.
/// * `MAP_FIXED` replaces what is mapped at `addr..addr + len`, which must
///   lie inside the memory; `MAP_FIXED_NOREPLACE` fails with `Exist`
///   where a mapping is.
/// * `prot` is recorded, not enforced: every mapped page is readable and
///   writable.
///
/// ## Errors
/// `Inval` (bad flags, length or alignment, an unaligned `offset`),
/// `Badf` (no such `fd`), `Nodev` (`fd` is not a file, or a shared
/// writable mapping of a file the host does not hold), `Access` (`fd` not
/// readable, or not writable for a shared writable mapping), `Nomem` (no
/// room: the memory cannot grow, or the range is beyond it), `Exist`
/// (`MAP_FIXED_NOREPLACE` over a mapping), `Notsup` (the host cannot map
/// objects).
#[allow(clippy::too_many_arguments)]
#[instrument(level = "trace", skip_all, fields(%addr, %len, prot, flags), ret)]
pub fn mmap<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    addr: M::Offset,
    len: M::Offset,
    prot: u32,
    flags: u32,
    fd: WasiFd,
    offset: Filesize,
    ret_addr: WasmPtr<M::Offset, M>,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;
    let req = match check_map(addr.into(), len.into(), prot, flags) {
        Ok(req) => req,
        Err(errno) => return Ok(errno),
    };
    {
        // Before anything is made for it: no memory holds more than its maximum.
        let (env, store) = ctx.data_and_store_mut();
        let most = unsafe { env.memory() }.ty(&store).maximum;
        if req.len > most.unwrap_or(Pages::max_value()).bytes().0 as u64 {
            return Ok(Errno::Nomem);
        }
    }
    let file = if req.file {
        match file_object(ctx.data(), fd, &req, offset)? {
            Ok(file) => Some(file),
            Err(errno) => return Ok(errno),
        }
    } else {
        None
    };
    let (env, mut store) = ctx.data_and_store_mut();
    let memory = unsafe { env.memory() };
    let mut table = env.state.mmaps.lock().unwrap();
    if req.noreplace
        && let Some(at) = req.fixed
        && table.is_mapped(at, req.len)
    {
        return Ok(Errno::Exist);
    }
    let start = match reserve(&memory, &mut store, &mut table, req.fixed, req.len) {
        Ok(start) => start,
        Err(errno) => return Ok(errno),
    };
    let mapped = match (&file, req.kind) {
        (Some((object, _)), MapKind::Shared) => memory.map_object(
            &mut store,
            start,
            req.len,
            object,
            offset,
            ObjectSharing::Shared,
        ),
        (Some((object, _)), MapKind::Private) => {
            match private_file_len(object.len(), offset, req.len) {
                0 => Ok(()),
                len => memory.map_object(
                    &mut store,
                    start,
                    len,
                    object,
                    offset,
                    ObjectSharing::Private,
                ),
            }
        }
        (None, MapKind::Shared) => memory.map_new_shared(&mut store, start, req.len),
        (None, MapKind::Private) => Ok(()),
    };
    if let Err(err) = mapped {
        // Give the range back: placed or grown, it is free again.
        unreserve(&mut table, start, req.len);
        return Ok(mem_errno(err));
    }
    table.insert(Region {
        start,
        len: req.len,
        kind: req.kind,
        prot: req.prot,
        source: file.map_or(MapSource::Anonymous, |(_, source)| source),
    });
    drop(table);
    let Ok(out) = M::Offset::try_from(start) else {
        return Ok(Errno::Overflow);
    };
    let view = memory.view(&store);
    wasi_try_mem_ok!(ret_addr.write(&view, out));
    Ok(Errno::Success)
}

/// ### `munmap()`
/// Remove the mappings over `addr..addr + len` (rounded up to 64 KiB
/// pages): shared objects come out, private pages become zero and go back
/// to the host. Parts of the range without a mapping are left alone.
///
/// ## Errors
/// `Inval` (`addr` not page-aligned, `len` zero), `Notsup`.
#[instrument(level = "trace", skip_all, fields(%addr, %len), ret)]
pub fn munmap<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    addr: M::Offset,
    len: M::Offset,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;
    let addr: u64 = addr.into();
    let len = match check_range(addr, len.into()) {
        Ok(0) | Err(_) => return Ok(Errno::Inval),
        Ok(len) => len,
    };
    let (env, mut store) = ctx.data_and_store_mut();
    let memory = unsafe { env.memory() };
    let mut table = env.state.mmaps.lock().unwrap();
    Ok(
        match unmap_range(&memory, &mut store, &mut table, addr, len) {
            Ok(()) => Errno::Success,
            Err(errno) => errno,
        },
    )
}

/// ### `mprotect()`
/// Record `prot` for the mappings over `addr..addr + len`. Protection is
/// not enforced yet: the pages stay readable and writable.
///
/// ## Errors
/// `Inval` (`addr` not page-aligned, unknown `prot` bits), `Access`
/// (`PROT_WRITE` over a shared snapshot of a file).
#[instrument(level = "trace", skip_all, fields(%addr, %len, prot), ret)]
pub fn mprotect<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    addr: M::Offset,
    len: M::Offset,
    prot: u32,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;
    let addr: u64 = addr.into();
    let len = match check_range(addr, len.into()) {
        Ok(len) => len,
        Err(errno) => return Ok(errno),
    };
    if prot & !(PROT_READ | PROT_WRITE | PROT_EXEC) != 0 {
        return Ok(Errno::Inval);
    }
    let mut table = ctx.data().state.mmaps.lock().unwrap();
    if let Err(errno) = check_protect(&table.overlapping(addr, len), prot) {
        return Ok(errno);
    }
    table.protect(addr, len, prot);
    Ok(Errno::Success)
}

/// ### `msync()`
/// Write shared host file mappings in the range back to their files
/// (`MS_SYNC` waits for it). Other mappings have nothing to write back.
///
/// ## Errors
/// `Inval` (`addr` not page-aligned, unknown flags, `MS_ASYNC` with
/// `MS_SYNC`).
#[instrument(level = "trace", skip_all, fields(%addr, %len, flags), ret)]
pub fn msync<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    addr: M::Offset,
    len: M::Offset,
    flags: u32,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;
    let addr: u64 = addr.into();
    let len = match check_range(addr, len.into()) {
        Ok(len) => len,
        Err(errno) => return Ok(errno),
    };
    if flags & !(MS_ASYNC | MS_SYNC | MS_INVALIDATE) != 0
        || flags & (MS_ASYNC | MS_SYNC) == MS_ASYNC | MS_SYNC
    {
        return Ok(Errno::Inval);
    }
    // Shared host file mappings write back: the pages are the file's own.
    #[cfg(unix)]
    {
        let (env, store) = ctx.data_and_store_mut();
        let files: Vec<Region> = env
            .state
            .mmaps
            .lock()
            .unwrap()
            .overlapping(addr, len)
            .into_iter()
            .filter(|r| r.kind == MapKind::Shared && r.source == MapSource::File)
            .collect();
        if !files.is_empty() {
            let memory = unsafe { env.memory() };
            let view = memory.view(&store);
            let base = view.data_ptr();
            let size = view.data_size();
            let how = if flags & MS_SYNC != 0 {
                libc::MS_SYNC
            } else {
                libc::MS_ASYNC
            };
            for r in files {
                if r.end() > size {
                    return Ok(Errno::Nomem);
                }
                // SAFETY: the range lies inside the memory and maps the file.
                let done = unsafe {
                    libc::msync(
                        base.add(r.start as usize) as *mut libc::c_void,
                        r.len as usize,
                        how,
                    )
                };
                if done != 0 {
                    return Ok(Errno::Io);
                }
            }
        }
    }
    Ok(Errno::Success)
}

/// What `madvise` does with one advice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Advice {
    /// Zero the private pages and give them back (`MADV_DONTNEED`).
    Discard,
    /// A hint: nothing to do.
    Hint,
}

pub(crate) fn check_advice(advice: u32) -> Result<Advice, Errno> {
    match advice {
        MADV_DONTNEED => Ok(Advice::Discard),
        MADV_NORMAL | MADV_RANDOM | MADV_SEQUENTIAL | MADV_WILLNEED | MADV_FREE | MADV_DONTFORK
        | MADV_DOFORK | MADV_HUGEPAGE | MADV_NOHUGEPAGE => Ok(Advice::Hint),
        _ => Err(Errno::Inval),
    }
}

/// ### `madvise()`
/// `MADV_DONTNEED` zeroes the private pages of the range (mapped or the
/// allocator's) and gives them back to the host; a private mapping of a file
/// shows the file again and shared objects keep their bytes, as on Linux.
/// `MADV_FREE` and the other known advice are hints.
///
/// ## Errors
/// `Inval` (`addr` not page-aligned, unknown advice), `Nomem` (the range
/// is beyond the memory).
#[instrument(level = "trace", skip_all, fields(%addr, %len, advice), ret)]
pub fn madvise<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    addr: M::Offset,
    len: M::Offset,
    advice: u32,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;
    let addr: u64 = addr.into();
    let len = match check_range(addr, len.into()) {
        Ok(len) => len,
        Err(errno) => return Ok(errno),
    };
    let advice = match check_advice(advice) {
        Ok(advice) => advice,
        Err(errno) => return Ok(errno),
    };
    let (env, mut store) = ctx.data_and_store_mut();
    let memory = unsafe { env.memory() };
    let size = memory.view(&store).data_size();
    if addr.checked_add(len).is_none_or(|end| end > size) {
        return Ok(Errno::Nomem);
    }
    if advice == Advice::Discard
        && let Err(err) = memory.discard(&mut store, addr, len)
    {
        return Ok(mem_errno(err));
    }
    Ok(Errno::Success)
}

#[cfg(test)]
#[path = "mmap_test.rs"]
mod tests;
