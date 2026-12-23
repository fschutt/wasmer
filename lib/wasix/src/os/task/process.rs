use crate::{WasiEnv, WasiRuntimeError, journal::SnapshotTrigger};
#[cfg(feature = "journal")]
use crate::{WasiResult, journal::JournalEffector, syscalls::do_checkpoint_from_outside, unwind};
use serde::{Deserialize, Serialize};
#[cfg(feature = "journal")]
use std::collections::HashSet;
use std::{
    collections::HashMap,
    convert::TryInto,
    ops::Range,
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicU32, Ordering},
    },
    task::Waker,
    time::Duration,
};
use tracing::trace;
use wasmer::{FunctionEnvMut, MemoryOps};
use wasmer_types::ModuleHash;
use wasmer_wasix_types::{
    types::Signal,
    wasi::{Errno, ExitCode, Snapshot0Clockid},
    wasix::ThreadStartType,
};

use crate::{
    VirtualTaskManager, WasiThread, WasiThreadHandle, WasiThreadId,
    os::task::signal::{MIN_SIGNAL_INTERVAL, WasiSignalInterval, next_signal_tick},
    syscalls::platform_clock_time_get,
};

use super::{
    TaskStatus,
    backoff::WasiProcessCpuBackoff,
    control_plane::{ControlPlaneError, WasiControlPlaneHandle},
    signal::{SignalDeliveryError, SignalHandlerAbi},
    task_join_handle::OwnedTaskStatus,
    thread::WasiMemoryLayout,
};

/// Represents the ID of a sub-process
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct WasiProcessId(u32);

impl WasiProcessId {
    pub fn raw(&self) -> u32 {
        self.0
    }
}

impl From<i32> for WasiProcessId {
    fn from(id: i32) -> Self {
        Self(id as u32)
    }
}

impl From<WasiProcessId> for i32 {
    fn from(val: WasiProcessId) -> Self {
        val.0 as i32
    }
}

impl From<u32> for WasiProcessId {
    fn from(id: u32) -> Self {
        Self(id)
    }
}

impl From<WasiProcessId> for u32 {
    fn from(val: WasiProcessId) -> Self {
        val.0
    }
}

impl std::fmt::Display for WasiProcessId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::fmt::Debug for WasiProcessId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

pub type LockableWasiProcessInner = Arc<(Mutex<WasiProcessInner>, Condvar)>;

/// Represents a process running within the compute state
/// TODO: fields should be private and only accessed via methods.
#[derive(Debug, Clone)]
pub struct WasiProcess {
    /// Unique ID of this process
    pub(crate) pid: WasiProcessId,
    /// Hash of the module that this process is using
    pub(crate) module_hash: ModuleHash,
    /// The inner protected region of the process with a conditional
    /// variable that is used for coordination such as snapshots.
    pub(crate) inner: LockableWasiProcessInner,
    /// Reference back to the compute engine
    // TODO: remove this reference, access should happen via separate state instead
    // (we don't want cyclical references)
    pub(crate) compute: WasiControlPlaneHandle,
    /// Reference to the exit code for the main thread
    pub(crate) finished: Arc<OwnedTaskStatus>,
    /// Number of threads waiting for children to exit
    pub(crate) waiting: Arc<AtomicU32>,
    /// Number of tokens that are currently active and thus
    /// the exponential backoff of CPU is halted (as in CPU
    /// is allowed to run freely)
    pub(crate) cpu_run_tokens: Arc<AtomicU32>,
}

/// Represents a freeze of all threads to perform some action
/// on the total state-machine. This is normally done for
/// things like snapshots which require the memory to remain
/// stable while it performs a diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WasiProcessCheckpoint {
    /// No checkpoint will take place and the process
    /// should just execute as per normal
    Execute,
    /// The process needs to take a snapshot of the
    /// memory and state-machine
    Snapshot { trigger: SnapshotTrigger },
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MemorySnapshotRegion {
    pub start: u64,
    pub end: u64,
}

impl From<Range<u64>> for MemorySnapshotRegion {
    fn from(value: Range<u64>) -> Self {
        Self {
            start: value.start,
            end: value.end,
        }
    }
}

#[allow(clippy::from_over_into)]
impl Into<Range<u64>> for MemorySnapshotRegion {
    fn into(self) -> Range<u64> {
        self.start..self.end
    }
}

