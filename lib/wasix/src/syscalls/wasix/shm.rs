//! System V shared memory: `shm_get`, `shm_at`, `shm_dt` and `shm_ctl`
//! (the ABI is in docs/wasix-mmap.md). The segments live in the control
//! plane, so every process of a runtime shares the keys; an attached
//! segment is an object mapped shared into the process' memory, so a fork
//! child stays attached.

use wasmer::{ObjectSharing, ValueType};

use super::mmap::{mem_errno, reserve, unmap_range, unreserve};
use super::*;
use crate::state::mmap::{MAP_PAGE, MapKind, MapSource, Region};
use crate::state::sysv_shm::{
    Caller, IPC_RMID, IPC_SET, IPC_STAT, SHM_LOCK, SHM_RDONLY, SHM_REMAP, SHM_RND, SHM_UNLOCK,
    ShmMeta,
};
use crate::syscalls::*;

/// `IPC_64`, which musl ORs into every `shmctl` command.
const IPC_64: u32 = 0x100;
const PROT_READ: u32 = 1;
const PROT_RW: u32 = 3;

/// The `shmid_ds` of the ABI: fixed-width fields, no padding. libc copies
/// it into its own `struct shmid_ds`.
#[derive(Debug, Copy, Clone, Default, PartialEq, Eq, ValueType)]
#[repr(C)]
pub struct ShmidDs {
    pub key: i32,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub cuid: u32,
    pub cgid: u32,
    pub cpid: u32,
    pub lpid: u32,
    pub segsz: u64,
    pub atime: i64,
    pub dtime: i64,
    pub ctime: i64,
    pub nattch: u64,
}

impl ShmidDs {
    pub(crate) fn new(key: i32, size: u64, meta: &ShmMeta) -> Self {
        Self {
            key,
            mode: meta.mode | if meta.removed { 0o1000 } else { 0 },
            uid: meta.uid,
            gid: meta.gid,
            cuid: meta.cuid,
            cgid: meta.cgid,
            cpid: meta.cpid,
            lpid: meta.lpid,
            segsz: size,
            atime: meta.atime,
            dtime: meta.dtime,
            ctime: meta.ctime,
            nattch: meta.nattch,
        }
    }
}

/// Where `shm_at` maps a segment: `None` to place it, else the address
/// (rounded down to a page with `SHM_RND`).
pub(crate) fn attach_address(addr: u64, flags: u32) -> Result<Option<u64>, Errno> {
    if addr == 0 {
        return Ok(None);
    }
    if flags & SHM_RND != 0 {
        return Ok(Some(addr - addr % MAP_PAGE));
    }
    if addr % MAP_PAGE != 0 {
        return Err(Errno::Inval);
    }
    Ok(Some(addr))
}

fn caller(env: &WasiEnv) -> Caller {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    Caller {
        pid: env.pid().raw(),
        // WASIX reports uid and gid 0 everywhere.
        uid: 0,
        gid: 0,
        now,
    }
}

/// ### `shm_get()`
/// The id of the segment `key` names, or a new one: `IPC_CREAT` makes it
/// if it is missing, `IPC_EXCL` with it fails if it exists, and
/// `IPC_PRIVATE` (0) always makes one. The low 9 bits of `flags` are the
/// mode.
///
/// ## Errors
/// `Noent` (no segment and no `IPC_CREAT`), `Exist`, `Inval` (size 0, above
/// the limit, or above an existing segment's), `Nospc` (no ids left),
/// `Nomem` (the total size limit).
#[instrument(level = "trace", skip_all, fields(key, %size, flags), ret)]
pub fn shm_get<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    key: i32,
    size: M::Offset,
    flags: u32,
    ret_id: WasmPtr<i32, M>,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;
    let env = ctx.data();
    let id = match env
        .control_plane
        .sysv_shm()
        .get(key, size.into(), flags, caller(env))
    {
        Ok(id) => id,
        Err(errno) => return Ok(errno),
    };
    let view = unsafe { env.memory_view(&ctx) };
    wasi_try_mem_ok!(ret_id.write(&view, id));
    Ok(Errno::Success)
}

