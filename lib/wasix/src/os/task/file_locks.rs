//! Advisory file locks of one runtime instance.
//!
//! Two kinds of lock live here, and they do not see each other (as on Linux
//! since 2.0):
//! - flock locks. Their owner is an open file description (OFD): what one
//!   open() creates, and what dup, dup2, F_DUPFD and fork share.
//! - fcntl record locks. Their owner is a process, and each covers a byte
//!   range.
//!
//! The table is held by the [`WasiControlPlane`](super::control_plane::WasiControlPlane),
//! so every process of the instance sees the same locks. Files are keyed on
//! [`FileKey`]. A waiter sleeps on its waker; it is woken when a lock on its
//! file changes, and then tries again.

use std::{
    collections::HashMap,
    fmt,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
    task::{Context, Poll, Waker},
};

use virtual_fs::FileKey;
use wasmer_wasix_types::wasi::Errno;

/// Lock records (flock and fcntl together) one instance may hold.
pub const MAX_LOCK_RECORDS: usize = 65536;
/// fcntl records one process may hold.
pub const MAX_FCNTL_RECORDS_PER_PROCESS: usize = 4096;
/// Steps of the wait-for chain the deadlock check follows (Linux's
/// MAX_DEADLK_ITERATIONS).
pub const MAX_DEADLOCK_CHAIN: usize = 10;

/// The raw WASIX pid that owns fcntl record locks.
pub type LockPid = u32;

/// The mode of a flock lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlockKind {
    Shared,
    Exclusive,
}

impl FlockKind {
    fn conflicts_with(self, other: FlockKind) -> bool {
        self == FlockKind::Exclusive || other == FlockKind::Exclusive
    }
}

/// The mode of an fcntl record lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeKind {
    Read,
    Write,
}

impl RangeKind {
    fn conflicts_with(self, other: RangeKind) -> bool {
        self == RangeKind::Write || other == RangeKind::Write
    }
}

/// A byte range of a record lock. Both ends are inclusive and lie in
/// `0..=i64::MAX`; `end == i64::MAX` means "to the end of the file and
/// beyond".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockRange {
    pub start: i64,
    pub end: i64,
}

impl LockRange {
    /// The range up to the end of the file and beyond.
    pub const TO_END: i64 = i64::MAX;

    /// Resolves fcntl's `start` and `len` against `base` (0, the fd offset
    /// or the file size). Any input that would start below 0 or overflow
    /// gives EINVAL; nothing here can panic.
    pub fn resolve(base: i64, start: i64, len: i64) -> Result<Self, Errno> {
        let start = base.checked_add(start).ok_or(Errno::Inval)?;
        if start < 0 {
            return Err(Errno::Inval);
        }
        if len > 0 {
            // len - 1 cannot overflow because len > 0.
            let end = start.checked_add(len - 1).ok_or(Errno::Inval)?;
            Ok(Self { start, end })
        } else if len == 0 {
            Ok(Self {
                start,
                end: Self::TO_END,
            })
        } else {
            // The -len bytes before start. start >= 0, so start - 1 is fine.
            let end = start - 1;
            let start = start.checked_add(len).ok_or(Errno::Inval)?;
            if start < 0 {
                return Err(Errno::Inval);
            }
            Ok(Self { start, end })
        }
    }

    /// `start` and `len` as fcntl reports them: `len` 0 for "to the end".
    pub fn start_and_len(&self) -> (i64, i64) {
        if self.end == Self::TO_END {
            (self.start, 0)
        } else {
            // end < i64::MAX and start >= 0, so this cannot overflow.
            (self.start, self.end - self.start + 1)
        }
    }

    fn overlaps(&self, other: &LockRange) -> bool {
        self.start <= other.end && other.start <= self.end
    }
}

/// One fcntl record lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangeLock {
    pub pid: LockPid,
    pub kind: RangeKind,
    pub range: LockRange,
}

#[derive(Debug, Clone, Copy)]
struct FlockRecord {
    ofd: u64,
    kind: FlockKind,
}