// TODO: fields should be private and only accessed via methods.
#[derive(Debug)]
pub struct WasiProcessInner {
    /// Unique ID of this process
    pub pid: WasiProcessId,
    /// Number of threads waiting for children to exit
    pub(crate) waiting: Arc<AtomicU32>,
    /// The threads that make up this process
    pub threads: HashMap<WasiThreadId, WasiThread>,
    /// Number of threads running for this process
    pub thread_count: u32,
    /// Signals that will be triggered at specific intervals
    pub signal_intervals: HashMap<Signal, WasiSignalInterval>,
    /// The generation of the last timer set in `signal_intervals`
    pub signal_interval_generation: u64,
    /// The process that made this one (fork, spawn); none for the first of an
    /// instance.
    pub parent: Option<WasiProcessId>,
    /// Whether the program can take SIGCHLD: its libc says so with the export
    /// [`SIGNAL_DEFAULTS_SAFE_EXPORT`](crate::syscalls::SIGNAL_DEFAULTS_SAFE_EXPORT)
    /// when it registers its signal callback.
    pub takes_sigchld: bool,
    /// Whether the parent has been told that this process ended.
    pub parent_told: bool,
    /// List of all the children spawned from this thread
    pub children: Vec<WasiProcess>,
    /// The process group, as Linux's pgid. The first process of an instance
    /// leads its group and session; fork and spawn inherit both.
    pub pgid: WasiProcessId,
    /// The session, as Linux's sid.
    pub sid: WasiProcessId,
    /// Whether the process has run exec since it was made: `setpgid` from
    /// its parent is then refused (EACCES), as on Linux.
    pub has_execd: bool,
    /// The real, effective and saved ids of the process: the same cell as its
    /// `WasiState::credentials`, set when the environment is made. Signals
    /// between processes check them.
    pub credentials: Option<Arc<Mutex<wasmer_wasix_types::wasi::Credentials>>>,
    /// Represents a checkpoint which blocks all the threads
    /// and then executes some maintenance action
    pub checkpoint: WasiProcessCheckpoint,
    /// If true then the journaling will be disabled after the
    /// next snapshot is taken
    pub disable_journaling_after_checkpoint: bool,
    /// If true then the process will stop running after the
    /// next snapshot is taken
    pub stop_running_after_checkpoint: bool,
    /// List of situations that the process will checkpoint on
    #[cfg(feature = "journal")]
    pub snapshot_on: HashSet<SnapshotTrigger>,
    /// Any wakers waiting on this process (for example for a checkpoint)
    pub wakers: Vec<Waker>,
    /// If true then the process has started cleaning up
    pub cleanup_started: bool,
    /// Shared process memory.
    pub memory: Option<MemoryOps>,
    /// Whether `memory` belongs to another process. A vfork child starts out
    /// on the memory of its parent until it runs a module of its own.
    pub memory_inherited: bool,
    /// The snapshot memory significantly reduce the amount of
    /// duplicate entries in the journal for memory that has not changed
    #[cfg(feature = "journal")]
    pub snapshot_memory_hash: HashMap<MemorySnapshotRegion, u64>,
    /// Represents all the backoff properties for this process
    /// which will be used to determine if the CPU should be
    /// throttled or not
    pub(super) backoff: WasiProcessCpuBackoff,
}

pub enum MaybeCheckpointResult<'a> {
    NotThisTime(FunctionEnvMut<'a, WasiEnv>),
    Unwinding,
}

impl WasiProcessInner {
    /// For a new program, until its libc says that it can take SIGCHLD: what the
    /// end of a child left for the program before it goes as well. By default
    /// that is ignored, so nothing is missed.
    pub(crate) fn refuse_sigchld(&mut self) {
        self.takes_sigchld = false;
        for thread in self.threads.values() {
            thread.discard_signal(Signal::Sigchld);
        }
    }

    /// Checkpoints the process which will cause all other threads to
    /// pause and for the thread and memory state to be saved
    #[cfg(feature = "journal")]
    pub fn checkpoint<M: wasmer_types::MemorySize>(
        inner: LockableWasiProcessInner,
        ctx: FunctionEnvMut<'_, WasiEnv>,
        for_what: WasiProcessCheckpoint,
    ) -> WasiResult<MaybeCheckpointResult<'_>> {
        // Set the checkpoint flag and then enter the normal processing loop
        {
            let mut guard = inner.0.lock().unwrap();
            guard.checkpoint = for_what;
            for waker in guard.wakers.drain(..) {
                waker.wake();
            }
            inner.1.notify_all();
        }