/// ### `shm_at()`
/// Map segment `id` shared into this process and write its address to
/// `ret_addr`. With `addr` 0 the engine places it like `mmap`; otherwise
/// at `addr` (a 64 KiB page; `SHM_RND` rounds down), which must not hold a
/// mapping unless `SHM_REMAP` is given. A fork child stays attached.
/// `SHM_RDONLY` is recorded, not enforced (like `mprotect`).
///
/// ## Errors
/// `Inval` (no such segment, an unaligned or mapped `addr`), `Nomem`.
#[instrument(level = "trace", skip_all, fields(id, %addr, flags), ret)]
pub fn shm_at<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    id: i32,
    addr: M::Offset,
    flags: u32,
    ret_addr: WasmPtr<M::Offset, M>,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;
    let fixed = match attach_address(addr.into(), flags) {
        Ok(fixed) => fixed,
        Err(errno) => return Ok(errno),
    };
    let (env, mut store) = ctx.data_and_store_mut();
    let shm = env.control_plane.sysv_shm().clone();
    // Counted from here on; dropping it on an error below detaches again.
    let attachment = match shm.attach(id, caller(env)) {
        Ok(attachment) => attachment,
        Err(errno) => return Ok(errno),
    };
    let seg = attachment.segment().clone();
    let len = seg.mapped_len();
    if fixed.is_some_and(|at| at.checked_add(len).is_none()) {
        return Ok(Errno::Inval);
    }
    let memory = unsafe { env.memory() };
    let mut table = env.state.mmaps.lock().unwrap();
    if let Some(at) = fixed
        && flags & SHM_REMAP == 0
        && table.is_mapped(at, len)
    {
        return Ok(Errno::Inval);
    }
    let start = match reserve(&memory, &mut store, &mut table, fixed, len) {
        Ok(start) => start,
        Err(Errno::Nomem) if fixed.is_some() => return Ok(Errno::Inval),
        Err(errno) => return Ok(errno),
    };
    if let Err(err) = memory.map_object(
        &mut store,
        start,
        len,
        &seg.object,
        0,
        ObjectSharing::Shared,
    ) {
        unreserve(&mut table, start, len);
        return Ok(mem_errno(err));
    }
    let prot = if flags & SHM_RDONLY != 0 {
        PROT_READ
    } else {
        PROT_RW
    };
    table.insert_attached(
        Region {
            start,
            len,
            kind: MapKind::Shared,
            prot,
            source: MapSource::Anonymous,
        },
        attachment,
    );
    drop(table);
    let Ok(out) = M::Offset::try_from(start) else {
        return Ok(Errno::Overflow);
    };
    let view = memory.view(&store);
    wasi_try_mem_ok!(ret_addr.write(&view, out));
    Ok(Errno::Success)
}

/// ### `shm_dt()`
/// Detach the segment attached at `addr` (the address `shm_at` returned):
/// whatever is mapped over the range it was attached to comes out, and the
/// range reads as zero again.
///
/// ## Errors
/// `Inval` (no attachment starts at `addr`).
#[instrument(level = "trace", skip_all, fields(%addr), ret)]
pub fn shm_dt<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    addr: M::Offset,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;
    let addr: u64 = addr.into();
    let (env, mut store) = ctx.data_and_store_mut();
    let who = caller(env);
    let memory = unsafe { env.memory() };
    let mut table = env.state.mmaps.lock().unwrap();
    let Some((len, attachment)) = table.attachment_at(addr) else {
        return Ok(Errno::Inval);
    };
    attachment.detached_by(who);
    Ok(
        match unmap_range(&memory, &mut store, &mut table, addr, len) {
            Ok(()) => Errno::Success,
            Err(errno) => errno,
        },
    )
}

/// ### `shm_ctl()`
/// `IPC_STAT` writes the segment's `shmid_ds` to `buf`; `IPC_SET` takes
/// uid, gid and the mode bits from `buf`; `IPC_RMID` drops the key now and
/// the segment with its last attachment; `SHM_LOCK` and `SHM_UNLOCK` do
/// nothing. `IPC_64` in `cmd` is ignored.
///
/// ## Errors
/// `Inval` (no such segment, an unknown command).
#[instrument(level = "trace", skip_all, fields(id, cmd), ret)]
pub fn shm_ctl<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    id: i32,
    cmd: u32,
    buf: WasmPtr<ShmidDs, M>,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;
    let env = ctx.data();
    let shm = env.control_plane.sysv_shm().clone();
    let who = caller(env);
    let view = unsafe { env.memory_view(&ctx) };
    let done = match cmd & !IPC_64 {
        IPC_STAT => match shm.stat(id) {
            Ok((seg, meta)) => {
                wasi_try_mem_ok!(buf.write(&view, ShmidDs::new(seg.key, seg.size, &meta)));
                Ok(())
            }
            Err(errno) => Err(errno),
        },
        IPC_SET => {
            let ds = wasi_try_mem_ok!(buf.read(&view));
            shm.set(id, ds.uid, ds.gid, ds.mode, who)
        }
        IPC_RMID => shm.remove(id, who),
        SHM_LOCK | SHM_UNLOCK => shm.segment(id).map(|_| ()).ok_or(Errno::Inval),
        _ => Err(Errno::Inval),
    };
    Ok(match done {
        Ok(()) => Errno::Success,
        Err(errno) => errno,
    })
}

#[cfg(test)]
#[path = "shm_test.rs"]
mod tests;