#[derive(Debug, Default)]
struct FileLocks {
    flocks: Vec<FlockRecord>,
    /// The locks of one pid are kept sorted by start.
    ranges: Vec<RangeLock>,
}

impl FileLocks {
    fn is_empty(&self) -> bool {
        self.flocks.is_empty() && self.ranges.is_empty()
    }
}

#[derive(Debug)]
struct Waiter {
    key: FileKey,
    /// The waiting process, for fcntl waits (the deadlock check follows it).
    pid: Option<LockPid>,
    /// The process that holds the lock this waiter waits for.
    blocked_on: Option<LockPid>,
    waker: Waker,
}

/// Why an attempt did not take the lock.
enum Refusal {
    /// Another owner holds a conflicting lock; waiting may help.
    Conflict { holder: Option<LockPid> },
    /// Waiting does not help.
    Error(Errno),
}

#[derive(Debug, Clone, Copy)]
struct Limits {
    max_records: usize,
    max_fcntl_records_per_process: usize,
}

#[derive(Debug, Default)]
struct TableState {
    files: HashMap<FileKey, FileLocks>,
    /// All records, flock and fcntl.
    records: usize,
    /// fcntl records per process.
    fcntl_records: HashMap<LockPid, usize>,
    /// Per process: the WASIX inode numbers it set fcntl locks through,
    /// with the key of the file. A close finds the key here without taking
    /// the file's lock.
    inode_keys: HashMap<LockPid, HashMap<u64, FileKey>>,
    waiters: HashMap<u64, Waiter>,
    next_ofd: u64,
    next_waiter: u64,
}

/// The advisory lock table of one runtime instance.
pub struct FileLockTable {
    state: Mutex<TableState>,
    limits: Limits,
}

impl fmt::Debug for FileLockTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_struct("FileLockTable");
        match self.state.try_lock() {
            Ok(state) => s
                .field("files", &state.files.len())
                .field("records", &state.records)
                .field("waiters", &state.waiters.len()),
            Err(_) => s.field("state", &"(locked)"),
        };
        s.finish()
    }
}

impl Default for FileLockTable {
    fn default() -> Self {
        Self::new()
    }
}

impl FileLockTable {
    pub fn new() -> Self {
        Self::with_limits(MAX_LOCK_RECORDS, MAX_FCNTL_RECORDS_PER_PROCESS)
    }

