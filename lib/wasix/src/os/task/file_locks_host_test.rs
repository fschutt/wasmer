//! Two lock tables on the same files of the host: two instances of the engine.

use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use virtual_fs::{FileKey, FileSystem, HostLockFile, VirtualFile, host_fs};
use wasmer_wasix_types::wasi::Errno;

use super::*;
use crate::{fs::OpenFileDescription, runtime::task_manager::tokio::TokioTaskManager};

/// A file that a program has open.
struct Open {
    key: FileKey,
    host: Arc<HostLockFile>,
    _file: Box<dyn VirtualFile + Send + Sync>,
}

/// Opens `name` in the folder `root`, which is there.
fn open(runtime: &tokio::runtime::Runtime, root: &Path, name: &str, write: bool) -> Open {
    let path = root.join(name);
    if !path.exists() {
        std::fs::write(&path, b"").unwrap();
    }
    let volume = host_fs::FileSystem::new(runtime.handle().clone(), root).unwrap();
    let file = volume
        .new_open_options()
        .read(true)
        .write(write)
        .open(Path::new("/").join(name))
        .unwrap();
    Open {
        key: file.lock_key().unwrap(),
        host: file.host_lock_file().unwrap().unwrap(),
        _file: file,
    }
}

struct Bed {
    runtime: tokio::runtime::Runtime,
    _folder: tempfile::TempDir,
    root: std::path::PathBuf,
}

impl Bed {
    fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        Bed {
            runtime: tokio::runtime::Runtime::new().unwrap(),
            root: folder.path().canonicalize().unwrap(),
            _folder: folder,
        }
    }

    fn open(&self, name: &str) -> Open {
        open(&self.runtime, &self.root, name, true)
    }

    fn open_to_read(&self, name: &str) -> Open {
        open(&self.runtime, &self.root, name, false)
    }

    fn tasks(&self) -> Arc<dyn VirtualTaskManager> {
        Arc::new(TokioTaskManager::new(self.runtime.handle().clone()))
    }
}

fn range(start: i64, end: i64) -> LockRange {
    LockRange { start, end }
}

impl Open {
    fn flock(&self, table: &FileLockTable, ofd: u64, kind: FlockKind) -> Result<(), Errno> {
        table.flock_try(&self.key, ofd, kind, Some(&self.host))
    }

    fn range(
        &self,
        table: &FileLockTable,
        pid: LockPid,
        kind: Option<RangeKind>,
        range: LockRange,
    ) -> Result<(), Errno> {
        table.range_try(&self.key, pid, kind, range, None, Some(&self.host))
    }
}

const READ: Option<RangeKind> = Some(RangeKind::Read);
const WRITE: Option<RangeKind> = Some(RangeKind::Write);

#[test]
fn a_flock_keeps_another_instance_out_until_it_is_given_back() {
    let bed = Bed::new();
    let (one, two) = (Arc::new(FileLockTable::new()), FileLockTable::new());
    let (first, second) = (bed.open("lock"), bed.open("lock"));

    let ofd = OpenFileDescription::default();
    let id = ofd.flock_owner(&one, &first.key);
    assert_eq!(first.flock(&one, id, FlockKind::Exclusive), Ok(()));
    assert_eq!(second.flock(&two, 1, FlockKind::Shared), Err(Errno::Again));
    ofd.flock_unlock();
    assert_eq!(second.flock(&two, 1, FlockKind::Exclusive), Ok(()));
    assert_eq!(first.flock(&one, id, FlockKind::Shared), Err(Errno::Again));
    two.flock_unlock(&second.key, 1);

    // the last close of the description gives it back as well
    assert_eq!(first.flock(&one, id, FlockKind::Exclusive), Ok(()));
    assert_eq!(second.flock(&two, 1, FlockKind::Shared), Err(Errno::Again));
    drop(ofd);
    assert_eq!(second.flock(&two, 1, FlockKind::Shared), Ok(()));
}