        Self::maybe_checkpoint::<M>(inner, ctx)
    }

    /// If a checkpoint has been started this will block the current process
    /// until the checkpoint operation has completed
    #[cfg(feature = "journal")]
    pub fn maybe_checkpoint<M: wasmer_types::MemorySize>(
        inner: LockableWasiProcessInner,
        ctx: FunctionEnvMut<'_, WasiEnv>,
    ) -> WasiResult<MaybeCheckpointResult<'_>> {
        // Enter the lock which will determine if we are in a checkpoint or not

        use bytes::Bytes;
        use wasmer::AsStoreMut;
        use wasmer_asyncify::OnCalledAction;

        use crate::{WasiError, os::task::thread::RewindResultType, rewind_ext};
        let guard = inner.0.lock().unwrap();
        if guard.checkpoint == WasiProcessCheckpoint::Execute {
            // No checkpoint so just carry on
            return Ok(Ok(MaybeCheckpointResult::NotThisTime(ctx)));
        }
        trace!("checkpoint capture");
        drop(guard);

        // Perform the unwind action
        let thread_layout = ctx.data().thread.memory_layout().clone();
        unwind::<M, _>(ctx, move |mut ctx, memory_stack, rewind_stack| {
            // Grab all the globals and serialize them
            let store_data = crate::utils::store::capture_store_snapshot(&mut ctx.as_store_mut())
                .serialize()
                .unwrap();
            let memory_stack = memory_stack.freeze();
            let rewind_stack = rewind_stack.freeze();
            let store_data = Bytes::from(store_data);

            tracing::debug!(
                "stack snapshot unwind (memory_stack={}, rewind_stack={}, store_data={})",
                memory_stack.len(),
                rewind_stack.len(),
                store_data.len(),
            );

            // Write our thread state to the snapshot
            let thread_start = ctx.data().thread.thread_start_type();
            let tid = ctx.data().thread.tid();
            if let Err(err) = JournalEffector::save_thread_state::<M>(
                &mut ctx,
                tid,
                memory_stack.clone(),
                rewind_stack.clone(),
                store_data.clone(),
                thread_start,
                thread_layout,
            ) {
                return OnCalledAction::Trap(err.into());
            }

            let mut guard = inner.0.lock().unwrap();

            // Wait for the checkpoint to finish (or if we are the last thread
            // to freeze then we have to execute the checksum operation)
            loop {
                if let WasiProcessCheckpoint::Snapshot { trigger } = guard.checkpoint {
                    ctx.data().thread.set_checkpointing(true);

                    // Now if we are the last thread we also write the memory
                    let is_last_thread = guard
                        .threads
                        .values()
                        .all(|t| t.is_check_pointing() || t.is_deep_sleeping());
                    if is_last_thread {
                        if let Err(err) =
                            JournalEffector::save_memory_and_snapshot(&mut ctx, &mut guard, trigger)
                        {
                            inner.1.notify_all();
                            return OnCalledAction::Trap(err.into());
                        }

                        // Clear the checkpointing flag and notify everyone to wake up
                        ctx.data().thread.set_checkpointing(false);
                        trace!("checkpoint complete");
                        if guard.disable_journaling_after_checkpoint {
                            ctx.data_mut().enable_journal = false;
                        }
                        guard.checkpoint = WasiProcessCheckpoint::Execute;
                        for waker in guard.wakers.drain(..) {
                            waker.wake();
                        }
                        inner.1.notify_all();
                    } else {
                        guard = inner.1.wait(guard).unwrap();
                    }
                    continue;
                }

                ctx.data().thread.set_checkpointing(false);
                trace!("checkpoint finished");

                if guard.stop_running_after_checkpoint {
                    trace!("will stop running now");
                    // Need to stop recording journal events so we don't also record the
                    // thread and process exit events
                    ctx.data_mut().enable_journal = false;
                    return OnCalledAction::Finish;
                }

                // Rewind the stack and carry on
                return match rewind_ext::<M>(
                    &mut ctx,
                    Some(memory_stack),
                    rewind_stack,
                    store_data,
                    RewindResultType::RewindWithoutResult,
                ) {
                    Errno::Success => OnCalledAction::InvokeAgain,
                    err => {
                        tracing::warn!(
                            "snapshot resumption failed - could not rewind the stack - errno={}",
                            err
                        );
                        OnCalledAction::Trap(Box::new(WasiError::Exit(err.into())))
                    }
                };
            }
        })?;

        Ok(Ok(MaybeCheckpointResult::Unwinding))
    }

    // Execute any checkpoints that can be executed while outside of the WASM process
    #[cfg(not(feature = "journal"))]
    pub fn do_checkpoints_from_outside(_ctx: &mut FunctionEnvMut<'_, WasiEnv>) {}

    // Execute any checkpoints that can be executed while outside of the WASM process
    #[cfg(feature = "journal")]
    pub fn do_checkpoints_from_outside(ctx: &mut FunctionEnvMut<'_, WasiEnv>) {
        let inner = ctx.data().process.inner.clone();
        let mut guard = inner.0.lock().unwrap();

        // Wait for the checkpoint to finish (or if we are the last thread
        // to freeze then we have to execute the checksum operation)
        while let WasiProcessCheckpoint::Snapshot { trigger } = guard.checkpoint {
            ctx.data().thread.set_checkpointing(true);

            // Now if we are the last thread we also write the memory
            let is_last_thread = guard
                .threads
                .values()
                .all(|t| t.is_check_pointing() || t.is_deep_sleeping());
            if is_last_thread {
                if let Err(err) =
                    JournalEffector::save_memory_and_snapshot(ctx, &mut guard, trigger)
                {
                    inner.1.notify_all();
                    tracing::error!("failed to snapshot memory and threads - {}", err);
                    return;
                }

                // Clear the checkpointing flag and notify everyone to wake up
                ctx.data().thread.set_checkpointing(false);
                trace!("checkpoint complete");
                if guard.disable_journaling_after_checkpoint {
                    ctx.data_mut().enable_journal = false;
                }
                guard.checkpoint = WasiProcessCheckpoint::Execute;
                for waker in guard.wakers.drain(..) {
                    waker.wake();
                }
                inner.1.notify_all();
            } else {
                guard = inner.1.wait(guard).unwrap();
            }
            continue;
        }

        ctx.data().thread.set_checkpointing(false);
        trace!("checkpoint finished");
    }
}

// TODO: why do we need this, how is it used?
pub(crate) struct WasiProcessWait {
    waiting: Arc<AtomicU32>,
}

impl WasiProcessWait {
    pub fn new(process: &WasiProcess) -> Self {
        process.waiting.fetch_add(1, Ordering::AcqRel);
        Self {
            waiting: process.waiting.clone(),
        }
    }
}

impl Drop for WasiProcessWait {
    fn drop(&mut self) {
        self.waiting.fetch_sub(1, Ordering::AcqRel);
    }
}