    /// A table with other caps (the tests use small ones).
    pub fn with_limits(max_records: usize, max_fcntl_records_per_process: usize) -> Self {
        Self {
            state: Mutex::new(TableState::default()),
            limits: Limits {
                max_records,
                max_fcntl_records_per_process,
            },
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, TableState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A new owner id for an open file description.
    pub fn new_ofd_id(&self) -> u64 {
        let mut state = self.lock_state();
        state.next_ofd = state.next_ofd.wrapping_add(1);
        state.next_ofd
    }

    /// One flock attempt without waiting: EAGAIN on a conflict, ENOLCK when
    /// the table is full. A conversion drops the old lock first (Linux), so a
    /// failed conversion leaves the description with no lock.
    pub fn flock_try(&self, key: &FileKey, ofd: u64, kind: FlockKind) -> Result<(), Errno> {
        let mut wakers = Vec::new();
        let result = {
            let mut state = self.lock_state();
            let result = state.flock(key, ofd, kind, self.limits, &mut wakers);
            state.prune(key);
            result
        };
        wake_all(wakers);
        match result {
            Ok(()) => Ok(()),
            Err(Refusal::Conflict { .. }) => Err(Errno::Again),
            Err(Refusal::Error(errno)) => Err(errno),
        }
    }

    /// A flock request that waits until it is granted.
    pub fn flock_wait(self: &Arc<Self>, key: &FileKey, ofd: u64, kind: FlockKind) -> LockWait {
        LockWait {
            table: self.clone(),
            key: key.clone(),
            request: Request::Flock { ofd, kind },
            waiter: None,
        }
    }

    /// Removes the flock lock of description `ofd` on `key` (LOCK_UN, and
    /// the last close of the description).
    pub fn flock_unlock(&self, key: &FileKey, ofd: u64) {
        let mut wakers = Vec::new();
        {
            let mut state = self.lock_state();
            state.flock_unlock(key, ofd, &mut wakers);
            state.prune(key);
        }
        wake_all(wakers);
    }

    /// SETLK: sets (`Some(kind)`) or removes (`None`) the record locks of
    /// `pid` on `range` without waiting. EAGAIN on a conflict, ENOLCK at a
    /// cap. `inode` is the WASIX inode the lock was set through.
    pub fn range_try(
        &self,
        key: &FileKey,
        pid: LockPid,
        kind: Option<RangeKind>,
        range: LockRange,
        inode: Option<u64>,
    ) -> Result<(), Errno> {
        let mut wakers = Vec::new();
        let result = {
            let mut state = self.lock_state();
            let result = state.set_range(
                key,
                pid,
                kind,
                range,
                inode,
                false,
                self.limits,
                &mut wakers,
            );
            state.prune(key);
            result
        };
        wake_all(wakers);
        match result {
            Ok(()) => Ok(()),
            Err(Refusal::Conflict { .. }) => Err(Errno::Again),
            Err(Refusal::Error(errno)) => Err(errno),
        }
    }

    /// SETLKW: a record lock request that waits until it is granted, and
    /// fails with EDEADLK when waiting would close a cycle of processes.
    pub fn range_wait(
        self: &Arc<Self>,
        key: &FileKey,
        pid: LockPid,
        kind: RangeKind,
        range: LockRange,
        inode: Option<u64>,
    ) -> LockWait {
        LockWait {
            table: self.clone(),
            key: key.clone(),
            request: Request::Range {
                pid,
                kind,
                range,
                inode,
            },
            waiter: None,
        }
    }

    /// GETLK: the first lock of another process that conflicts with `kind`
    /// on `range`.
    pub fn range_conflict(
        &self,
        key: &FileKey,
        pid: LockPid,
        kind: RangeKind,
        range: LockRange,
    ) -> Option<RangeLock> {
        self.lock_state().range_conflict(key, pid, kind, range)
    }

    /// The record locks `pid` holds on `key`, sorted by start.
    pub fn ranges_of(&self, key: &FileKey, pid: LockPid) -> Vec<RangeLock> {
        let state = self.lock_state();
        state
            .files
            .get(key)
            .map(|file| {
                file.ranges
                    .iter()
                    .filter(|lock| lock.pid == pid)
                    .copied()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Whether `pid` holds any record lock.
    pub fn holds_range_locks(&self, pid: LockPid) -> bool {
        self.lock_state().fcntl_records.contains_key(&pid)
    }

    /// All records of the instance, flock and fcntl.
    pub fn record_count(&self) -> usize {
        self.lock_state().records
    }

    /// `pid` closed an fd of a file: it loses all its record locks on that
    /// file (POSIX). `key` is the file's key if the caller could read it;
    /// `inode` is the WASIX inode of the closed fd, which finds the key the
    /// process locked through it.
    pub fn release_ranges_on_close(&self, pid: LockPid, key: Option<FileKey>, inode: u64) {
        let mut wakers = Vec::new();
        {
            let mut state = self.lock_state();
            if !state.fcntl_records.contains_key(&pid) {
                return;
            }
            let alias = state
                .inode_keys
                .get(&pid)
                .and_then(|keys| keys.get(&inode))
                .cloned();
            if let Some(key) = &key {
                state.release_ranges(pid, key, &mut wakers);
            }
            if let Some(alias) = alias
                && Some(&alias) != key.as_ref()
            {
                state.release_ranges(pid, &alias, &mut wakers);
            }
        }
        wake_all(wakers);
    }

    /// `pid` exited or was killed: all its record locks go away.
    pub fn release_process(&self, pid: LockPid) {
        let mut wakers = Vec::new();
        {
            let mut state = self.lock_state();
            let keys: Vec<FileKey> = state
                .files
                .iter()
                .filter(|(_, file)| file.ranges.iter().any(|lock| lock.pid == pid))
                .map(|(key, _)| key.clone())
                .collect();
            for key in &keys {
                state.release_ranges(pid, key, &mut wakers);
            }
            state.fcntl_records.remove(&pid);
            state.inode_keys.remove(&pid);
        }
        wake_all(wakers);
    }
}

impl TableState {
    fn flock(
        &mut self,
        key: &FileKey,
        ofd: u64,
        kind: FlockKind,
        limits: Limits,
        wakers: &mut Vec<Waker>,
    ) -> Result<(), Refusal> {
        let file = self.files.entry(key.clone()).or_default();
        if let Some(pos) = file.flocks.iter().position(|r| r.ofd == ofd) {
            if file.flocks[pos].kind == kind {
                return Ok(());
            }
            // Conversion: the old lock goes first, as on Linux.
            file.flocks.swap_remove(pos);
            self.records = self.records.saturating_sub(1);
            wake_key(&self.waiters, key, wakers);
        }
        if file
            .flocks
            .iter()
            .any(|r| r.ofd != ofd && r.kind.conflicts_with(kind))
        {
            return Err(Refusal::Conflict { holder: None });
        }
        if self.records >= limits.max_records {
            return Err(Refusal::Error(Errno::Nolck));
        }
        file.flocks.push(FlockRecord { ofd, kind });
        self.records += 1;
        Ok(())
    }

    fn flock_unlock(&mut self, key: &FileKey, ofd: u64, wakers: &mut Vec<Waker>) {
        if let Some(file) = self.files.get_mut(key)
            && let Some(pos) = file.flocks.iter().position(|r| r.ofd == ofd)
        {
            file.flocks.swap_remove(pos);
            self.records = self.records.saturating_sub(1);
            wake_key(&self.waiters, key, wakers);
        }
    }

    fn range_conflict(
        &self,
        key: &FileKey,
        pid: LockPid,
        kind: RangeKind,
        range: LockRange,
    ) -> Option<RangeLock> {
        self.files.get(key)?.ranges.iter().copied().find(|lock| {
            lock.pid != pid && lock.range.overlaps(&range) && lock.kind.conflicts_with(kind)
        })
    }

    /// Follows "`holder` waits for the process that holds its lock, which
    /// waits for ..." and says whether the chain comes back to `pid`.
    fn would_deadlock(&self, pid: LockPid, holder: LockPid) -> bool {
        let mut owner = holder;
        for _ in 0..MAX_DEADLOCK_CHAIN {
            let next = self.waiters.values().find_map(|waiter| {
                if waiter.pid == Some(owner) {
                    waiter.blocked_on
                } else {
                    None
                }
            });
            match next {
                Some(next) if next == pid => return true,
                Some(next) => owner = next,
                None => return false,
            }
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    fn set_range(
        &mut self,
        key: &FileKey,
        pid: LockPid,
        kind: Option<RangeKind>,
        range: LockRange,
        inode: Option<u64>,
        detect_deadlock: bool,
        limits: Limits,
        wakers: &mut Vec<Waker>,
    ) -> Result<(), Refusal> {
        if let Some(kind) = kind
            && let Some(conflict) = self.range_conflict(key, pid, kind, range)
        {
            if detect_deadlock && self.would_deadlock(pid, conflict.pid) {
                return Err(Refusal::Error(Errno::Deadlk));
            }
            return Err(Refusal::Conflict {
                holder: Some(conflict.pid),
            });
        }

        let held = self.fcntl_records.get(&pid).copied().unwrap_or(0);
        let file = self.files.entry(key.clone()).or_default();
        let (own, others): (Vec<RangeLock>, Vec<RangeLock>) = file
            .ranges
            .iter()
            .copied()
            .partition(|lock| lock.pid == pid);
        let new_own = apply_range(&own, pid, kind, range);
        let old_count = own.len();
        let new_count = new_own.len();
        if new_count > old_count {
            let grow = new_count - old_count;
            if self.records.saturating_add(grow) > limits.max_records
                || held.saturating_add(grow) > limits.max_fcntl_records_per_process
            {
                return Err(Refusal::Error(Errno::Nolck));
            }
        }
        let changed = new_own != own;
        file.ranges = others;
        file.ranges.extend(new_own);

        self.records = self.records.saturating_sub(old_count) + new_count;
        let held = held.saturating_sub(old_count) + new_count;
        if held == 0 {
            self.fcntl_records.remove(&pid);
            self.inode_keys.remove(&pid);
        } else {
            self.fcntl_records.insert(pid, held);
            if new_count > 0 {
                if let Some(inode) = inode {
                    self.inode_keys
                        .entry(pid)
                        .or_default()
                        .insert(inode, key.clone());
                }
            } else {
                forget_key(&mut self.inode_keys, pid, key);
            }
        }
        if changed {
            wake_key(&self.waiters, key, wakers);
        }
        Ok(())
    }

    fn release_ranges(&mut self, pid: LockPid, key: &FileKey, wakers: &mut Vec<Waker>) {
        let mut removed = 0;
        if let Some(file) = self.files.get_mut(key) {
            let before = file.ranges.len();
            file.ranges.retain(|lock| lock.pid != pid);
            removed = before - file.ranges.len();
        }
        if removed > 0 {
            self.records = self.records.saturating_sub(removed);
            let held = self
                .fcntl_records
                .get(&pid)
                .copied()
                .unwrap_or(0)
                .saturating_sub(removed);
            if held == 0 {
                self.fcntl_records.remove(&pid);
            } else {
                self.fcntl_records.insert(pid, held);
            }
            wake_key(&self.waiters, key, wakers);
        }
        forget_key(&mut self.inode_keys, pid, key);
        if !self.fcntl_records.contains_key(&pid) {
            self.inode_keys.remove(&pid);
        }
        self.prune(key);
    }

    /// Drops the entry of a file that has no locks left.
    fn prune(&mut self, key: &FileKey) {
        if self.files.get(key).is_some_and(FileLocks::is_empty) {
            self.files.remove(key);
        }
    }

    fn register_waiter(
        &mut self,
        waiter: &mut Option<u64>,
        key: &FileKey,
        pid: Option<LockPid>,
        blocked_on: Option<LockPid>,
        waker: &Waker,
    ) {
        if let Some(id) = *waiter
            && let Some(entry) = self.waiters.get_mut(&id)
        {
            entry.blocked_on = blocked_on;
            if !entry.waker.will_wake(waker) {
                entry.waker = waker.clone();
            }
            return;
        }
        self.next_waiter = self.next_waiter.wrapping_add(1);
        let id = self.next_waiter;
        self.waiters.insert(
            id,
            Waiter {
                key: key.clone(),
                pid,
                blocked_on,
                waker: waker.clone(),
            },
        );
        *waiter = Some(id);
    }
}

/// The process's own locks after setting (`Some`) or removing (`None`) a
/// lock on `range`: a lock over part of an own lock replaces that part, and
/// adjacent or overlapping own locks of one kind merge. The result is
/// sorted by start.
fn apply_range(
    own: &[RangeLock],
    pid: LockPid,
    kind: Option<RangeKind>,
    range: LockRange,
) -> Vec<RangeLock> {
    let mut pieces = Vec::with_capacity(own.len() + 2);
    for lock in own {
        if !lock.range.overlaps(&range) {
            pieces.push(*lock);
            continue;
        }
        // range.start > lock.range.start >= 0, so range.start - 1 >= 0.
        if lock.range.start < range.start {
            pieces.push(RangeLock {
                range: LockRange {
                    start: lock.range.start,
                    end: range.start - 1,
                },
                ..*lock
            });
        }
        // range.end < lock.range.end <= i64::MAX, so range.end + 1 fits.
        if lock.range.end > range.end {
            pieces.push(RangeLock {
                range: LockRange {
                    start: range.end + 1,
                    end: lock.range.end,
                },
                ..*lock
            });
        }
    }
    if let Some(kind) = kind {
        pieces.push(RangeLock { pid, kind, range });
    }
    pieces.sort_by_key(|lock| lock.range.start);

    let mut merged: Vec<RangeLock> = Vec::with_capacity(pieces.len());
    for lock in pieces {
        if let Some(last) = merged.last_mut()
            && last.kind == lock.kind
            // lock.range.start >= 0, so this cannot overflow.
            && lock.range.start - 1 <= last.range.end
        {
            last.range.end = last.range.end.max(lock.range.end);
            continue;
        }
        merged.push(lock);
    }
    merged
}

fn wake_key(waiters: &HashMap<u64, Waiter>, key: &FileKey, wakers: &mut Vec<Waker>) {
    for waiter in waiters.values() {
        if waiter.key == *key {
            wakers.push(waiter.waker.clone());
        }
    }
}

fn forget_key(
    inode_keys: &mut HashMap<LockPid, HashMap<u64, FileKey>>,
    pid: LockPid,
    key: &FileKey,
) {
    if let Some(keys) = inode_keys.get_mut(&pid) {
        keys.retain(|_, k| k != key);
        if keys.is_empty() {
            inode_keys.remove(&pid);
        }
    }
}

fn wake_all(wakers: Vec<Waker>) {
    for waker in wakers {
        waker.wake();
    }
}

#[derive(Debug, Clone, Copy)]
enum Request {
    Flock {
        ofd: u64,
        kind: FlockKind,
    },
    Range {
        pid: LockPid,
        kind: RangeKind,
        range: LockRange,
        inode: Option<u64>,
    },
}

/// A lock request that waits. Each poll tries to take the lock; while it
/// cannot, the future sleeps until a lock on the same file changes. Dropping
/// it (a signal, the process exiting) takes the waiter out of the table and
/// out of the wait-for graph.
#[must_use = "a lock request does nothing unless it is polled"]
#[derive(Debug)]
pub struct LockWait {
    table: Arc<FileLockTable>,
    key: FileKey,
    request: Request,
    waiter: Option<u64>,
}

impl Future for LockWait {
    type Output = Result<(), Errno>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = &mut *self;
        let mut wakers = Vec::new();
        let poll = {
            let mut state = this.table.lock_state();
            let limits = this.table.limits;
            let (attempt, pid) = match this.request {
                Request::Flock { ofd, kind } => {
                    (state.flock(&this.key, ofd, kind, limits, &mut wakers), None)
                }
                Request::Range {
                    pid,
                    kind,
                    range,
                    inode,
                } => (
                    state.set_range(
                        &this.key,
                        pid,
                        Some(kind),
                        range,
                        inode,
                        true,
                        limits,
                        &mut wakers,
                    ),
                    Some(pid),
                ),
            };
            let poll = match attempt {
                Ok(()) => Poll::Ready(Ok(())),
                Err(Refusal::Error(errno)) => Poll::Ready(Err(errno)),
                Err(Refusal::Conflict { holder }) => {
                    state.register_waiter(&mut this.waiter, &this.key, pid, holder, cx.waker());
                    Poll::Pending
                }
            };
            if poll.is_ready()
                && let Some(id) = this.waiter.take()
            {
                state.waiters.remove(&id);
            }
            state.prune(&this.key);
            poll
        };
        wake_all(wakers);
        poll
    }
}

impl Drop for LockWait {
    fn drop(&mut self) {
        if let Some(id) = self.waiter.take() {
            self.table.lock_state().waiters.remove(&id);
        }
    }
}

/// The process whose fcntl record locks are released when its fd table
/// closes an fd. Set by the first fd_lock_range call of a process.
#[derive(Debug, Clone)]
pub struct FcntlLockOwner {
    pub table: Arc<FileLockTable>,
    pub pid: LockPid,
}

#[cfg(test)]
#[path = "file_locks_test.rs"]
mod tests;
