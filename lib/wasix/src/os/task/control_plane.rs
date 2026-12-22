use std::{
    collections::HashMap,
    sync::{
        Arc, RwLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use super::file_locks::FileLockTable;
use crate::{WasiProcess, WasiProcessId};
use wasmer_types::ModuleHash;

#[derive(Debug, Clone)]
pub struct WasiControlPlane {
    state: Arc<State>,
}

#[derive(Debug, Clone)]
pub struct WasiControlPlaneHandle {
    inner: std::sync::Weak<State>,
}

impl WasiControlPlaneHandle {
    fn new(inner: &Arc<State>) -> Self {
        Self {
            inner: Arc::downgrade(inner),
        }
    }

    pub fn upgrade(&self) -> Option<WasiControlPlane> {
        self.inner.upgrade().map(|state| WasiControlPlane { state })
    }

    pub fn must_upgrade(&self) -> WasiControlPlane {
        let state = self.inner.upgrade().expect("control plane unavailable");
        WasiControlPlane { state }
    }
}

#[derive(Debug, Clone)]
pub struct ControlPlaneConfig {
    /// Total number of tasks (processes + threads) that can be spawned.
    pub max_task_count: Option<usize>,
    /// Flag that indicates if asynchronous threading is enables (opt-in)
    pub enable_asynchronous_threading: bool,
    /// Enables an exponential backoff of the process CPU usage when there
    /// are no active run tokens (when set holds the maximum amount of
    /// time that it will pause the CPU)
    /// (default = off)
    pub enable_exponential_cpu_backoff: Option<Duration>,
}

impl ControlPlaneConfig {
    pub fn new() -> Self {
        Self {
            max_task_count: None,
            enable_asynchronous_threading: false,
            enable_exponential_cpu_backoff: None,
        }
    }
}

impl Default for ControlPlaneConfig {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug)]
struct State {
    config: ControlPlaneConfig,

    /// Total number of active tasks (threads) across all processes.
    task_count: Arc<AtomicUsize>,

    /// The listening AF_UNIX sockets of every process of this engine, by name.
    unix_sockets: Arc<virtual_net::unix::UnixSocketRegistry>,
    /// Advisory file locks (flock, fcntl record locks) of every process of
    /// this instance.
    file_locks: Arc<FileLockTable>,

    /// System V shared memory: the processes of this control plane share
    /// its keys, as the processes of one machine do.
    sysv_shm: Arc<crate::state::sysv_shm::SysvShm>,
    /// The futex waiters of files that are mapped shared.
    file_futexes: crate::state::file_futexes::FileFutexes,

    /// Mutable state.
    mutable: RwLock<MutableState>,
}

#[derive(Debug)]
struct MutableState {
    /// Seed used to generate process ID's
    process_seed: u32,
    /// The processes running on this machine
    processes: HashMap<WasiProcessId, WasiProcess>,
    // TODO: keep a queue of terminated process ids for id reuse.
}

impl WasiControlPlane {
    pub fn new(config: ControlPlaneConfig) -> Self {
        Self {
            state: Arc::new(State {
                config,
                task_count: Arc::new(AtomicUsize::new(0)),
                unix_sockets: virtual_net::unix::UnixSocketRegistry::new(),
                file_locks: Arc::new(FileLockTable::new()),
                sysv_shm: crate::state::sysv_shm::SysvShm::new(Default::default()),
                file_futexes: Default::default(),
                mutable: RwLock::new(MutableState {
                    process_seed: 0,
                    processes: Default::default(),
                }),
            }),
        }
    }

    pub fn handle(&self) -> WasiControlPlaneHandle {
        WasiControlPlaneHandle::new(&self.state)
    }

    /// Get the current count of active tasks (threads).
    fn active_task_count(&self) -> usize {
        self.state.task_count.load(Ordering::SeqCst)
    }

    /// The advisory file lock table that all processes of this instance share.
    pub(crate) fn file_locks(&self) -> &Arc<FileLockTable> {
        &self.state.file_locks
    }

    /// Returns the configuration for this control plane
    pub(crate) fn config(&self) -> &ControlPlaneConfig {
        &self.state.config
    }

    /// The AF_UNIX listeners shared by the processes of this engine.
    pub(crate) fn unix_sockets(&self) -> &Arc<virtual_net::unix::UnixSocketRegistry> {
        &self.state.unix_sockets
    }

    /// The futex waiters of the files that programs of this control plane
    /// map shared.
    pub(crate) fn file_futexes(&self) -> &crate::state::file_futexes::FileFutexes {
        &self.state.file_futexes
    }

    /// The System V shared memory of this control plane.
    pub(crate) fn sysv_shm(&self) -> &Arc<crate::state::sysv_shm::SysvShm> {
        &self.state.sysv_shm
    }

    /// Register a new task.
    ///
    // Currently just increments the task counter.
    pub(crate) fn register_task(&self) -> Result<TaskCountGuard, ControlPlaneError> {
        let count = self.state.task_count.fetch_add(1, Ordering::SeqCst);
        if let Some(max) = self.state.config.max_task_count
            && count >= max
        {
            self.state.task_count.fetch_sub(1, Ordering::SeqCst);
            return Err(ControlPlaneError::TaskLimitReached { max });
        }
        Ok(TaskCountGuard(self.state.task_count.clone()))
    }

    /// Creates a new process
    // FIXME: De-register terminated processes!
    // Currently they just accumulate.
    pub fn new_process(&self, module_hash: ModuleHash) -> Result<WasiProcess, ControlPlaneError> {
        if let Some(max) = self.state.config.max_task_count
            && self.active_task_count() >= max
        {
            // NOTE: task count is not incremented here, only when new threads are spawned.
            // A process will always have a main thread.
            return Err(ControlPlaneError::TaskLimitReached { max });
        }

        // Create the process first to do all the allocations before locking.
        let mut proc = WasiProcess::new(WasiProcessId::from(0), module_hash, self.handle());

        let mut mutable = self.state.mutable.write().unwrap();

        let pid = mutable.next_process_id()?;
        proc.set_pid(pid);
        mutable.processes.insert(pid, proc.clone());
        Ok(proc)
    }

    /// Generates a new process ID
    pub fn generate_id(&self) -> Result<WasiProcessId, ControlPlaneError> {
        let mut mutable = self.state.mutable.write().unwrap();
        mutable.next_process_id()
    }

    /// The processes of the instance that still run, in pid order.
    pub fn live_processes(&self) -> Vec<WasiProcess> {
        let mut procs: Vec<_> = self
            .state
            .mutable
            .read()
            .unwrap()
            .processes
            .values()
            .filter(|p| p.is_alive())
            .cloned()
            .collect();
        procs.sort_by_key(|p| p.pid().raw());
        procs
    }

    /// Whether `pid` names a process that runs, or one that ended and its
    /// parent, still running, has not waited for yet (a zombie). A process
    /// that ended and was waited for, or whose parent ended, is gone.
    pub fn process_exists(&self, pid: WasiProcessId) -> bool {
        let Some(process) = self.get_process(pid) else {
            return false;
        };
        process.is_alive()
            || self
                .live_processes()
                .iter()
                .any(|parent| parent.lock().children.iter().any(|c| c.pid() == pid))
    }

    /// The running members of process group `pgid`.
    pub fn group_members(&self, pgid: WasiProcessId) -> Vec<WasiProcess> {
        self.live_processes()
            .into_iter()
            .filter(|p| p.group_and_session().0 == pgid)
            .collect()
    }

    /// Gets a reference to a running process
    pub fn get_process(&self, pid: WasiProcessId) -> Option<WasiProcess> {
        self.state
            .mutable
            .read()
            .unwrap()
            .processes
            .get(&pid)
            .cloned()
    }
}

impl MutableState {
    fn next_process_id(&mut self) -> Result<WasiProcessId, ControlPlaneError> {
        // TODO: reuse terminated ids, handle wrap-around, ...
        let id = self.process_seed.checked_add(1).ok_or({
            ControlPlaneError::TaskLimitReached {
                max: u32::MAX as usize,
            }
        })?;
        self.process_seed = id;
        Ok(WasiProcessId::from(id))
    }
}

impl Default for WasiControlPlane {
    fn default() -> Self {
        let config = ControlPlaneConfig::default();
        Self::new(config)
    }
}

/// Guard that ensures the [`WasiControlPlane`] task counter is decremented when dropped.
#[derive(Debug)]
pub struct TaskCountGuard(Arc<AtomicUsize>);

impl Drop for TaskCountGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(thiserror::Error, PartialEq, Eq, Clone, Debug)]
pub enum ControlPlaneError {
    /// The maximum number of execution tasks has been reached.
    #[error("The maximum number of execution tasks has been reached ({max})")]
    TaskLimitReached {
        /// The maximum number of tasks.
        max: usize,
    },
}