impl WasiProcess {
    pub fn new(pid: WasiProcessId, module_hash: ModuleHash, plane: WasiControlPlaneHandle) -> Self {
        let max_cpu_backoff_time = plane
            .upgrade()
            .and_then(|p| p.config().enable_exponential_cpu_backoff)
            .unwrap_or(Duration::from_secs(30));
        let max_cpu_cool_off_time = Duration::from_millis(500);

        let waiting = Arc::new(AtomicU32::new(0));
        let inner = Arc::new((
            Mutex::new(WasiProcessInner {
                pid,
                threads: Default::default(),
                thread_count: Default::default(),
                signal_intervals: Default::default(),
                signal_interval_generation: 0,
                parent: None,
                takes_sigchld: false,
                parent_told: false,
                children: Default::default(),
                pgid: pid,
                sid: pid,
                has_execd: false,
                credentials: None,
                checkpoint: WasiProcessCheckpoint::Execute,
                wakers: Default::default(),
                cleanup_started: false,
                memory: Default::default(),
                memory_inherited: false,
                waiting: waiting.clone(),
                #[cfg(feature = "journal")]
                snapshot_on: Default::default(),
                #[cfg(feature = "journal")]
                snapshot_memory_hash: Default::default(),
                disable_journaling_after_checkpoint: false,
                stop_running_after_checkpoint: false,
                backoff: WasiProcessCpuBackoff::new(max_cpu_backoff_time, max_cpu_cool_off_time),
            }),
            Condvar::new(),
        ));

        #[derive(Debug)]
        struct SignalHandler(LockableWasiProcessInner);
        impl SignalHandlerAbi for SignalHandler {
            fn signal(&self, signal: u8) -> Result<(), SignalDeliveryError> {
                if let Ok(signal) = signal.try_into() {
                    signal_process_internal(&self.0, signal);
                    Ok(())
                } else {
                    Err(SignalDeliveryError)
                }
            }
        }

        WasiProcess {
            pid,
            module_hash,
            compute: plane,
            inner: inner.clone(),
            finished: Arc::new(
                OwnedTaskStatus::new(TaskStatus::Pending)
                    .with_signal_handler(Arc::new(SignalHandler(inner))),
            ),
            waiting,
            cpu_run_tokens: Arc::new(AtomicU32::new(0)),
        }
    }

    /// Tries to start the cleanup process, returns true if this is the first
    /// thread to start the cleanup.
    pub fn try_start_cleanup(&self) -> bool {
        let mut guard = self.inner.0.lock().unwrap();
        if guard.cleanup_started {
            false
        } else {
            guard.cleanup_started = true;
            true
        }
    }

    pub(super) fn set_pid(&mut self, pid: WasiProcessId) {
        self.pid = pid;
        // A new process leads its own group and session until it is given
        // its parent's (fork, spawn) or changes them (setsid, setpgid).
        let mut inner = self.inner.0.lock().unwrap();
        inner.pid = pid;
        inner.pgid = pid;
        inner.sid = pid;
    }

    /// The process group and the session of the process.
    pub fn group_and_session(&self) -> (WasiProcessId, WasiProcessId) {
        let inner = self.inner.0.lock().unwrap();
        (inner.pgid, inner.sid)
    }

    /// Whether the process still runs (it has not exited).
    pub fn is_alive(&self) -> bool {
        !self.finished.status().is_finished()
    }

    /// The process's credentials, once its environment has been made.
    pub fn credentials(&self) -> Option<wasmer_wasix_types::wasi::Credentials> {
        let inner = self.inner.0.lock().unwrap();
        inner.credentials.as_ref().map(|c| *c.lock().unwrap())
    }

    /// Gets the process ID of this process
    pub fn pid(&self) -> WasiProcessId {
        self.pid
    }

    /// The process ID of the parent, as `getppid` gives it: 0 for the first
    /// process of an instance, and that one takes over a process whose parent
    /// has ended.
    pub fn ppid(&self) -> WasiProcessId {
        let Some(parent) = self.lock().parent else {
            return WasiProcessId(0);
        };
        let runs = self
            .compute
            .upgrade()
            .and_then(|plane| plane.get_process(parent))
            .is_some_and(|parent| parent.is_alive());
        if runs { parent } else { WasiProcessId(1) }
    }