#[test]
fn what_two_programs_share_is_held_until_the_last_one_gives_it_back() {
    let bed = Bed::new();
    let (one, two) = (FileLockTable::new(), FileLockTable::new());
    let (first, second) = (bed.open("lock"), bed.open("lock"));

    assert_eq!(first.flock(&one, 1, FlockKind::Shared), Ok(()));
    assert_eq!(first.flock(&one, 2, FlockKind::Shared), Ok(()));
    one.flock_unlock(&first.key, 1);
    assert_eq!(
        second.flock(&two, 1, FlockKind::Exclusive),
        Err(Errno::Again)
    );
    one.flock_unlock(&first.key, 2);
    assert_eq!(second.flock(&two, 1, FlockKind::Exclusive), Ok(()));

    let other = bed.open("ranges");
    let from_there = bed.open("ranges");
    assert_eq!(other.range(&one, 1, READ, range(0, 9)), Ok(()));
    assert_eq!(other.range(&one, 2, READ, range(5, 14)), Ok(()));
    assert_eq!(other.range(&one, 1, None, range(0, 9)), Ok(()));
    assert_eq!(from_there.range(&two, 1, WRITE, range(0, 4)), Ok(()));
    assert_eq!(
        from_there.range(&two, 1, WRITE, range(5, 5)),
        Err(Errno::Again)
    );
    // the end of a program gives back all it had
    one.release_process(2);
    assert_eq!(from_there.range(&two, 1, WRITE, range(5, 14)), Ok(()));
}

#[test]
fn a_range_of_another_instance_is_named_without_its_process() {
    let bed = Bed::new();
    let (one, two) = (FileLockTable::new(), FileLockTable::new());
    let (first, second) = (bed.open("lock"), bed.open("lock"));

    assert_eq!(first.range(&one, 1, WRITE, range(10, 19)), Ok(()));
    assert_eq!(second.range(&two, 1, WRITE, range(30, 39)), Ok(()));
    let held = |table: &FileLockTable, open: &Open| {
        table
            .range_held(
                &open.key,
                1,
                RangeKind::Read,
                range(0, LockRange::TO_END),
                Some(&open.host),
            )
            .unwrap()
    };
    let elsewhere = |start, end| {
        Some(HeldRange {
            holder: RangeHolder::Elsewhere,
            kind: RangeKind::Write,
            range: range(start, end),
        })
    };
    assert_eq!(held(&two, &second), elsewhere(10, 19));
    assert_eq!(held(&one, &first), elsewhere(30, 39));
    // another open of the file in an instance does not find its own locks
    let third = bed.open("lock");
    assert_eq!(held(&two, &third), elsewhere(10, 19));
    one.release_process(1);
    assert_eq!(held(&two, &third), None);
}

#[test]
fn the_locks_of_a_reader_stay_when_a_writer_of_the_same_instance_comes() {
    let bed = Bed::new();
    let (one, two) = (FileLockTable::new(), FileLockTable::new());
    let (reader, writer) = (bed.open_to_read("lock"), bed.open("lock"));
    let from_there = bed.open("lock");

    assert_eq!(reader.range(&one, 1, READ, range(0, 9)), Ok(()));
    assert_eq!(from_there.range(&two, 1, WRITE, range(20, 29)), Ok(()));
    // the same program turns a part of its lock into one to write
    assert_eq!(writer.range(&one, 1, WRITE, range(0, 1)), Ok(()));
    assert_eq!(writer.range(&one, 2, WRITE, range(10, 11)), Ok(()));
    assert_eq!(
        writer.range(&one, 2, WRITE, range(20, 20)),
        Err(Errno::Again)
    );
    for taken in [0, 5, 10] {
        assert_eq!(
            from_there.range(&two, 1, WRITE, range(taken, taken)),
            Err(Errno::Again),
            "byte {taken}"
        );
    }
    assert_eq!(from_there.range(&two, 1, READ, range(5, 5)), Ok(()));
    assert_eq!(reader.range(&one, 1, None, LockRange::WHOLE), Ok(()));
    assert_eq!(from_there.range(&two, 1, WRITE, range(0, 9)), Ok(()));
}

