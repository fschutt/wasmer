//! System V shared memory (`shmget`, `shmat`, `shmdt`, `shmctl`).
//!
//! One table per control plane: every process of a runtime sees the same
//! keys, like the processes of one machine. A segment is a host memory
//! object; attaching maps it shared into the process' memory. Attachments
//! are counted by [`ShmAttachment`] values that the process' mapping table
//! holds: cloning the table (a fork) attaches again, dropping an entry
//! (`shmdt`, `munmap`, exec, exit) detaches.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, Weak};

use wasmer::MemoryObject;
use wasmer_wasix_types::wasi::Errno;

use super::mmap::MAP_PAGE;

/// `shmget(IPC_PRIVATE, ...)`: a new segment no key names.
pub(crate) const IPC_PRIVATE: i32 = 0;
pub(crate) const IPC_CREAT: u32 = 0o1000;
pub(crate) const IPC_EXCL: u32 = 0o2000;
pub(crate) const IPC_RMID: u32 = 0;
pub(crate) const IPC_SET: u32 = 1;
pub(crate) const IPC_STAT: u32 = 2;
pub(crate) const SHM_LOCK: u32 = 11;
pub(crate) const SHM_UNLOCK: u32 = 12;
pub(crate) const SHM_RDONLY: u32 = 0o10000;
pub(crate) const SHM_RND: u32 = 0o20000;
pub(crate) const SHM_REMAP: u32 = 0o40000;

/// Segment ids: the slot in the low bits, a per-slot sequence above it, so
/// a removed id is not handed out again soon (as in Linux).
const SLOT_BITS: u32 = 12;

/// The limits of one table. Past them a call fails with an errno.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ShmLimits {
    /// Segments at once (`SHMMNI`); each holds a host descriptor.
    pub max_segments: usize,
    /// Bytes per segment (`SHMMAX`).
    pub max_segment_bytes: u64,
    /// Bytes of all segments together (`SHMALL`, in bytes here).
    pub max_total_bytes: u64,
}

impl Default for ShmLimits {
    fn default() -> Self {
        Self {
            max_segments: 1 << SLOT_BITS,
            max_segment_bytes: half_of_memory(),
            max_total_bytes: half_of_memory(),
        }
    }
}

/// Half of the machine's memory, as much as a tmpfs of Linux takes at most:
/// segments stay after the program that made them, until `IPC_RMID` or the
/// end of the run. (4 GiB where the host does not say how much it has.)
fn half_of_memory() -> u64 {
    #[cfg(unix)]
    {
        // SAFETY: `sysconf` only reads.
        let (pages, page) =
            unsafe { (libc::sysconf(libc::_SC_PHYS_PAGES), libc::sysconf(libc::_SC_PAGESIZE)) };
        if pages > 0 && page > 0 {
            return (pages as u64).saturating_mul(page as u64) / 2;
        }
    }
    4 << 30
}

/// What `IPC_STAT` reports and `IPC_SET` changes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ShmMeta {
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub cuid: u32,
    pub cgid: u32,
    pub cpid: u32,
    pub lpid: u32,
    pub atime: i64,
    pub dtime: i64,
    pub ctime: i64,
    pub nattch: u64,
    /// `IPC_RMID` was called: the key is gone, the segment goes with its
    /// last attachment.
    pub removed: bool,
}

/// One segment.
pub(crate) struct ShmSeg {
    pub id: i32,
    pub key: i32,
    /// The size `shmget` asked for; the object is rounded up to pages.
    pub size: u64,
    pub object: MemoryObject,
    meta: Mutex<ShmMeta>,
}

impl ShmSeg {
    pub fn meta(&self) -> ShmMeta {
        *self.meta.lock().unwrap()
    }

    /// The bytes of the object, a whole number of mapping pages.
    pub fn mapped_len(&self) -> u64 {
        self.object.len()
    }
}

impl fmt::Debug for ShmSeg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShmSeg")
            .field("id", &self.id)
            .field("key", &self.key)
            .field("size", &self.size)
            .field("meta", &self.meta())
            .finish()
    }
}