    /// Gains access to the process internals
    // TODO: Make this private, all inner access should be exposed with methods.
    pub fn lock(&self) -> MutexGuard<'_, WasiProcessInner> {
        self.inner.0.lock().unwrap()
    }

    /// Creates a thread and returns it
    pub fn new_thread(
        &self,
        layout: WasiMemoryLayout,
        start: ThreadStartType,
    ) -> Result<WasiThreadHandle, ControlPlaneError> {
        let control_plane = self.compute.must_upgrade();

        // Determine if its the main thread or not
        let is_main = matches!(start, ThreadStartType::MainThread);

        // Generate a new process ID (this is because the process ID and thread ID
        // address space must not overlap in libc). For the main process the TID=PID
        let tid: WasiThreadId = if is_main {
            self.pid().raw().into()
        } else {
            let tid: u32 = control_plane.generate_id()?.into();
            tid.into()
        };

        self.new_thread_with_id(layout, start, tid)
    }

    /// Creates a thread and returns it
    pub fn new_thread_with_id(
        &self,
        layout: WasiMemoryLayout,
        start: ThreadStartType,
        tid: WasiThreadId,
    ) -> Result<WasiThreadHandle, ControlPlaneError> {
        let control_plane = self.compute.must_upgrade();
        let task_count_guard = control_plane.register_task()?;

        let is_main = matches!(start, ThreadStartType::MainThread);

        // The wait finished should be the process version if its the main thread
        let mut inner = self.inner.0.lock().unwrap();
        let finished = if is_main {
            self.finished.clone()
        } else {
            Arc::new(OwnedTaskStatus::default())
        };

        // Insert the thread into the pool
        let ctrl = WasiThread::new(
            self.pid(),
            tid,
            is_main,
            finished,
            task_count_guard,
            layout,
            start,
        );
        inner.threads.insert(tid, ctrl.clone());
        inner.thread_count += 1;

        Ok(WasiThreadHandle::new(ctrl, &self.inner))
    }

    pub fn all_threads(&self) -> Vec<WasiThreadId> {
        let inner = self.inner.0.lock().unwrap();
        inner.threads.keys().cloned().collect()
    }

    /// Gets a reference to a particular thread
    pub fn get_thread(&self, tid: &WasiThreadId) -> Option<WasiThread> {
        let inner = self.inner.0.lock().unwrap();
        inner.threads.get(tid).cloned()
    }

    /// Signals a particular thread in the process
    pub fn signal_thread(&self, tid: &WasiThreadId, signal: Signal) {
        // Sometimes we will signal the process rather than the thread hence this libc hardcoded value
        let mut tid = tid.raw();
        if tid == 1073741823 {
            tid = self.pid().raw();
        }
        let tid: WasiThreadId = tid.into();

        let pid = self.pid();
        tracing::trace!(%pid, %tid, "signal-thread({:?})", signal);

        let inner = self.inner.0.lock().unwrap();

        wake_atomic_waiters(&inner, signal);
        if let Some(thread) = inner.threads.get(&tid) {
            thread.signal(signal);
        } else {
            trace!(
                "wasi[{}]::lost-signal(tid={}, sig={:?})",
                self.pid(),
                tid,
                signal
            );
        }
    }

    /// Signals the process from outside, as a terminal does with Ctrl-C: a
    /// process that waits for its children passes the signal on to them
    pub fn signal_process(&self, signal: Signal) {
        signal_process_internal(&self.inner, signal);
    }

    /// Signals the threads of this process and no other one: what `kill(pid)`
    /// and a broken pipe do, also while the process waits for its children
    pub fn signal_own_threads(&self, signal: Signal) {
        signal_threads_internal(&self.inner, signal);
    }

    /// Registers the shared memory used by this process.
    pub fn register_memory(&self, memory: impl Into<MemoryOps>) {
        let mut inner = self.inner.0.lock().unwrap();
        inner.memory = Some(memory.into());
        inner.memory_inherited = false;
    }

    /// Registers the shared memory of the parent for a vfork child. The child
    /// runs on that memory until it runs a module of its own.
    pub fn inherit_memory(&self, memory: impl Into<MemoryOps>) {
        let mut inner = self.inner.0.lock().unwrap();
        inner.memory = Some(memory.into());
        inner.memory_inherited = true;
    }

    /// Fails every atomic wait on the shared memory of this process.
    /// A thread blocked in a wait then traps and ends.
    /// A memory that belongs to the parent of a vfork child is left alone.
    pub fn disable_atomics(&self) {
        let inner = self.inner.0.lock().unwrap();
        if inner.memory_inherited {
            return;
        }
        if let Some(memory) = &inner.memory {
            if let Err(err) = memory.disable_atomics() {
                tracing::trace!(
                    pid=%inner.pid,
                    error = &err as &dyn std::error::Error,
                    "failed to disable atomics"
                );
            }
        }
    }

    /// Takes a snapshot of the process and disables journaling returning
    /// a future that can be waited on for the snapshot to complete
    ///
    /// Note: If you ignore the returned future the checkpoint will still
    /// occur but it will execute asynchronously
    pub fn snapshot_and_disable_journaling(
        &self,
        trigger: SnapshotTrigger,
    ) -> std::pin::Pin<Box<dyn futures::Future<Output = ()> + Send + Sync>> {
        let mut guard = self.inner.0.lock().unwrap();
        guard.disable_journaling_after_checkpoint = true;
        guard.checkpoint = WasiProcessCheckpoint::Snapshot { trigger };
        self.wait_for_checkpoint_finish()
    }

    /// Takes a snapshot of the process and shuts it down after the snapshot
    /// is taken.
    ///
    /// Note: If you ignore the returned future the checkpoint will still
    /// occur but it will execute asynchronously
    pub fn snapshot_and_stop(
        &self,
        trigger: SnapshotTrigger,
    ) -> std::pin::Pin<Box<dyn futures::Future<Output = ()> + Send + Sync>> {
        let mut guard = self.inner.0.lock().unwrap();
        guard.stop_running_after_checkpoint = true;
        guard.checkpoint = WasiProcessCheckpoint::Snapshot { trigger };
        self.wait_for_checkpoint_finish()
    }

    /// Takes a snapshot of the process
    ///
    /// Note: If you ignore the returned future the checkpoint will still
    /// occur but it will execute asynchronously
    pub fn snapshot(
        &self,
        trigger: SnapshotTrigger,
    ) -> std::pin::Pin<Box<dyn futures::Future<Output = ()> + Send + Sync>> {
        let mut guard = self.inner.0.lock().unwrap();
        guard.checkpoint = WasiProcessCheckpoint::Snapshot { trigger };
        self.wait_for_checkpoint_finish()
    }

    /// Disables the journaling functionality
    pub fn disable_journaling_after_checkpoint(&self) {
        let mut guard = self.inner.0.lock().unwrap();
        guard.disable_journaling_after_checkpoint = true;
    }

    /// Stop running once a checkpoint is taken
    pub fn stop_running_after_checkpoint(&self) {
        let mut guard = self.inner.0.lock().unwrap();
        guard.stop_running_after_checkpoint = true;
    }

    /// Wait for the checkout process to finish
    #[cfg(not(feature = "journal"))]
    pub fn wait_for_checkpoint(
        &self,
    ) -> std::pin::Pin<Box<dyn futures::Future<Output = ()> + Send + Sync>> {
        Box::pin(std::future::pending())
    }

    /// Wait for the checkout process to finish
    #[cfg(feature = "journal")]
    pub fn wait_for_checkpoint(
        &self,
    ) -> std::pin::Pin<Box<dyn futures::Future<Output = ()> + Send + Sync>> {
        use futures::Future;
        use std::{
            pin::Pin,
            task::{Context, Poll},
        };

        struct Poller {
            inner: LockableWasiProcessInner,
        }
        impl Future for Poller {
            type Output = ();
            fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
                let mut guard = self.inner.0.lock().unwrap();
                if !matches!(guard.checkpoint, WasiProcessCheckpoint::Execute) {
                    return Poll::Ready(());
                }
                if !guard.wakers.iter().any(|w| w.will_wake(cx.waker())) {
                    guard.wakers.push(cx.waker().clone());
                }
                Poll::Pending
            }
        }
        Box::pin(Poller {
            inner: self.inner.clone(),
        })
    }

    /// Wait for the checkout process to finish
    #[cfg(not(feature = "journal"))]
    pub fn wait_for_checkpoint_finish(
        &self,
    ) -> std::pin::Pin<Box<dyn futures::Future<Output = ()> + Send + Sync>> {
        Box::pin(std::future::pending())
    }

    /// Wait for the checkout process to finish
    #[cfg(feature = "journal")]
    pub fn wait_for_checkpoint_finish(
        &self,
    ) -> std::pin::Pin<Box<dyn futures::Future<Output = ()> + Send + Sync>> {
        use futures::Future;
        use std::{
            pin::Pin,
            task::{Context, Poll},
        };

        struct Poller {
            inner: LockableWasiProcessInner,
        }
        impl Future for Poller {
            type Output = ();
            fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
                let mut guard = self.inner.0.lock().unwrap();
                if matches!(guard.checkpoint, WasiProcessCheckpoint::Execute) {
                    return Poll::Ready(());
                }
                if !guard.wakers.iter().any(|w| w.will_wake(cx.waker())) {
                    guard.wakers.push(cx.waker().clone());
                }
                Poll::Pending
            }
        }
        Box::pin(Poller {
            inner: self.inner.clone(),
        })
    }

    /// Raises `signal` in this process after every `interval` (once unless
    /// `repeat`); `None` stops the signal's timer. A host task on `tasks`
    /// sleeps and raises the signal, so it arrives like any other signal: at
    /// the next syscall of a running thread, and it wakes a thread that is
    /// blocked in a syscall.
    pub fn signal_interval(
        &self,
        signal: Signal,
        interval: Option<Duration>,
        repeat: bool,
        tasks: &Arc<dyn VirtualTaskManager>,
    ) {
        let mut inner = self.inner.0.lock().unwrap();
        let Some(interval) = interval else {
            inner.signal_intervals.remove(&signal);
            return;
        };
        let interval = interval.max(MIN_SIGNAL_INTERVAL);
        inner.signal_interval_generation += 1;
        let generation = inner.signal_interval_generation;
        let (stop, mut stopped) = tokio::sync::oneshot::channel();
        // Replaces the signal's old timer, whose task ends when its `stop`
        // is dropped here
        inner.signal_intervals.insert(
            signal,
            WasiSignalInterval {
                signal,
                interval,
                repeat,
                generation,
                stop,
            },
        );
        drop(inner);

        let process = Arc::downgrade(&self.inner);
        let sleeper = tasks.clone();
        let start = monotonic_nanos();
        let interval_ns = interval.as_nanos();
        let spawned = tasks.task_shared(Box::new(move || {
            Box::pin(async move {
                let mut tick: u128 = 1;
                loop {
                    // sleep until the tick is due, not for a whole interval,
                    // so the wake latency does not add up
                    let due = start + tick * interval_ns;
                    let wait = due.saturating_sub(monotonic_nanos());
                    let wait = Duration::from_nanos(u64::try_from(wait).unwrap_or(u64::MAX));
                    tokio::select! {
                        _ = sleeper.sleep_now(wait) => {}
                        // set again, stopped, or the process ended
                        _ = &mut stopped => return,
                    }
                    let Some(inner) = process.upgrade() else {
                        return;
                    };
                    if !raise_signal_interval(&inner, signal, generation) {
                        return;
                    }
                    tick = next_signal_tick(start, interval_ns, tick, monotonic_nanos());
                }
            })
        }));
        if let Err(err) = spawned {
            tracing::warn!(
                pid = %self.pid,
                ?signal,
                error = &err as &dyn std::error::Error,
                "failed to start the interval timer"
            );
        }
    }

    /// Returns the number of active threads for this process
    pub fn active_threads(&self) -> u32 {
        let inner = self.inner.0.lock().unwrap();
        inner.thread_count
    }

    /// Waits until the process is finished.
    pub async fn join(&self) -> Result<ExitCode, Arc<WasiRuntimeError>> {
        let _guard = WasiProcessWait::new(self);
        self.finished.await_termination().await
    }

    /// Attempts to join on the process
    pub fn try_join(&self) -> Option<Result<ExitCode, Arc<WasiRuntimeError>>> {
        self.finished.status().into_finished()
    }

    /// Waits for all the children to be finished
    pub async fn join_children(&mut self) -> Option<Result<ExitCode, Arc<WasiRuntimeError>>> {
        let _guard = WasiProcessWait::new(self);
        let children: Vec<_> = {
            let inner = self.inner.0.lock().unwrap();
            inner.children.clone()
        };
        if children.is_empty() {
            return None;
        }
        let mut waits = Vec::new();
        for child in children {
            if let Some(process) = self.compute.must_upgrade().get_process(child.pid) {
                let inner = self.inner.clone();
                waits.push(async move {
                    let join = process.join().await;
                    let mut inner = inner.0.lock().unwrap();
                    inner.children.retain(|a| a.pid != child.pid);
                    join
                })
            }
        }
        futures::future::join_all(waits).await.into_iter().next()
    }

    /// Takes the child `pid`, which ended with `result`, off the list and gives
    /// its exit code. A child is told once: `ECHILD` when it is none (any more).
    pub(crate) fn reap(
        &self,
        pid: WasiProcessId,
        result: Result<ExitCode, Arc<WasiRuntimeError>>,
    ) -> Result<ExitCode, Errno> {
        let mut inner = self.lock();
        let before = inner.children.len();
        inner.children.retain(|child| child.pid != pid);
        if inner.children.len() == before {
            return Err(Errno::Child);
        }
        Ok(result.unwrap_or_else(|e| e.as_exit_code().unwrap_or_else(|| Errno::Canceled.into())))
    }

    /// Waits until any of the children has ended.
    pub async fn join_any_child(&mut self) -> Result<Option<(WasiProcessId, ExitCode)>, Errno> {
        let _guard = WasiProcessWait::new(self);
        loop {
            let children = self.lock().children.clone();
            if children.is_empty() {
                return Err(Errno::Child);
            }
            let waits = children.into_iter().map(|child| {
                Box::pin(async move {
                    let result = child.join().await;
                    (child.pid, result)
                })
            });
            let ((pid, result), ..) = futures::future::select_all(waits).await;
            // Another thread of the process may have been told already.
            if let Ok(code) = self.reap(pid, result) {
                return Ok(Some((pid, code)));
            }
        }
    }

    /// Joins a child that has finished already, without waiting
    /// (`waitpid(-1, WNOHANG)`): `Ok(None)` when every child still runs,
    /// `Err(Errno::Child)` when there are no children.
    pub fn try_join_any_child(&self) -> Result<Option<(WasiProcessId, ExitCode)>, Errno> {
        let children = self.lock().children.clone();
        if children.is_empty() {
            return Err(Errno::Child);
        }
        for child in children {
            if let Some(result) = child.try_join()
                && let Ok(code) = self.reap(child.pid, result)
            {
                return Ok(Some((child.pid, code)));
            }
        }
        Ok(None)
    }

    /// Terminate the process and all its threads
    pub fn terminate(&self, exit_code: ExitCode) {
        let pid = self.pid;
        tracing::trace!(%pid, %exit_code, "process-terminate");
        // FIXME: this is wrong, threads might still be running!
        // Need special logic for the main thread.

        // Exit and kill end the process's fcntl record locks. Every exit
        // path (exit, a fatal signal, the vfork child, a failed exec) ends
        // here. Release them before the exit status is visible, so a parent
        // that waited for the exit finds the locks gone. The flock locks go
        // with the process's fds.
        if let Some(plane) = self.compute.upgrade() {
            plane.file_locks().release_process(pid.raw());
        }

        let mut guard = self.inner.0.lock().unwrap();
        for thread in guard.threads.values() {
            thread.set_status_finished(Ok(exit_code))
        }
        // stops the host tasks of the interval timers
        guard.signal_intervals.clear();

        let told = std::mem::replace(&mut guard.parent_told, true);
        let parent = guard.parent;
        drop(guard);

        // Another thread may have got a lock since the first time. The ones
        // that come after this see the end of the process and give theirs back.
        if let Some(plane) = self.compute.upgrade() {
            plane.file_locks().release_process(pid.raw());
        }
        if let Some(parent) = parent
            && !told
        {
            self.signal_parent(parent);
        }
    }

    /// Tells the parent by SIGCHLD that this process has ended. A shell or
    /// libuv waits for it in `sigsuspend` or `poll` and asks `waitpid` then.
    ///
    /// Only a program whose libc can take a signal that it has no handler for
    /// gets it. The dispatcher of wasix-libc up to v2026-10-02.1 calls a null
    /// handler then, and a program that never thought of signals would trap when
    /// its first child ends.
    fn signal_parent(&self, parent: WasiProcessId) {
        let parent = self
            .compute
            .upgrade()
            .and_then(|plane| plane.get_process(parent));
        let Some(parent) = parent.filter(|parent| parent.is_alive()) else {
            return;
        };
        let inner = parent.lock();
        if !inner.takes_sigchld {
            return;
        }
        trace!(pid = %self.pid, parent = %inner.pid, "signal-parent(Sigchld)");
        wake_atomic_waiters(&inner, Signal::Sigchld);
        let main: WasiThreadId = inner.pid.raw().into();
        if let Some(thread) = inner
            .threads
            .get(&main)
            .or_else(|| inner.threads.values().next())
        {
            thread.signal(Signal::Sigchld);
        }
    }
}

