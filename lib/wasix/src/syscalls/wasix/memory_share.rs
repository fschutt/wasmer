use super::*;
use crate::syscalls::*;

/// ### `memory_share()`
/// Back the linear memory bytes `addr..addr + len` with a host shared
/// object, keeping their contents. libc calls this for an
/// `mmap(MAP_SHARED)` once it has placed the mapping (and, for a file,
/// read its contents in). `proc_fork` does not copy such a range: the
/// child maps the same object at the same address, so the parent and the
/// child see each other's writes. `futex_wait` and `futex_wake` on a word
/// in the range reach the waiters of every process that maps it.
///
/// ## Parameters
///
/// * `addr` - start of the range, a multiple of the host page size (any
///   wasm page boundary is one)
/// * `len` - length of the range, a multiple of the host page size
///
/// ## Errors
///
/// * `Inval` - the range is empty, unaligned, beyond the memory, or
///   overlaps a shared range
/// * `Notsup` - the host cannot share pages (not Unix, or not the sys
///   backend); the mapping stays private, as before this call existed
/// * `Nomem` - the host refused the shared object or the mapping
#[instrument(level = "trace", skip_all, fields(%addr, %len), ret)]
pub fn memory_share<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    addr: M::Offset,
    len: M::Offset,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;
    let (env, mut store) = ctx.data_and_store_mut();
    let memory = unsafe { env.memory() };
    Ok(
        match memory.share_range(&mut store, addr.into(), len.into()) {
            Ok(()) => Errno::Success,
            Err(err) => memory_error_to_errno(err),
        },
    )
}

/// ### `memory_unshare()`
/// Undo `memory_share` for the bytes `addr..addr + len` (libc's
/// `munmap` of a shared mapping): where they are shared they become
/// private zero pages of this process; other processes keep the object.
/// Bytes that are not shared are left alone.
///
/// ## Errors
///
/// * `Inval` - the range is empty, unaligned or beyond the memory
/// * `Notsup` - the host cannot share pages
/// * `Nomem` - the host refused the new mapping
#[instrument(level = "trace", skip_all, fields(%addr, %len), ret)]
pub fn memory_unshare<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    addr: M::Offset,
    len: M::Offset,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;
    let (env, mut store) = ctx.data_and_store_mut();
    let memory = unsafe { env.memory() };
    Ok(
        match memory.unshare_range(&mut store, addr.into(), len.into()) {
            Ok(()) => Errno::Success,
            Err(err) => memory_error_to_errno(err),
        },
    )
}

pub(crate) fn memory_error_to_errno(err: MemoryError) -> Errno {
    match err {
        MemoryError::InvalidMemory { .. } => Errno::Inval,
        MemoryError::UnsupportedOperation { .. } => Errno::Notsup,
        _ => Errno::Nomem,
    }
}

#[cfg(test)]
#[path = "memory_share_test.rs"]
mod tests;