#[test]
fn a_lock_without_the_host_holds_nobody_up_there() {
    let bed = Bed::new();
    let (one, two) = (FileLockTable::new(), FileLockTable::new());
    let (first, second) = (bed.open("lock"), bed.open("lock"));

    // as for a folder that is mounted read-only
    let own = one.flock_try(&first.key, 1, FlockKind::Exclusive, None);
    assert_eq!(own, Ok(()));
    let own = one.range_try(&first.key, 1, WRITE, LockRange::WHOLE, None, None);
    assert_eq!(own, Ok(()));
    assert_eq!(second.flock(&two, 1, FlockKind::Exclusive), Ok(()));
    two.flock_unlock(&second.key, 1);
    assert_eq!(second.range(&two, 1, WRITE, LockRange::WHOLE), Ok(()));
}

#[test]
fn who_waits_for_another_instance_gets_the_lock_soon_after_it_is_free() {
    let bed = Bed::new();
    let (one, two) = (Arc::new(FileLockTable::new()), FileLockTable::new());
    let (first, second) = (bed.open("lock"), bed.open("lock"));

    assert_eq!(second.flock(&two, 1, FlockKind::Exclusive), Ok(()));
    let ranges = bed.open("ranges");
    let ranges_there = bed.open("ranges");
    assert_eq!(ranges_there.range(&two, 1, WRITE, range(0, 0)), Ok(()));

    let wait = async {
        let flock = one.flock_wait(
            &first.key,
            1,
            FlockKind::Shared,
            Some(first.host.clone()),
            bed.tasks(),
        );
        let range = one.range_wait(
            &ranges.key,
            1,
            RangeKind::Read,
            range(0, 0),
            None,
            Some(ranges.host.clone()),
            bed.tasks(),
        );
        let give_back = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(one.record_count(), 0);
            let free = Instant::now();
            two.flock_unlock(&second.key, 1);
            two.release_process(1);
            free
        };
        let (flock, range, free) = futures::join!(flock, range, give_back);
        assert_eq!((flock, range), (Ok(()), Ok(())));
        free.elapsed()
    };
    let late = bed
        .runtime
        .block_on(async { tokio::time::timeout(Duration::from_secs(20), wait).await })
        .expect("the locks are free");
    assert!(late < Duration::from_secs(2), "{late:?}");
    assert_eq!(one.lock_state().waiters.len(), 0);

    // and a wait that is given up leaves nothing behind
    let given_up = one.flock_wait(
        &first.key,
        2,
        FlockKind::Exclusive,
        Some(first.host.clone()),
        bed.tasks(),
    );
    let result = bed
        .runtime
        .block_on(async { tokio::time::timeout(Duration::from_millis(50), given_up).await });
    assert!(result.is_err());
    assert_eq!(one.lock_state().waiters.len(), 0);
    one.flock_unlock(&first.key, 1);
    assert_eq!(second.flock(&two, 1, FlockKind::Exclusive), Ok(()));
}

/// Counts how often the future in it is polled.
struct Counted<'a, F>(Pin<&'a mut F>, &'a mut usize);

impl<F: Future> Future for Counted<'_, F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        *self.1 += 1;
        self.0.as_mut().poll(cx)
    }
}

#[test]
fn who_waits_for_another_instance_looks_again_after_pauses_only() {
    let bed = Bed::new();
    let (one, two) = (Arc::new(FileLockTable::new()), FileLockTable::new());
    let (first, second) = (bed.open("lock"), bed.open("lock"));
    assert_eq!(second.flock(&two, 1, FlockKind::Exclusive), Ok(()));

    let host = Some(first.host.clone());
    let mut wait = one.flock_wait(&first.key, 1, FlockKind::Shared, host, bed.tasks());
    let (mut polls, begin) = (0, Instant::now());
    let result = bed.runtime.block_on(async {
        let wait = Counted(Pin::new(&mut wait), &mut polls);
        tokio::time::timeout(Duration::from_millis(400), wait).await
    });
    assert!(result.is_err());
    // each pause gives at most two polls: its end, and the timer of the test
    let most = 2 * (begin.elapsed().as_millis() / LONGEST_PAUSE.as_millis()) as usize + 20;
    assert!((5..most).contains(&polls), "{polls} polls, {most}");
}

