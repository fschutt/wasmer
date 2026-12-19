//! `mmap`, `munmap`, `mprotect`, `msync` and `madvise` done by the engine
//! (DESIGN-v2 section 3; the ABI is in docs/wasix-mmap.md).
//!
//! Anonymous mappings only, for now: `MAP_SHARED` maps a new host object
//! over the range, so a fork child maps the same object and both see each
//! other's writes; `MAP_PRIVATE` is the process' own zero pages. File
//! mappings answer `Nodev`; they come with the inode registry.

use super::*;
use crate::state::mmap::{MAP_PAGE, MapKind, MmapTable, Region};
use crate::syscalls::*;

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
}

/// Check the arguments of `mmap` (anonymous mappings).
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
    if flags & MAP_ANONYMOUS == 0 {
        // File mappings come with the inode registry (v2 PR 4).
        return Err(Errno::Nodev);
    }
    let len = round_up(len).ok_or(Errno::Nomem)?;
    let noreplace = flags & MAP_FIXED_NOREPLACE != 0;
    let fixed = if flags & (MAP_FIXED | MAP_FIXED_NOREPLACE) != 0 {
        if addr % MAP_PAGE != 0 {
            return Err(Errno::Inval);
        }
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
    })
}

/// Check an address range of `munmap`, `mprotect`, `msync` or `madvise`:
/// `addr` page-aligned, `len` rounded up to whole pages.
pub(crate) fn check_range(addr: u64, len: u64) -> Result<u64, Errno> {
    if addr % MAP_PAGE != 0 {
        return Err(Errno::Inval);
    }
    round_up(len).ok_or(Errno::Nomem)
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
    });
    table.remove(start, len);
}

/// Unmap what is mapped over `start..start + len`: shared objects come
/// out, private pages become zero, and the table forgets the range.
pub(super) fn unmap_range(
    memory: &Memory,
    store: &mut impl AsStoreMut,
    table: &mut MmapTable,
    start: u64,
    len: u64,
) -> Result<(), Errno> {
    for piece in table.overlapping(start, len) {
        match piece.kind {
            MapKind::Shared => memory.unmap_object(&mut *store, piece.start, piece.len),
            MapKind::Private => memory.discard(&mut *store, piece.start, piece.len),
        }
        .map_err(mem_errno)?;
    }
    table.remove(start, len);
    Ok(())
}

/// ### `mmap()`
/// Map `len` bytes (rounded up to 64 KiB pages) of anonymous memory.
///
/// * `MAP_SHARED`: a new host object; a fork child maps the same object.
/// * `MAP_PRIVATE`: zero pages of this process.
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
/// `Inval` (bad flags, length or alignment), `Nodev` (a file mapping),
/// `Nomem` (no room: the memory cannot grow, or the range is beyond it),
/// `Exist` (`MAP_FIXED_NOREPLACE` over a mapping), `Notsup` (the host
/// cannot map objects).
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
    let _ = (fd, offset);
    let req = match check_map(addr.into(), len.into(), prot, flags) {
        Ok(req) => req,
        Err(errno) => return Ok(errno),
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
    if req.kind == MapKind::Shared
        && let Err(err) = memory.map_new_shared(&mut store, start, req.len)
    {
        // Give the range back: placed or grown, it is free again.
        unreserve(&mut table, start, req.len);
        return Ok(mem_errno(err));
    }
    table.insert(Region {
        start,
        len: req.len,
        kind: req.kind,
        prot: req.prot,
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
        Ok(0) => return Ok(Errno::Inval),
        Ok(len) => len,
        Err(errno) => return Ok(errno),
    };
    let (env, mut store) = ctx.data_and_store_mut();
    let memory = unsafe { env.memory() };
    let mut table = env.state.mmaps.lock().unwrap();
    Ok(match unmap_range(&memory, &mut store, &mut table, addr, len) {
        Ok(()) => Errno::Success,
        Err(errno) => errno,
    })
}

/// ### `mprotect()`
/// Record `prot` for the mappings over `addr..addr + len`. Protection is
/// not enforced yet: the pages stay readable and writable.
///
/// ## Errors
/// `Inval` (`addr` not page-aligned, unknown `prot` bits).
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
    ctx.data()
        .state
        .mmaps
        .lock()
        .unwrap()
        .protect(addr, len, prot);
    Ok(Errno::Success)
}

/// ### `msync()`
/// Anonymous mappings have nothing to write back: checks the arguments.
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
    if let Err(errno) = check_range(addr.into(), len.into()) {
        return Ok(errno);
    }
    if flags & !(MS_ASYNC | MS_SYNC | MS_INVALIDATE) != 0
        || flags & (MS_ASYNC | MS_SYNC) == MS_ASYNC | MS_SYNC
    {
        return Ok(Errno::Inval);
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
/// allocator's) and gives them back to the host; shared objects keep their
/// bytes, as on Linux. `MADV_FREE` and the other known advice are hints.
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