#[derive(Debug, Default)]
struct Slot {
    seq: u32,
    seg: Option<Arc<ShmSeg>>,
}

#[derive(Debug, Default)]
struct Table {
    keys: HashMap<i32, i32>,
    slots: Vec<Slot>,
    /// Bytes of all segments in the table (rounded to pages).
    total: u64,
}

impl Table {
    fn seg(&self, id: i32) -> Option<&Arc<ShmSeg>> {
        let id = u32::try_from(id).ok()?;
        let slot = self.slots.get((id & ((1 << SLOT_BITS) - 1)) as usize)?;
        slot.seg.as_ref().filter(|s| s.id as u32 == id)
    }

    /// Take a segment out of the table (its last attachment went after
    /// `IPC_RMID`, or `IPC_RMID` found none).
    fn free(&mut self, id: i32) {
        let Some(seg) = self.seg(id).cloned() else {
            return;
        };
        self.slots[(id as u32 & ((1 << SLOT_BITS) - 1)) as usize].seg = None;
        self.total -= seg.mapped_len();
        if self.keys.get(&seg.key) == Some(&id) {
            self.keys.remove(&seg.key);
        }
    }
}

/// The System V shared memory of one control plane.
#[derive(Debug, Default)]
pub(crate) struct SysvShm {
    limits: ShmLimits,
    table: Mutex<Table>,
}

/// Who calls, and when (seconds since the epoch).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Caller {
    pub pid: u32,
    pub uid: u32,
    pub gid: u32,
    pub now: i64,
}

impl SysvShm {
    pub fn new(limits: ShmLimits) -> Arc<Self> {
        Arc::new(Self {
            limits,
            table: Mutex::new(Table::default()),
        })
    }

    /// `shmget(key, size, flags)`: the id of the segment `key` names, or a
    /// new one with `IPC_CREAT` (always for `IPC_PRIVATE`).
    pub fn get(&self, key: i32, size: u64, flags: u32, who: Caller) -> Result<i32, Errno> {
        let mut table = self.table.lock().unwrap();
        if key != IPC_PRIVATE
            && let Some(&id) = table.keys.get(&key)
        {
            if flags & IPC_CREAT != 0 && flags & IPC_EXCL != 0 {
                return Err(Errno::Exist);
            }
            let seg = table.seg(id).expect("a key names a live segment");
            if size > seg.size {
                return Err(Errno::Inval);
            }
            return Ok(id);
        }
        if key != IPC_PRIVATE && flags & IPC_CREAT == 0 {
            return Err(Errno::Noent);
        }
        if size == 0 || size > self.limits.max_segment_bytes {
            return Err(Errno::Inval);
        }
        let bytes = size.div_ceil(MAP_PAGE) * MAP_PAGE;
        let index = match table.slots.iter().position(|s| s.seg.is_none()) {
            Some(i) => i,
            None if table.slots.len() < self.limits.max_segments => {
                table.slots.push(Slot::default());
                table.slots.len() - 1
            }
            None => return Err(Errno::Nospc),
        };
        if table.total.saturating_add(bytes) > self.limits.max_total_bytes {
            return Err(Errno::Nomem);
        }
        let object = MemoryObject::new(bytes).map_err(|_| Errno::Nomem)?;
        let slot = &mut table.slots[index];
        slot.seq = (slot.seq + 1) & ((1 << (31 - SLOT_BITS)) - 1);
        let id = ((slot.seq << SLOT_BITS) | index as u32) as i32;
        slot.seg = Some(Arc::new(ShmSeg {
            id,
            key,
            size,
            object,
            meta: Mutex::new(ShmMeta {
                mode: flags & 0o777,
                uid: who.uid,
                gid: who.gid,
                cuid: who.uid,
                cgid: who.gid,
                cpid: who.pid,
                ctime: who.now,
                ..Default::default()
            }),
        }));
        table.total += bytes;
        if key != IPC_PRIVATE {
            table.keys.insert(key, id);
        }
        Ok(id)
    }