#[test]
fn a_timer_that_gives_no_pause_keeps_nobody_in_the_wait() {
    let bed = Bed::new();
    let (one, two) = (Arc::new(FileLockTable::new()), FileLockTable::new());
    let (first, second) = (bed.open("lock"), bed.open("lock"));
    assert_eq!(second.flock(&two, 1, FlockKind::Exclusive), Ok(()));

    // the timers of a runtime that has ended are over at once
    let ended = tokio::runtime::Runtime::new().unwrap();
    let tasks: Arc<dyn VirtualTaskManager> =
        Arc::new(TokioTaskManager::new(ended.handle().clone()));
    ended.shutdown_background();
    let host = Some(first.host.clone());
    let mut wait = one.flock_wait(&first.key, 1, FlockKind::Shared, host, tasks);
    let (done, is_done) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut cx = Context::from_waker(Waker::noop());
        let polls = [(); 3].map(|()| Pin::new(&mut wait).poll(&mut cx));
        done.send(polls).unwrap();
    });
    let polls = is_done.recv_timeout(Duration::from_secs(20));
    assert_eq!(polls, Ok([Poll::Pending; 3]));
}

/// Threads in two instances, each a program of its own, add one to a number in a file. One
/// that has the lock while another has it too loses a change.
#[test]
fn many_threads_in_two_instances_lose_no_change() {
    const THREADS: u32 = 4;
    const ROUNDS: u64 = 500;

    let bed = Bed::new();
    let tables = [(); 2].map(|()| Arc::new(FileLockTable::new()));
    for flock in [true, false] {
        let name = if flock { "whole" } else { "range" };
        bed.open(name);
        let path = bed.root.join(name);
        std::fs::write(&path, "0").unwrap();
        std::thread::scope(|scope| {
            for table in &tables {
                for thread in 1..=THREADS {
                    let (bed, path) = (&bed, &path);
                    scope.spawn(move || {
                        let open = bed.open(name);
                        let host = Some(open.host.clone());
                        for _ in 0..ROUNDS {
                            let (host, tasks) = (host.clone(), bed.tasks());
                            let got = futures::executor::block_on(if flock {
                                let kind = FlockKind::Exclusive;
                                table.flock_wait(&open.key, thread.into(), kind, host, tasks)
                            } else {
                                let (kind, range) = (RangeKind::Write, range(3, 5));
                                table.range_wait(&open.key, thread, kind, range, None, host, tasks)
                            });
                            assert_eq!(got, Ok(()));
                            let number: u64 =
                                std::fs::read_to_string(path).unwrap().parse().unwrap();
                            std::fs::write(path, (number + 1).to_string()).unwrap();
                            if flock {
                                table.flock_unlock(&open.key, thread.into());
                            } else {
                                assert_eq!(
                                    open.range(table, thread, None, LockRange::WHOLE),
                                    Ok(())
                                );
                            }
                        }
                    });
                }
            }
        });
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            (2 * u64::from(THREADS) * ROUNDS).to_string(),
            "{name}"
        );
        assert!(tables.iter().all(|table| table.record_count() == 0));
    }
}

/// xorshift, so that a run can be repeated.
struct Dice(u64);

impl Dice {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % limit
    }
}