#[cfg(test)]
mod tests {
    use wasmer_wasix_types::wasix::ThreadStartType;

    use crate::os::task::thread::WasiMemoryLayout;

    use super::*;

    /// A guest thread whose host side panics (a panic injected while the
    /// thread handle is alive) finishes with an error, not with success: the
    /// process must not end with exit code 0 after a host panic.
    #[test]
    fn a_thread_whose_host_side_panics_does_not_finish_with_success() {
        let p = WasiControlPlane::new(ControlPlaneConfig {
            max_task_count: None,
            enable_asynchronous_threading: false,
            enable_exponential_cpu_backoff: None,
        });
        let process = p.new_process(ModuleHash::random()).unwrap();
        let handle = process
            .new_thread(WasiMemoryLayout::default(), ThreadStartType::MainThread)
            .unwrap();
        let thread = handle.as_thread();

        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _handle = handle;
            panic!("injected host panic");
        }));
        assert!(unwound.is_err());
        let status = thread.try_join().expect("the thread is finished");
        assert!(status.is_err(), "status after a host panic: {status:?}");

        // without a panic the dropped handle still means success
        let handle = process
            .new_thread(
                WasiMemoryLayout::default(),
                ThreadStartType::ThreadSpawn { start_ptr: 0 },
            )
            .unwrap();
        let thread = handle.as_thread();
        drop(handle);
        assert!(matches!(thread.try_join(), Some(Ok(_))));
    }

    /// A host panic on a thread other than main ends the whole process: main
    /// may wait for that thread forever, so it finishes with an error and gets
    /// SIGKILL, and the process no longer reads as running.
    #[test]
    fn a_host_panic_on_another_thread_ends_the_whole_process() {
        use wasmer_wasix_types::types::Signal;

        let p = WasiControlPlane::new(ControlPlaneConfig {
            max_task_count: None,
            enable_asynchronous_threading: false,
            enable_exponential_cpu_backoff: None,
        });
        let process = p.new_process(ModuleHash::random()).unwrap();
        let main = process
            .new_thread(WasiMemoryLayout::default(), ThreadStartType::MainThread)
            .unwrap();
        let worker = process
            .new_thread(
                WasiMemoryLayout::default(),
                ThreadStartType::ThreadSpawn { start_ptr: 0 },
            )
            .unwrap();
        assert!(process.try_join().is_none());

        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _worker = worker;
            panic!("injected host panic");
        }));
        assert!(unwound.is_err());

        let main_status = main.try_join().expect("main is finished");
        assert!(main_status.is_err(), "main after a host panic: {main_status:?}");
        assert!(main.has_signal(&[Signal::Sigkill]));
        let process_status = process.try_join().expect("the process is finished");
        assert!(
            process_status.is_err(),
            "process after a host panic: {process_status:?}"
        );

        // main's own handle still drops cleanly afterwards
        drop(main);
        assert_eq!(process.active_threads(), 0);
    }

    /// An interval timer that expires raises its signal in the process's own
    /// threads while it is the timer that was set last; a one-shot timer ends
    /// after one signal, and a timer of a process without threads ends.
    #[test]
    fn an_expired_interval_timer_signals_the_threads_of_its_process() {
        use std::time::Duration;
        use wasmer_wasix_types::types::Signal;

        use crate::os::task::{process::raise_signal_interval, signal::WasiSignalInterval};

        let p = WasiControlPlane::new(ControlPlaneConfig {
            max_task_count: None,
            enable_asynchronous_threading: false,
            enable_exponential_cpu_backoff: None,
        });
        let process = p.new_process(ModuleHash::random()).unwrap();
        let set = |generation: u64, repeat: bool| {
            process.inner.0.lock().unwrap().signal_intervals.insert(
                Signal::Sigalrm,
                WasiSignalInterval {
                    signal: Signal::Sigalrm,
                    interval: Duration::from_millis(1),
                    repeat,
                    generation,
                    stop: tokio::sync::oneshot::channel().0,
                },
            );
        };

        // no threads: the timer ends without a signal
        set(1, true);
        assert!(!raise_signal_interval(&process.inner, Signal::Sigalrm, 1));
        assert!(process.inner.0.lock().unwrap().signal_intervals.is_empty());

        let main = process
            .new_thread(WasiMemoryLayout::default(), ThreadStartType::MainThread)
            .unwrap();
        set(2, true);
        assert!(raise_signal_interval(&process.inner, Signal::Sigalrm, 2));
        assert_eq!(main.as_thread().pop_signals(), vec![Signal::Sigalrm]);

        // set again: the task of generation 2 ends without a signal
        set(3, true);
        assert!(!raise_signal_interval(&process.inner, Signal::Sigalrm, 2));
        assert!(main.as_thread().pop_signals().is_empty());

        // a one-shot timer raises once and is gone
        set(4, false);
        assert!(!raise_signal_interval(&process.inner, Signal::Sigalrm, 4));
        assert_eq!(main.as_thread().pop_signals(), vec![Signal::Sigalrm]);
        assert!(process.inner.0.lock().unwrap().signal_intervals.is_empty());
    }

    /// A timer that wakes late keeps its rate: the next tick is due one
    /// interval after the last due time, and ticks it fell behind on by more
    /// than one period are skipped, not fired in a burst.
    #[test]
    fn a_late_timer_keeps_its_rate_and_skips_missed_ticks() {
        use crate::os::task::signal::next_signal_tick;

        let (start, interval) = (1_000, 10);
        // on time, or late by less than one period: the next tick
        assert_eq!(next_signal_tick(start, interval, 1, 1_010), 2);
        assert_eq!(next_signal_tick(start, interval, 1, 1_019), 2);
        assert_eq!(next_signal_tick(start, interval, 7, 1_075), 8);
        // tick 2 (due at 1_020) is already past: skip to tick 3
        assert_eq!(next_signal_tick(start, interval, 1, 1_020), 3);
        // 3.5 periods behind: ticks 2 to 4 are skipped, tick 5 is next
        assert_eq!(next_signal_tick(start, interval, 1, 1_045), 5);
        // the tick that comes back is always still ahead of `now`
        for now in 1_010..1_200 {
            let next = next_signal_tick(start, interval, 1, now);
            assert!(start + next * interval > now);
            assert!(next == 2 || start + (next - 1) * interval <= now);
        }
    }

    /// Setting a timer again, stopping it, and the end of its process each
    /// end the old host task at once, so a signal has at most one live task.
    #[cfg(feature = "sys-thread")]
    #[test]
    fn a_timer_set_again_stopped_or_ended_leaves_no_old_task_asleep() {
        use std::time::{Duration, Instant};
        use wasmer_wasix_types::{
            types::Signal,
            wasi::{Errno, ExitCode},
        };

        use crate::{VirtualTaskManager, runtime::task_manager::tokio::TokioTaskManager};

        let rt = tokio::runtime::Runtime::new().unwrap();
        let tasks: Arc<dyn VirtualTaskManager> =
            Arc::new(TokioTaskManager::new(rt.handle().clone()));
        // Each live timer task holds one clone of `tasks`
        let live_tasks_become = |expected: usize| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let live = Arc::strong_count(&tasks) - 1;
                if live == expected {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "{live} timer tasks alive, expected {expected}"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        };

        let p = WasiControlPlane::new(ControlPlaneConfig {
            max_task_count: None,
            enable_asynchronous_threading: false,
            enable_exponential_cpu_backoff: None,
        });
        let process = p.new_process(ModuleHash::random()).unwrap();
        let hour = Some(Duration::from_secs(3600));

        process.signal_interval(Signal::Sigalrm, hour, true, &tasks);
        live_tasks_become(1);
        for _ in 0..10 {
            process.signal_interval(Signal::Sigalrm, hour, true, &tasks);
        }
        live_tasks_become(1);

        // another signal's timer has a task of its own
        process.signal_interval(Signal::Sigvtalrm, hour, true, &tasks);
        live_tasks_become(2);

        process.signal_interval(Signal::Sigalrm, None, true, &tasks);
        live_tasks_become(1);

        process.terminate(ExitCode::from(Errno::Success));
        live_tasks_become(0);
        assert!(process.inner.0.lock().unwrap().signal_intervals.is_empty());
    }

    /// A child that ends tells its parent once, by SIGCHLD to the main thread, if
    /// the program there can take it; and it knows who its parent is.
    #[test]
    fn a_child_that_ends_tells_its_parent() {
        use wasmer_wasix_types::{types::Signal, wasi::ExitCode};

        for takes_sigchld in [true, false] {
            let plane = WasiControlPlane::new(ControlPlaneConfig {
                max_task_count: None,
                enable_asynchronous_threading: false,
                enable_exponential_cpu_backoff: None,
            });
            let start = || {
                let process = plane.new_process(ModuleHash::random()).unwrap();
                let main = process
                    .new_thread(WasiMemoryLayout::default(), ThreadStartType::MainThread)
                    .unwrap();
                (process, main)
            };
            let (parent, parent_main) = start();
            let (child, _child_main) = start();
            assert_eq!(child.ppid().raw(), 0);
            child.lock().parent = Some(parent.pid());
            parent.lock().takes_sigchld = takes_sigchld;
            assert_eq!(child.ppid(), parent.pid());

            child.terminate(ExitCode::from(3u16));
            child.terminate(ExitCode::from(3u16));
            let told = parent_main.as_thread().pop_signals();
            let sigchld = told.iter().filter(|s| **s == Signal::Sigchld).count();
            assert_eq!(sigchld, usize::from(takes_sigchld));

            // a program that takes the place of the parent starts without it
            parent_main.as_thread().signal(Signal::Sigchld);
            parent_main.as_thread().signal(Signal::Sigterm);
            parent.lock().refuse_sigchld();
            assert_eq!(parent_main.as_thread().pop_signals(), [Signal::Sigterm]);
        }
    }

    /// Simple test to ensure task limits are respected.
    #[test]
    fn test_control_plane_task_limits() {
        let p = WasiControlPlane::new(ControlPlaneConfig {
            max_task_count: Some(2),
            enable_asynchronous_threading: false,
            enable_exponential_cpu_backoff: None,
        });

        let layout = WasiMemoryLayout::default();
        let p1 = p.new_process(ModuleHash::random()).unwrap();
        let spawn = || {
            p1.new_thread(
                layout.clone(),
                ThreadStartType::ThreadSpawn { start_ptr: 0 },
            )
        };

        let t1 = p1
            .new_thread(layout.clone(), ThreadStartType::MainThread)
            .unwrap();
        let _t2 = spawn().unwrap();

        // The limit is inclusive: the third task has to be refused, not the fourth.
        assert_eq!(
            spawn().unwrap_err(),
            ControlPlaneError::TaskLimitReached { max: 2 }
        );
        assert_eq!(
            p.new_process(ModuleHash::random()).unwrap_err(),
            ControlPlaneError::TaskLimitReached { max: 2 }
        );

        // Dropping a task has to hand its slot back.
        drop(t1);
        let _t3 = spawn().unwrap();
        assert_eq!(
            p.new_process(ModuleHash::random()).unwrap_err(),
            ControlPlaneError::TaskLimitReached { max: 2 }
        );
    }

    /// Simple test to ensure task limits are respected and that thread drop guards work.
    #[test]
    fn test_control_plane_task_limits_with_dropped_threads() {
        let p = WasiControlPlane::new(ControlPlaneConfig {
            max_task_count: Some(2),
            enable_asynchronous_threading: false,
            enable_exponential_cpu_backoff: None,
        });

        let p1 = p.new_process(ModuleHash::random()).unwrap();

        for _ in 0..10 {
            let _thread = p1
                .new_thread(WasiMemoryLayout::default(), ThreadStartType::MainThread)
                .unwrap();
        }

        let _t1 = p1
            .new_thread(WasiMemoryLayout::default(), ThreadStartType::MainThread)
            .unwrap();
        let _t2 = p1
            .new_thread(WasiMemoryLayout::default(), ThreadStartType::MainThread)
            .unwrap();

        assert_eq!(
            p.new_process(ModuleHash::random()).unwrap_err(),
            ControlPlaneError::TaskLimitReached { max: 2 }
        );
    }
}