/// Signals all the threads in this process
fn signal_process_internal(process: &LockableWasiProcessInner, signal: Signal) {
    #[allow(unused_mut)]
    let mut guard = process.0.lock().unwrap();
    let pid = guard.pid;
    tracing::trace!(%pid, "signal-process({:?})", signal);

    // If the snapshot on ctrl-c is currently registered then we need
    // to take a snapshot and exit
    #[cfg(feature = "journal")]
    {
        if signal == Signal::Sigint
            && (guard.snapshot_on.contains(&SnapshotTrigger::Sigint)
                || guard.snapshot_on.remove(&SnapshotTrigger::FirstSigint))
        {
            drop(guard);

            tracing::debug!(%pid, "snapshot-on-interrupt-signal");

            do_checkpoint_from_outside(
                process,
                WasiProcessCheckpoint::Snapshot {
                    trigger: SnapshotTrigger::Sigint,
                },
            );
            return;
        };
    }

    // Check if there are subprocesses that will receive this signal
    // instead of this process
    if guard.waiting.load(Ordering::Acquire) > 0 {
        let mut triggered = false;
        for child in guard.children.iter() {
            child.signal_process(signal);
            triggered = true;
        }
        if triggered {
            return;
        }
    }

    // Otherwise just send the signal to all the threads
    drop(guard);
    signal_threads_internal(process, signal);
}