/// Programs in three instances get the answers that they would get as programs of one: that
/// one table, which has nothing to do with the host, says what is right.
#[test]
fn programs_in_several_instances_get_the_answers_of_programs_in_one() {
    const INSTANCES: usize = 3;
    const PROGRAMS: u64 = 3;
    const BYTES: u64 = 12;

    let bed = Bed::new();
    let judge = FileLockTable::new();
    let tables: Vec<FileLockTable> = (0..INSTANCES).map(|_| FileLockTable::new()).collect();
    let open = |name: &str| -> Vec<Vec<Open>> {
        (0..INSTANCES)
            .map(|_| (0..PROGRAMS).map(|_| bed.open(name)).collect())
            .collect()
    };
    let (ranges, whole) = (open("ranges"), open("whole"));

    let mut dice = Dice(0x9e37_79b9_7f4a_7c15);
    let (mut granted, mut refused) = (0, 0);
    for step in 0..40_000 {
        let instance = dice.below(INSTANCES as u64) as usize;
        let program = dice.below(PROGRAMS);
        let table = &tables[instance];
        // its number among the programs of all instances
        let of_all = instance as u64 * PROGRAMS + program + 1;
        let start = dice.below(BYTES) as i64;
        let end = match dice.below(8) {
            0 => LockRange::TO_END,
            _ => start + dice.below(BYTES) as i64,
        };
        let range = range(start, end);
        let (pid, pid_of_all) = (program as LockPid + 1, of_all as LockPid);

        let (answer, right) = match dice.below(12) {
            0 => {
                table.release_process(pid);
                judge.release_process(pid_of_all);
                (Ok(()), Ok(()))
            }
            1..=6 => {
                let kind = match dice.below(3) {
                    0 => None,
                    1 => READ,
                    _ => WRITE,
                };
                let open = &ranges[instance][program as usize];
                (
                    open.range(table, pid, kind, range),
                    judge.range_try(&open.key, pid_of_all, kind, range, None, None),
                )
            }
            7 => {
                let open = &ranges[instance][program as usize];
                let kind = RangeKind::Write;
                let held = table
                    .range_held(&open.key, pid, kind, range, Some(&open.host))
                    .unwrap();
                let right = judge
                    .range_held(&open.key, pid_of_all, kind, range, None)
                    .unwrap();
                assert_eq!(held.is_some(), right.is_some(), "step {step}: {range:?}");
                (Ok(()), Ok(()))
            }
            8 | 9 => {
                let open = &whole[instance][program as usize];
                table.flock_unlock(&open.key, of_all);
                judge.flock_unlock(&open.key, of_all);
                (Ok(()), Ok(()))
            }
            _ => {
                let open = &whole[instance][program as usize];
                let kind = match dice.below(3) {
                    0 => FlockKind::Exclusive,
                    _ => FlockKind::Shared,
                };
                (
                    open.flock(table, of_all, kind),
                    judge.flock_try(&open.key, of_all, kind, None),
                )
            }
        };
        assert_eq!(answer, right, "step {step}, program {of_all}, {range:?}");
        match answer {
            Ok(()) => granted += 1,
            Err(_) => refused += 1,
        }
    }
    assert!(granted > 5_000 && refused > 5_000, "{granted} {refused}");

    // and the host has nothing left when the programs have nothing
    for (instance, table) in tables.iter().enumerate() {
        for program in 0..PROGRAMS {
            table.release_process(program as LockPid + 1);
            let of_all = instance as u64 * PROGRAMS + program + 1;
            table.flock_unlock(&whole[instance][program as usize].key, of_all);
        }
        assert_eq!(table.record_count(), 0);
    }
    let stranger = FileLockTable::new();
    let ranges = bed.open("ranges");
    assert_eq!(ranges.range(&stranger, 1, WRITE, LockRange::WHOLE), Ok(()));
    let whole = bed.open("whole");
    assert_eq!(whole.flock(&stranger, 1, FlockKind::Exclusive), Ok(()));
}

#[test]
fn what_is_not_covered_is_found() {
    let lock = |start, end| RangeLock {
        pid: 1,
        kind: RangeKind::Read,
        range: range(start, end),
    };
    let max = LockRange::TO_END;
    assert_eq!(uncovered(&[range(0, 9)], &[]), [range(0, 9)]);
    assert_eq!(uncovered(&[range(0, 9)], &[lock(0, max)]), []);
    assert_eq!(
        uncovered(
            &[range(0, 9), range(20, max)],
            &[lock(30, 40), lock(3, 4), lock(4, 6), lock(8, 25)]
        ),
        [range(0, 2), range(7, 7), range(26, 29), range(41, max)]
    );
    assert_eq!(
        uncovered(&[range(max, max)], &[lock(0, max - 1)]),
        [range(max, max)]
    );
}
