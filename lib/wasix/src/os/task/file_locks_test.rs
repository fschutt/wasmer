use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
};

use futures::task::{ArcWake, waker};
use virtual_fs::FileKey;
use wasmer_wasix_types::wasi::Errno;

use super::*;
use crate::{fs::OpenFileDescription, runtime::task_manager::tokio::TokioTaskManager};

const FILE: FileKey = FileKey::Host { dev: 1, ino: 1 };
const OTHER_FILE: FileKey = FileKey::Host { dev: 1, ino: 2 };

#[derive(Default)]
struct CountingWaker(AtomicUsize);

impl ArcWake for CountingWaker {
    fn wake_by_ref(arc_self: &Arc<Self>) {
        arc_self.0.fetch_add(1, Ordering::SeqCst);
    }
}

impl CountingWaker {
    fn wakes(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

/// For waits that no other instance is part of: no pause ever ends here.
fn tasks() -> Arc<dyn VirtualTaskManager> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    Arc::new(TokioTaskManager::new(runtime))
}

fn poll_once(wait: &mut LockWait, counter: &Arc<CountingWaker>) -> Poll<Result<(), Errno>> {
    let waker = waker(counter.clone());
    let mut cx = Context::from_waker(&waker);
    Pin::new(wait).poll(&mut cx)
}

fn range(start: i64, end: i64) -> LockRange {
    LockRange { start, end }
}

fn lock(pid: LockPid, kind: RangeKind, start: i64, end: i64) -> RangeLock {
    RangeLock {
        pid,
        kind,
        range: range(start, end),
    }
}

fn waiter_count(table: &FileLockTable) -> usize {
    table.lock_state().waiters.len()
}

// flock

#[test]
fn two_shared_flocks_of_different_descriptions_coexist() {
    let table = FileLockTable::new();
    assert_eq!(table.flock_try(&FILE, 1, FlockKind::Shared, None), Ok(()));
    assert_eq!(table.flock_try(&FILE, 2, FlockKind::Shared, None), Ok(()));
    assert_eq!(table.record_count(), 2);
}

#[test]
fn a_second_open_of_the_same_file_conflicts_with_an_exclusive_flock() {
    let table = FileLockTable::new();
    assert_eq!(
        table.flock_try(&FILE, 1, FlockKind::Exclusive, None),
        Ok(())
    );
    assert_eq!(
        table.flock_try(&FILE, 2, FlockKind::Shared, None),
        Err(Errno::Again)
    );
    assert_eq!(
        table.flock_try(&FILE, 2, FlockKind::Exclusive, None),
        Err(Errno::Again)
    );
    // Another file is not affected.
    assert_eq!(
        table.flock_try(&OTHER_FILE, 2, FlockKind::Exclusive, None),
        Ok(())
    );
}

#[test]
fn a_shared_flock_blocks_an_exclusive_one() {
    let table = FileLockTable::new();
    assert_eq!(table.flock_try(&FILE, 1, FlockKind::Shared, None), Ok(()));
    assert_eq!(
        table.flock_try(&FILE, 2, FlockKind::Exclusive, None),
        Err(Errno::Again)
    );
}

#[test]
fn taking_the_same_flock_again_changes_nothing() {
    let table = FileLockTable::new();
    assert_eq!(
        table.flock_try(&FILE, 1, FlockKind::Exclusive, None),
        Ok(())
    );
    assert_eq!(
        table.flock_try(&FILE, 1, FlockKind::Exclusive, None),
        Ok(())
    );
    assert_eq!(table.record_count(), 1);
}

#[test]
fn a_failed_nonblocking_conversion_leaves_the_description_without_a_lock() {
    let table = FileLockTable::new();
    assert_eq!(table.flock_try(&FILE, 1, FlockKind::Shared, None), Ok(()));
    assert_eq!(table.flock_try(&FILE, 2, FlockKind::Shared, None), Ok(()));
    // 1 converts to EX: its SH goes first, then 2's SH refuses the EX.
    assert_eq!(
        table.flock_try(&FILE, 1, FlockKind::Exclusive, None),
        Err(Errno::Again)
    );
    assert_eq!(table.record_count(), 1);
    // So 2 can now convert to EX.
    assert_eq!(
        table.flock_try(&FILE, 2, FlockKind::Exclusive, None),
        Ok(())
    );
}

#[test]
fn a_flock_is_released_only_by_the_last_close_of_its_description() {
    let table = Arc::new(FileLockTable::new());
    let ofd = Arc::new(OpenFileDescription::default());
    let dup = ofd.clone();
    let id = ofd.flock_owner(&table, &FILE);
    assert_eq!(
        table.flock_try(&FILE, id, FlockKind::Exclusive, None),
        Ok(())
    );

    drop(ofd);
    assert_eq!(
        table.flock_try(&FILE, 99, FlockKind::Shared, None),
        Err(Errno::Again)
    );

    drop(dup);
    assert_eq!(table.flock_try(&FILE, 99, FlockKind::Shared, None), Ok(()));
}

#[test]
fn lock_un_releases_the_flock_of_the_description() {
    let table = Arc::new(FileLockTable::new());
    let ofd = OpenFileDescription::default();
    let id = ofd.flock_owner(&table, &FILE);
    assert_eq!(
        table.flock_try(&FILE, id, FlockKind::Exclusive, None),
        Ok(())
    );
    ofd.flock_unlock();
    assert_eq!(table.record_count(), 0);
    assert_eq!(
        table.flock_try(&FILE, 99, FlockKind::Exclusive, None),
        Ok(())
    );
}

#[test]
fn a_waiting_flock_is_granted_when_the_holder_unlocks() {
    let table = Arc::new(FileLockTable::new());
    assert_eq!(
        table.flock_try(&FILE, 1, FlockKind::Exclusive, None),
        Ok(())
    );

    let counter = Arc::new(CountingWaker::default());
    let mut wait = table.flock_wait(&FILE, 2, FlockKind::Shared, None, tasks());
    assert_eq!(poll_once(&mut wait, &counter), Poll::Pending);
    assert_eq!(waiter_count(&table), 1);

    table.flock_unlock(&FILE, 1);
    assert!(counter.wakes() >= 1);
    assert_eq!(poll_once(&mut wait, &counter), Poll::Ready(Ok(())));
    assert_eq!(waiter_count(&table), 0);
    assert_eq!(
        table.flock_try(&FILE, 3, FlockKind::Exclusive, None),
        Err(Errno::Again)
    );
}

#[test]
fn dropping_a_waiting_request_removes_its_waiter() {
    let table = Arc::new(FileLockTable::new());
    assert_eq!(
        table.flock_try(&FILE, 1, FlockKind::Exclusive, None),
        Ok(())
    );
    let counter = Arc::new(CountingWaker::default());
    let mut wait = table.flock_wait(&FILE, 2, FlockKind::Exclusive, None, tasks());
    assert_eq!(poll_once(&mut wait, &counter), Poll::Pending);
    drop(wait);
    assert_eq!(waiter_count(&table), 0);
    // Nothing was granted to the dropped request.
    table.flock_unlock(&FILE, 1);
    assert_eq!(table.record_count(), 0);
}

#[test]
fn flock_and_fcntl_locks_do_not_see_each_other() {
    let table = FileLockTable::new();
    assert_eq!(
        table.flock_try(&FILE, 1, FlockKind::Exclusive, None),
        Ok(())
    );
    assert_eq!(
        table.range_try(
            &FILE,
            7,
            Some(RangeKind::Write),
            range(0, LockRange::TO_END),
            None,
            None
        ),
        Ok(())
    );
}

// fcntl record locks

#[test]
fn a_lock_over_part_of_an_own_lock_of_the_other_kind_splits_it() {
    let table = FileLockTable::new();
    assert_eq!(
        table.range_try(&FILE, 1, Some(RangeKind::Read), range(0, 99), None, None),
        Ok(())
    );
    assert_eq!(
        table.range_try(&FILE, 1, Some(RangeKind::Write), range(10, 19), None, None),
        Ok(())
    );
    assert_eq!(
        table.ranges_of(&FILE, 1),
        vec![
            lock(1, RangeKind::Read, 0, 9),
            lock(1, RangeKind::Write, 10, 19),
            lock(1, RangeKind::Read, 20, 99),
        ]
    );
    assert_eq!(table.record_count(), 3);
}

#[test]
fn adjacent_and_overlapping_own_locks_of_one_kind_merge() {
    let table = FileLockTable::new();
    assert_eq!(
        table.range_try(&FILE, 1, Some(RangeKind::Read), range(0, 9), None, None),
        Ok(())
    );
    assert_eq!(
        table.range_try(&FILE, 1, Some(RangeKind::Read), range(10, 19), None, None),
        Ok(())
    );
    assert_eq!(
        table.range_try(&FILE, 1, Some(RangeKind::Read), range(15, 30), None, None),
        Ok(())
    );
    assert_eq!(
        table.ranges_of(&FILE, 1),
        vec![lock(1, RangeKind::Read, 0, 30)]
    );
    assert_eq!(table.record_count(), 1);
}

#[test]
fn unlocking_the_middle_of_a_lock_splits_it() {
    let table = FileLockTable::new();
    assert_eq!(
        table.range_try(&FILE, 1, Some(RangeKind::Write), range(0, 99), None, None),
        Ok(())
    );
    assert_eq!(
        table.range_try(&FILE, 1, None, range(10, 19), None, None),
        Ok(())
    );
    assert_eq!(
        table.ranges_of(&FILE, 1),
        vec![
            lock(1, RangeKind::Write, 0, 9),
            lock(1, RangeKind::Write, 20, 99)
        ]
    );
    assert_eq!(
        table.range_try(&FILE, 1, None, range(0, LockRange::TO_END), None, None),
        Ok(())
    );
    assert!(table.ranges_of(&FILE, 1).is_empty());
    assert_eq!(table.record_count(), 0);
    assert!(!table.holds_range_locks(1));
}

#[test]
fn own_record_locks_never_conflict() {
    let table = FileLockTable::new();
    assert_eq!(
        table.range_try(&FILE, 1, Some(RangeKind::Write), range(0, 9), None, None),
        Ok(())
    );
    assert_eq!(
        table.range_try(&FILE, 1, Some(RangeKind::Read), range(5, 15), None, None),
        Ok(())
    );
    assert_eq!(
        table.range_try(&FILE, 1, Some(RangeKind::Write), range(0, 20), None, None),
        Ok(())
    );
    assert_eq!(
        table.ranges_of(&FILE, 1),
        vec![lock(1, RangeKind::Write, 0, 20)]
    );
}

#[test]
fn read_locks_of_two_processes_coexist_and_a_write_lock_conflicts() {
    let table = FileLockTable::new();
    assert_eq!(
        table.range_try(&FILE, 1, Some(RangeKind::Read), range(0, 9), None, None),
        Ok(())
    );
    assert_eq!(
        table.range_try(&FILE, 2, Some(RangeKind::Read), range(5, 15), None, None),
        Ok(())
    );
    assert_eq!(
        table.range_try(&FILE, 2, Some(RangeKind::Write), range(9, 9), None, None),
        Err(Errno::Again)
    );
    // No overlap, no conflict.
    assert_eq!(
        table.range_try(&FILE, 3, Some(RangeKind::Write), range(16, 20), None, None),
        Ok(())
    );
    // Unlocking never conflicts.
    assert_eq!(
        table.range_try(&FILE, 2, None, range(0, 9), None, None),
        Ok(())
    );
}

#[test]
fn getlk_reports_the_first_conflicting_lock_of_another_process() {
    let table = FileLockTable::new();
    assert_eq!(
        table.range_try(
            &FILE,
            1,
            Some(RangeKind::Write),
            range(5, LockRange::TO_END),
            None,
            None
        ),
        Ok(())
    );
    let held = |pid, kind, range| table.range_held(&FILE, pid, kind, range, None);
    let conflict = held(2, RangeKind::Read, range(0, 9))
        .unwrap()
        .expect("pid 1's write lock conflicts");
    assert_eq!(
        conflict,
        HeldRange {
            holder: RangeHolder::Process(1),
            kind: RangeKind::Write,
            range: range(5, LockRange::TO_END),
        }
    );
    assert_eq!(conflict.range.start_and_len(), (5, 0));
    // The holder itself sees no conflict, nor does a range before the lock.
    assert_eq!(held(1, RangeKind::Write, range(0, 9)), Ok(None));
    assert_eq!(held(2, RangeKind::Write, range(0, 4)), Ok(None));
}

#[test]
fn closing_any_fd_of_the_file_releases_the_process_locks_on_it() {
    let table = FileLockTable::new();
    assert_eq!(
        table.range_try(&FILE, 1, Some(RangeKind::Write), range(0, 9), Some(7), None),
        Ok(())
    );
    assert_eq!(
        table.range_try(
            &OTHER_FILE,
            1,
            Some(RangeKind::Write),
            range(0, 9),
            Some(8),
            None
        ),
        Ok(())
    );
    assert_eq!(
        table.range_try(
            &FILE,
            2,
            Some(RangeKind::Read),
            range(20, 29),
            Some(7),
            None
        ),
        Ok(())
    );

    // The close found no key (the file was busy); the inode finds it.
    table.release_ranges_on_close(1, None, 7);
    assert!(table.ranges_of(&FILE, 1).is_empty());
    assert_eq!(table.ranges_of(&OTHER_FILE, 1).len(), 1);
    assert_eq!(table.ranges_of(&FILE, 2).len(), 1);

    // A close through another fd of the file (another inode) gives the key.
    table.release_ranges_on_close(1, Some(OTHER_FILE), 1234);
    assert!(table.ranges_of(&OTHER_FILE, 1).is_empty());
    assert!(!table.holds_range_locks(1));
    assert_eq!(table.record_count(), 1);
}

#[test]
fn process_exit_releases_all_its_record_locks_and_wakes_waiters() {
    let table = Arc::new(FileLockTable::new());
    assert_eq!(
        table.range_try(&FILE, 1, Some(RangeKind::Write), range(0, 9), None, None),
        Ok(())
    );
    assert_eq!(
        table.range_try(
            &OTHER_FILE,
            1,
            Some(RangeKind::Read),
            range(0, 9),
            None,
            None
        ),
        Ok(())
    );
    let counter = Arc::new(CountingWaker::default());
    let mut wait = table.range_wait(&FILE, 2, RangeKind::Write, range(0, 0), None, None, tasks());
    assert_eq!(poll_once(&mut wait, &counter), Poll::Pending);

    table.release_process(1);
    assert!(counter.wakes() >= 1);
    assert!(table.ranges_of(&OTHER_FILE, 1).is_empty());
    assert_eq!(poll_once(&mut wait, &counter), Poll::Ready(Ok(())));
    assert_eq!(table.record_count(), 1);
}

#[test]
fn a_cycle_of_two_waiting_processes_gives_edeadlk() {
    let table = Arc::new(FileLockTable::new());
    assert_eq!(
        table.range_try(&FILE, 1, Some(RangeKind::Write), range(0, 0), None, None),
        Ok(())
    );
    assert_eq!(
        table.range_try(&FILE, 2, Some(RangeKind::Write), range(1, 1), None, None),
        Ok(())
    );

    let counter = Arc::new(CountingWaker::default());
    let mut first = table.range_wait(&FILE, 1, RangeKind::Write, range(1, 1), None, None, tasks());
    assert_eq!(poll_once(&mut first, &counter), Poll::Pending);

    let mut second = table.range_wait(&FILE, 2, RangeKind::Write, range(0, 0), None, None, tasks());
    assert_eq!(
        poll_once(&mut second, &counter),
        Poll::Ready(Err(Errno::Deadlk))
    );
    drop(second);

    // The second process gives up its lock; the first one gets it.
    assert_eq!(
        table.range_try(&FILE, 2, None, range(1, 1), None, None),
        Ok(())
    );
    assert!(counter.wakes() >= 1);
    assert_eq!(poll_once(&mut first, &counter), Poll::Ready(Ok(())));
    assert_eq!(
        table.ranges_of(&FILE, 1),
        vec![lock(1, RangeKind::Write, 0, 1)]
    );
}

#[test]
fn a_waiter_leaves_the_wait_for_graph_when_it_stops_waiting() {
    let table = Arc::new(FileLockTable::new());
    assert_eq!(
        table.range_try(&FILE, 1, Some(RangeKind::Write), range(0, 0), None, None),
        Ok(())
    );
    assert_eq!(
        table.range_try(&FILE, 2, Some(RangeKind::Write), range(1, 1), None, None),
        Ok(())
    );

    let counter = Arc::new(CountingWaker::default());
    let mut first = table.range_wait(&FILE, 1, RangeKind::Write, range(1, 1), None, None, tasks());
    assert_eq!(poll_once(&mut first, &counter), Poll::Pending);
    // A signal ends the wait.
    drop(first);

    let mut second = table.range_wait(&FILE, 2, RangeKind::Write, range(0, 0), None, None, tasks());
    assert_eq!(poll_once(&mut second, &counter), Poll::Pending);
}

#[test]
fn a_waiter_whose_lock_came_free_is_no_part_of_a_cycle() {
    let table = Arc::new(FileLockTable::new());
    let woken = Arc::new(CountingWaker::default());
    let set = |pid, kind, byte| {
        let range = range(byte, byte);
        table.range_try(&FILE, pid, kind, range, None, None)
    };
    let wait = |pid, byte| {
        table.range_wait(
            &FILE,
            pid,
            RangeKind::Write,
            range(byte, byte),
            None,
            None,
            tasks(),
        )
    };
    assert_eq!(set(1, Some(RangeKind::Write), 0), Ok(()));
    assert_eq!(set(2, Some(RangeKind::Write), 1), Ok(()));
    let mut first = wait(1, 1);
    assert_eq!(poll_once(&mut first, &woken), Poll::Pending);

    // 2 gives its byte back and wants the one of 1, before 1 has looked again
    assert_eq!(set(2, None, 1), Ok(()));
    assert_eq!(woken.wakes(), 1);
    let mut second = wait(2, 0);
    assert_eq!(poll_once(&mut second, &woken), Poll::Pending);
    assert_eq!(poll_once(&mut first, &woken), Poll::Ready(Ok(())));
    assert_eq!(set(1, None, 0), Ok(()));
    assert_eq!(poll_once(&mut second, &woken), Poll::Ready(Ok(())));

    // when 2 was quicker and has its byte again, it is one
    assert_eq!(set(1, Some(RangeKind::Write), 2), Ok(()));
    assert_eq!(set(1, None, 1), Ok(()));
    assert_eq!(set(3, Some(RangeKind::Write), 1), Ok(()));
    let mut first = wait(1, 1);
    assert_eq!(poll_once(&mut first, &woken), Poll::Pending);
    assert_eq!(set(3, None, 1), Ok(()));
    assert_eq!(set(2, Some(RangeKind::Write), 1), Ok(()));
    let mut second = wait(2, 2);
    assert_eq!(poll_once(&mut second, &woken), Poll::Pending);
    assert_eq!(
        poll_once(&mut first, &woken),
        Poll::Ready(Err(Errno::Deadlk))
    );
}

#[test]
fn a_nonblocking_request_never_reports_edeadlk() {
    let table = Arc::new(FileLockTable::new());
    assert_eq!(
        table.range_try(&FILE, 1, Some(RangeKind::Write), range(0, 0), None, None),
        Ok(())
    );
    assert_eq!(
        table.range_try(&FILE, 2, Some(RangeKind::Write), range(1, 1), None, None),
        Ok(())
    );
    let counter = Arc::new(CountingWaker::default());
    let mut first = table.range_wait(&FILE, 1, RangeKind::Write, range(1, 1), None, None, tasks());
    assert_eq!(poll_once(&mut first, &counter), Poll::Pending);
    assert_eq!(
        table.range_try(&FILE, 2, Some(RangeKind::Write), range(0, 0), None, None),
        Err(Errno::Again)
    );
}

#[test]
fn the_instance_record_cap_gives_enolck() {
    let table = FileLockTable::with_limits(2, 10);
    assert_eq!(table.flock_try(&FILE, 1, FlockKind::Shared, None), Ok(()));
    assert_eq!(
        table.range_try(&FILE, 1, Some(RangeKind::Read), range(0, 0), None, None),
        Ok(())
    );
    assert_eq!(
        table.flock_try(&FILE, 2, FlockKind::Shared, None),
        Err(Errno::Nolck)
    );
    assert_eq!(
        table.range_try(&FILE, 1, Some(RangeKind::Read), range(5, 5), None, None),
        Err(Errno::Nolck)
    );
    // A request that does not add a record still works.
    assert_eq!(
        table.range_try(&FILE, 1, Some(RangeKind::Read), range(0, 3), None, None),
        Ok(())
    );
    assert_eq!(table.record_count(), 2);
}

#[test]
fn the_per_process_record_cap_gives_enolck() {
    let table = FileLockTable::with_limits(100, 2);
    assert_eq!(
        table.range_try(&FILE, 1, Some(RangeKind::Read), range(0, 0), None, None),
        Ok(())
    );
    assert_eq!(
        table.range_try(&FILE, 1, Some(RangeKind::Read), range(2, 2), None, None),
        Ok(())
    );
    assert_eq!(
        table.range_try(
            &OTHER_FILE,
            1,
            Some(RangeKind::Read),
            range(4, 4),
            None,
            None
        ),
        Err(Errno::Nolck)
    );
    // Another process has its own budget.
    assert_eq!(
        table.range_try(
            &OTHER_FILE,
            2,
            Some(RangeKind::Read),
            range(4, 4),
            None,
            None
        ),
        Ok(())
    );
    // Filling the gap merges three locks into one.
    assert_eq!(
        table.range_try(&FILE, 1, Some(RangeKind::Read), range(1, 1), None, None),
        Ok(())
    );
    assert_eq!(
        table.ranges_of(&FILE, 1),
        vec![lock(1, RangeKind::Read, 0, 2)]
    );
}

#[test]
fn ranges_that_overflow_or_start_below_zero_give_einval() {
    assert_eq!(LockRange::resolve(i64::MAX, 1, 0), Err(Errno::Inval));
    assert_eq!(LockRange::resolve(i64::MIN, i64::MIN, 0), Err(Errno::Inval));
    assert_eq!(LockRange::resolve(0, -1, 0), Err(Errno::Inval));
    assert_eq!(LockRange::resolve(0, i64::MAX, 2), Err(Errno::Inval));
    assert_eq!(LockRange::resolve(1, i64::MAX, i64::MAX), Err(Errno::Inval));
    assert_eq!(LockRange::resolve(0, 0, i64::MIN), Err(Errno::Inval));
    assert_eq!(LockRange::resolve(0, 3, -4), Err(Errno::Inval));
}

#[test]
fn ranges_resolve_as_fcntl_defines_them() {
    assert_eq!(LockRange::resolve(0, 0, 0), Ok(range(0, LockRange::TO_END)));
    assert_eq!(LockRange::resolve(0, 10, 5), Ok(range(10, 14)));
    assert_eq!(LockRange::resolve(100, -10, 5), Ok(range(90, 94)));
    assert_eq!(LockRange::resolve(0, 10, -3), Ok(range(7, 9)));
    assert_eq!(LockRange::resolve(5, 0, -5), Ok(range(0, 4)));
    assert_eq!(
        LockRange::resolve(0, 0, i64::MAX),
        Ok(range(0, i64::MAX - 1))
    );
    assert_eq!(range(10, 14).start_and_len(), (10, 5));
}

#[test]
fn locks_at_the_end_of_the_offset_space_split_and_merge_without_overflow() {
    let table = FileLockTable::new();
    let max = LockRange::TO_END;
    assert_eq!(
        table.range_try(&FILE, 1, Some(RangeKind::Write), range(0, max), None, None),
        Ok(())
    );
    assert_eq!(
        table.range_try(&FILE, 1, None, range(max, max), None, None),
        Ok(())
    );
    assert_eq!(
        table.range_try(&FILE, 1, None, range(0, 0), None, None),
        Ok(())
    );
    assert_eq!(
        table.ranges_of(&FILE, 1),
        vec![lock(1, RangeKind::Write, 1, max - 1)]
    );
    assert_eq!(
        table.range_try(
            &FILE,
            1,
            Some(RangeKind::Write),
            range(max, max),
            None,
            None
        ),
        Ok(())
    );
    assert_eq!(
        table.range_try(&FILE, 1, Some(RangeKind::Write), range(0, 0), None, None),
        Ok(())
    );
    assert_eq!(
        table.ranges_of(&FILE, 1),
        vec![lock(1, RangeKind::Write, 0, max)]
    );
}