/// Signals all the threads in this process, whatever it waits for
fn signal_threads_internal(process: &LockableWasiProcessInner, signal: Signal) {
    let guard = process.0.lock().unwrap();
    tracing::trace!(pid = %guard.pid, "signal-own-threads({:?})", signal);
    wake_atomic_waiters(&guard, signal);
    for thread in guard.threads.values() {
        thread.signal(signal);
    }
}

/// The monotonic clock in nanoseconds, which interval timers count on
fn monotonic_nanos() -> u128 {
    platform_clock_time_get(Snapshot0Clockid::Monotonic, 1)
        .map_or(0, |now| u128::try_from(now).unwrap_or(0))
}

/// Raises the signal of an interval timer that expired, if the timer is still
/// the one of `generation`. Returns whether the timer runs on.
///
/// The signal goes to the process's own threads. `signal_process` would
/// forward it to the children while the process waits for them, but a timer
/// belongs to the process that set it.
pub(crate) fn raise_signal_interval(
    process: &LockableWasiProcessInner,
    signal: Signal,
    generation: u64,
) -> bool {
    let mut guard = process.0.lock().unwrap();
    let Some(timer) = guard.signal_intervals.get(&signal) else {
        return false;
    };
    if timer.generation != generation {
        return false;
    }
    if guard.threads.is_empty() {
        // the process has ended
        guard.signal_intervals.remove(&signal);
        return false;
    }
    let repeat = timer.repeat;
    if !repeat {
        guard.signal_intervals.remove(&signal);
    }
    trace!(pid = %guard.pid, ?signal, "signal-interval");
    for thread in guard.threads.values() {
        thread.signal(signal);
    }
    repeat
}