    /// `shmat`: count an attachment of segment `id`. The caller maps
    /// [`ShmSeg::object`] and keeps the attachment as long as it is mapped.
    pub fn attach(self: &Arc<Self>, id: i32, who: Caller) -> Result<ShmAttachment, Errno> {
        let table = self.table.lock().unwrap();
        let seg = table.seg(id).cloned().ok_or(Errno::Inval)?;
        {
            let mut meta = seg.meta.lock().unwrap();
            meta.nattch += 1;
            meta.lpid = who.pid;
            meta.atime = who.now;
        }
        Ok(ShmAttachment {
            seg,
            table: Arc::downgrade(self),
        })
    }

    /// The segment `id`, if it is in the table.
    pub fn segment(&self, id: i32) -> Option<Arc<ShmSeg>> {
        self.table.lock().unwrap().seg(id).cloned()
    }

    /// `shmctl(id, IPC_STAT)`.
    pub fn stat(&self, id: i32) -> Result<(Arc<ShmSeg>, ShmMeta), Errno> {
        let seg = self.segment(id).ok_or(Errno::Inval)?;
        let meta = seg.meta();
        Ok((seg, meta))
    }

    /// `shmctl(id, IPC_SET)`: the owner and the permission bits.
    pub fn set(&self, id: i32, uid: u32, gid: u32, mode: u32, who: Caller) -> Result<(), Errno> {
        let seg = self.segment(id).ok_or(Errno::Inval)?;
        let mut meta = seg.meta.lock().unwrap();
        meta.uid = uid;
        meta.gid = gid;
        meta.mode = (meta.mode & !0o777) | (mode & 0o777);
        meta.ctime = who.now;
        Ok(())
    }

    /// `shmctl(id, IPC_RMID)`: the key goes now, the segment with its last
    /// attachment.
    pub fn remove(&self, id: i32, who: Caller) -> Result<(), Errno> {
        let mut table = self.table.lock().unwrap();
        let seg = table.seg(id).cloned().ok_or(Errno::Inval)?;
        if table.keys.get(&seg.key) == Some(&id) {
            table.keys.remove(&seg.key);
        }
        let free = {
            let mut meta = seg.meta.lock().unwrap();
            meta.removed = true;
            meta.ctime = who.now;
            meta.nattch == 0
        };
        if free {
            table.free(id);
        }
        Ok(())
    }

    /// How many segments are in the table.
    pub fn len(&self) -> usize {
        let table = self.table.lock().unwrap();
        table.slots.iter().filter(|s| s.seg.is_some()).count()
    }
}

/// One attachment of a segment. A clone attaches again (a fork child
/// inherits the attachment); dropping it detaches, and frees a removed
/// segment with its last attachment.
pub(crate) struct ShmAttachment {
    seg: Arc<ShmSeg>,
    table: Weak<SysvShm>,
}

impl ShmAttachment {
    pub fn segment(&self) -> &Arc<ShmSeg> {
        &self.seg
    }

    /// Record who detaches (`shmdt`) before the attachment is dropped.
    pub fn detached_by(&self, who: Caller) {
        let mut meta = self.seg.meta.lock().unwrap();
        meta.lpid = who.pid;
        meta.dtime = who.now;
    }
}

impl Clone for ShmAttachment {
    fn clone(&self) -> Self {
        self.seg.meta.lock().unwrap().nattch += 1;
        Self {
            seg: self.seg.clone(),
            table: self.table.clone(),
        }
    }
}

impl Drop for ShmAttachment {
    fn drop(&mut self) {
        let last = {
            let mut meta = self.seg.meta.lock().unwrap();
            meta.nattch = meta.nattch.saturating_sub(1);
            meta.removed && meta.nattch == 0
        };
        if !last {
            return;
        }
        let Some(shm) = self.table.upgrade() else {
            return;
        };
        let mut table = shm.table.lock().unwrap();
        // An attach may have come in between: check again under the lock.
        let meta = self.seg.meta();
        if meta.removed && meta.nattch == 0 && table.seg(self.seg.id).is_some() {
            table.free(self.seg.id);
        }
    }
}

impl fmt::Debug for ShmAttachment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShmAttachment")
            .field("id", &self.seg.id)
            .finish()
    }
}

#[cfg(test)]
#[path = "sysv_shm_test.rs"]
mod tests;