pub(super) fn wake_atomic_waiters(process: &WasiProcessInner, signal: Signal) {
    let Some(memory) = &process.memory else {
        return;
    };

    if signal == Signal::Sigkill {
        // On kill, disable atomics to prevent threads from resuming.
        // NOTE: disable_atomics also wakes all current waiters.
        if let Err(err) = memory.disable_atomics() {
            tracing::trace!(
                pid=%process.pid,
                error = &err as &dyn std::error::Error,
                "failed to wake atomic waiters"
            );
        }
    }

    // TODO: Should other signals also wake up waiters?
    // We have low confidence this is useful outside the kill path.
    // SEE https://github.com/wasmerio/wasmer/pull/6536
    //
    // Atomic wait wakeups are memory-wide, so only use them for signals
    // that should interrupt or terminate execution anyway.
    // if matches!(
    //     signal,
    //     Signal::Sigkill
    //         | Signal::Sigterm
    //         | Signal::Sigabrt
    //         | Signal::Sigquit
    //         | Signal::Sigint
    //         | Signal::Sigstop
    //         | Signal::Sigpipe
    //         | Signal::Sigwakeup
    // ) {
    //    memory.wake_all_atomic_waiters();
    // }
}

impl SignalHandlerAbi for WasiProcess {
    fn signal(&self, sig: u8) -> Result<(), SignalDeliveryError> {
        if let Ok(sig) = sig.try_into() {
            self.signal_process(sig);
            Ok(())
        } else {
            Err(SignalDeliveryError)
        }
    }
}
