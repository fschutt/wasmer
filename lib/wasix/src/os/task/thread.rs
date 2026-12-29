use super::{
    control_plane::TaskCountGuard,
    task_join_handle::{OwnedTaskStatus, TaskJoinHandle},
};
use crate::{
    WasiRuntimeError,
    allowed_imports::ImportNotAllowed,
    os::task::{
        process::{WasiProcessId, WasiProcessInner, wake_atomic_waiters},
        signal::default_action_terminates,
    },
    state::LinkError,
    syscalls::HandleRewindType,
};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    collections::HashMap,
    ops::DerefMut,
    sync::{Arc, Condvar, Mutex, Weak},
    task::Waker,
    time::Duration,
};
use wasmer::{ExportError, InstantiationError, MemoryError};
use wasmer_wasix_types::{
    types::Signal,
    wasi::{Errno, ExitCode},
    wasix::ThreadStartType,
};

/// Represents the ID of a WASI thread
#[derive(Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct WasiThreadId(u32);

impl WasiThreadId {
    pub fn raw(&self) -> u32 {
        self.0
    }

    pub fn inc(&mut self) -> WasiThreadId {
        let ret = *self;
        self.0 += 1;
        ret
    }
}

impl From<i32> for WasiThreadId {
    fn from(id: i32) -> Self {
        Self(id as u32)
    }
}

impl From<WasiThreadId> for i32 {
    fn from(val: WasiThreadId) -> Self {
        val.0 as i32
    }
}

impl From<u32> for WasiThreadId {
    fn from(id: u32) -> Self {
        Self(id)
    }
}

impl From<WasiThreadId> for u32 {
    fn from(t: WasiThreadId) -> u32 {
        t.0
    }
}

impl std::fmt::Display for WasiThreadId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::fmt::Debug for WasiThreadId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A stack snapshot that `stack_checkpoint` (setjmp) took
#[derive(Debug, Clone)]
struct ThreadSnapshot {
    /// Bytes from the stack pointer to the top of the stack when the snapshot was taken
    depth: usize,
    /// When the snapshot was taken: a larger number is a newer snapshot
    taken: u64,
    call_stack: Bytes,
    store_data: Bytes,
}

/// The stack snapshots of a thread, found by their hash
///
/// A snapshot stays valid while the function that took it is still on the stack.
/// The stack grows down, so that function's frame lies above the stack pointer of
/// every later checkpoint it calls. A snapshot taken deeper than a new checkpoint
/// (by more than the frames of setjmp itself) therefore belongs to a function that
/// has returned, and is dropped. A snapshot at the same depth or shallower is kept,
/// whatever its bytes are: an outer `setjmp` stays usable after deeper calls have
/// checkpointed and returned.
///
/// Stale snapshots at or above the depth of a live one are not dropped by that rule (a
/// loop that calls `setjmp` at the same depth takes a new one each round, because the
/// hash covers the memory stack). Past [`Self::MAX_SNAPSHOTS`] or [`Self::MAX_BYTES`]
/// the snapshots that a newer one shadows go first, oldest first; see [`Self::shadowed`].
#[derive(Debug, Clone, Default)]
pub struct ThreadStack {
    snapshots: HashMap<u128, ThreadSnapshot>,
    taken: u64,
    /// The bytes of all call stacks and store data held
    bytes: usize,
}

impl ThreadStack {
    /// How much deeper than a new checkpoint a live snapshot can be: the frames between
    /// the caller of setjmp and the syscall (setjmp, sigsetjmp) differ in size.
    const SETJMP_FRAMES: usize = 4096;

    /// The most snapshots a thread keeps
    const MAX_SNAPSHOTS: usize = 1024;

    /// The most bytes of snapshots a thread keeps; the guest's memory limit does not
    /// count them
    const MAX_BYTES: usize = 32 * 1024 * 1024;

    /// Once over a limit, shadowed snapshots go until this share of both limits is left,
    /// so that a loop does not sort the snapshots on every checkpoint
    const LOW_WATER_PERCENT: usize = 75;

    fn size(call_stack: &[u8], store_data: &[u8]) -> usize {
        call_stack.len() + store_data.len()
    }

    fn over(&self, percent: usize) -> bool {
        self.snapshots.len() * 100 > Self::MAX_SNAPSHOTS * percent
            || self.bytes.saturating_mul(100) > Self::MAX_BYTES.saturating_mul(percent)
    }

    fn remove(&mut self, hash: u128) -> bool {
        match self.snapshots.remove(&hash) {
            Some(s) => {
                self.bytes -= Self::size(&s.call_stack, &s.store_data);
                true
            }
            None => false,
        }
    }

    /// The snapshots for which a newer one exists at the same depth or shallower,
    /// oldest first, never `keep`
    ///
    /// The stack pointer came back up to that newer checkpoint after the older one was
    /// taken, so the function that took the older one has most likely returned. Live
    /// snapshots form a chain that gets deeper the newer it is, so none of them is in
    /// this list, except an older `setjmp` of the same function as a newer one; oldest
    /// first puts those last.
    fn shadowed(&self, keep: u128) -> Vec<u128> {
        let mut by_age: Vec<(u64, usize, u128)> = self
            .snapshots
            .iter()
            .map(|(h, s)| (s.taken, s.depth, *h))
            .collect();
        by_age.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        let mut shallowest_newer = usize::MAX;
        let mut shadowed = Vec::new();
        for (taken, depth, hash) in by_age {
            if hash != keep && shallowest_newer <= depth {
                shadowed.push((taken, hash));
            }
            shallowest_newer = shallowest_newer.min(depth);
        }
        shadowed.sort_unstable();
        shadowed.into_iter().map(|(_, h)| h).collect()
    }

    /// Adds a snapshot and drops the ones of functions that have returned. Returns how
    /// many were dropped.
    fn add(&mut self, depth: usize, hash: u128, call_stack: &[u8], store_data: &[u8]) -> usize {
        let before = self.snapshots.len();
        let limit = depth.saturating_add(Self::SETJMP_FRAMES);
        let mut freed = 0;
        self.snapshots.retain(|_, s| {
            let live = s.depth <= limit;
            if !live {
                freed += Self::size(&s.call_stack, &s.store_data);
            }
            live
        });
        self.bytes -= freed;
        let mut dropped = before - self.snapshots.len();

        self.taken += 1;
        self.remove(hash);
        self.bytes += Self::size(call_stack, store_data);
        self.snapshots.insert(
            hash,
            ThreadSnapshot {
                depth,
                taken: self.taken,
                call_stack: Bytes::copy_from_slice(call_stack),
                store_data: Bytes::copy_from_slice(store_data),
            },
        );

        if self.over(100) {
            for victim in self.shadowed(hash) {
                if !self.over(Self::LOW_WATER_PERCENT) {
                    break;
                }
                self.remove(victim);
                dropped += 1;
            }
        }
        // Nothing shadowed is left: every snapshot may be live. Drop the deepest (and
        // then the oldest) one; the new one never goes.
        while self.over(100) {
            let victim = self
                .snapshots
                .iter()
                .filter(|(h, _)| **h != hash)
                .max_by_key(|(_, s)| (s.depth, std::cmp::Reverse(s.taken)))
                .map(|(h, _)| *h);
            match victim {
                Some(h) => {
                    self.remove(h);
                    dropped += 1;
                }
                None => break,
            }
        }
        dropped
    }

    /// The call stack and the store data of a snapshot
    fn get(&self, hash: u128) -> Option<(Bytes, Bytes)> {
        self.snapshots
            .get(&hash)
            .map(|s| (s.call_stack.clone(), s.store_data.clone()))
    }
}

/// Represents a running thread which allows a joiner to
/// wait for the thread to exit
#[derive(Clone, Debug)]
pub struct WasiThread {
    state: Arc<WasiThreadState>,
    layout: WasiMemoryLayout,
    start: ThreadStartType,

    // This is used for stack rewinds
    rewind: Option<RewindResult>,
}

impl WasiThread {
    pub fn id(&self) -> WasiThreadId {
        self.state.id
    }

    /// Sets that a rewind will take place
    pub(crate) fn set_rewind(&mut self, rewind: RewindResult) {
        self.rewind.replace(rewind);
    }

    /// Pops any rewinds that need to take place
    pub(crate) fn take_rewind(&mut self) -> Option<RewindResult> {
        self.rewind.take()
    }

    /// True while a rewind is queued: the guest is rewinding its stack
    /// (asyncify) down to the syscall that suspended it, and that syscall
    /// has not taken its result yet.
    pub(crate) fn has_rewind(&self) -> bool {
        self.rewind.is_some()
    }

    /// Gets the thread start type for this thread
    pub fn thread_start_type(&self) -> ThreadStartType {
        self.start
    }

    /// Returns true if a rewind of a particular type has been queued
    /// for processed by a rewind operation
    pub(crate) fn has_rewind_of_type(&self, type_: HandleRewindType) -> bool {
        match type_ {
            HandleRewindType::ResultDriven => match &self.rewind {
                Some(rewind) => match rewind.rewind_result {
                    RewindResultType::RewindRestart => true,
                    RewindResultType::RewindWithoutResult => false,
                    RewindResultType::RewindWithResult(_) => true,
                },
                None => false,
            },
            HandleRewindType::ResultLess => match &self.rewind {
                Some(rewind) => match rewind.rewind_result {
                    RewindResultType::RewindRestart => true,
                    RewindResultType::RewindWithoutResult => true,
                    RewindResultType::RewindWithResult(_) => false,
                },
                None => false,
            },
        }
    }

    /// Sets a flag that tells others if this thread is currently
    /// deep sleeping
    pub(crate) fn set_deep_sleeping(&self, val: bool) {
        self.state.deep_sleeping.store(val, Ordering::SeqCst);
    }

    /// Reads a flag that determines if this thread is currently
    /// deep sleeping
    pub(crate) fn is_deep_sleeping(&self) -> bool {
        self.state.deep_sleeping.load(Ordering::SeqCst)
    }

    /// Sets a flag that tells others that this thread is currently
    /// check pointing itself
    #[cfg(feature = "journal")]
    pub(crate) fn set_checkpointing(&self, val: bool) {
        self.state.check_pointing.store(val, Ordering::SeqCst);
    }

    /// Reads a flag that determines if this thread is currently
    /// check pointing itself or not
    #[cfg(feature = "journal")]
    pub(crate) fn is_check_pointing(&self) -> bool {
        self.state.check_pointing.load(Ordering::SeqCst)
    }

    /// Gets the memory layout for this thread
    #[allow(dead_code)]
    pub(crate) fn memory_layout(&self) -> &WasiMemoryLayout {
        &self.layout
    }

    /// Gets the memory layout for this thread
    pub(crate) fn set_memory_layout(&mut self, layout: WasiMemoryLayout) {
        self.layout = layout;
    }
}

/// A guard that ensures a thread is marked as terminated when dropped.
///
/// Normally the thread result should be manually registered with
/// [`WasiThread::set_status_running`] or [`WasiThread::set_status_finished`],
/// but this guard can ensure that the thread is marked as terminated even if
/// this is forgotten or a panic occurs.
pub struct WasiThreadRunGuard {
    pub thread: WasiThread,
}

impl WasiThreadRunGuard {
    pub fn new(thread: WasiThread) -> Self {
        Self { thread }
    }
}

impl Drop for WasiThreadRunGuard {
    fn drop(&mut self) {
        self.thread
            .set_status_finished(Err(
                crate::RuntimeError::new("Thread manager disconnected").into()
            ));
    }
}

/// Stops a thread from outside. A thread looks at its signals when it makes a
/// call; one that only computes makes none, so a signal that ends the program has to
/// stop its code.
pub(crate) struct ThreadStopper {
    /// Ends the running code of the thread's store with `TrapCode::HostInterrupt`.
    pub interrupt: Arc<dyn Fn() + Send + Sync>,
    pub program: Weak<crate::state::WasiState>,
    pub tasks: Arc<dyn crate::VirtualTaskManager>,
}

impl std::fmt::Debug for ThreadStopper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ThreadStopper").finish_non_exhaustive()
    }
}

impl ThreadStopper {
    /// How long a thread may compute on before a signal stops it.
    const PATIENCE: Duration = Duration::from_secs(1);
    /// How often it is stopped again: a stop can be missed when the thread is about
    /// to enter its code (see `wasmer::Store::interrupter`).
    const RETRY: Duration = Duration::from_millis(100);
    const MOST_RETRIES: usize = 600;

    /// Whether `signal` ends the program without a word of the program itself.
    fn is_ended_by(&self, signal: Signal) -> bool {
        if signal == Signal::Sigkill {
            return true;
        }
        let Some(program) = self.program.upgrade() else {
            return false;
        };
        let ignored = matches!(
            program.signals.lock().unwrap().get(&signal),
            Some(wasmer_wasix_types::wasi::Disposition::Ignore)
        );
        let callback = program.signal_handler_registered.load(Ordering::SeqCst);
        !ignored
            && default_action_terminates(signal)
            && !(callback && program.sigactions.lock().unwrap().has_handler(signal))
    }
}

/// Represents the memory layout of the parts that the thread itself uses
pub use wasmer_wasix_types::wasix::WasiMemoryLayout;

#[derive(Clone, Debug)]
pub enum RewindResultType {
    // The rewind must restart the operation it had already started
    RewindRestart,
    // The rewind has been triggered and should be handled but has not result
    RewindWithoutResult,
    // The rewind has been triggered and should be handled with the supplied result
    RewindWithResult(Bytes),
}

// Contains the result of a rewind operation
#[derive(Clone, Debug)]
pub(crate) struct RewindResult {
    /// Memory stack used to restore the memory stack (thing that holds local variables) back to where it was
    pub memory_stack: Option<Bytes>,
    /// Generic serialized object passed back to the rewind resumption code
    /// (uses the bincode serializer)
    pub rewind_result: RewindResultType,
}

#[derive(Debug)]
struct WasiThreadState {
    is_main: bool,
    pid: WasiProcessId,
    id: WasiThreadId,
    signals: Mutex<(Vec<Signal>, Vec<Waker>)>,
    stack: Mutex<ThreadStack>,
    status: Arc<OwnedTaskStatus>,
    #[cfg(feature = "journal")]
    check_pointing: AtomicBool,
    deep_sleeping: AtomicBool,
    stopper: Mutex<Option<ThreadStopper>>,
    /// The signal for which the thread was stopped.
    stopped_by: Mutex<Option<Signal>>,
    /// How the thread is about to end, for a signal that came. It has ended
    /// when its files are closed: until then nobody who waits for it is told.
    ends_with: Mutex<Option<ExitCode>>,

    // Registers the task termination with the ControlPlane on drop.
    // Never accessed, since it's a drop guard.
    _task_count_guard: TaskCountGuard,
}

impl WasiThread {
    pub fn new(
        pid: WasiProcessId,
        id: WasiThreadId,
        is_main: bool,
        status: Arc<OwnedTaskStatus>,
        guard: TaskCountGuard,
        layout: WasiMemoryLayout,
        start: ThreadStartType,
    ) -> Self {
        Self {
            state: Arc::new(WasiThreadState {
                is_main,
                pid,
                id,
                status,
                signals: Mutex::new((Vec::new(), Vec::new())),
                stack: Mutex::new(ThreadStack::default()),
                #[cfg(feature = "journal")]
                check_pointing: AtomicBool::new(false),
                deep_sleeping: AtomicBool::new(false),
                stopper: Mutex::new(None),
                stopped_by: Mutex::new(None),
                ends_with: Mutex::new(None),
                _task_count_guard: guard,
            }),
            layout,
            start,
            rewind: None,
        }
    }

    /// Returns the process ID
    pub fn pid(&self) -> WasiProcessId {
        self.state.pid
    }

    /// Returns the thread ID
    pub fn tid(&self) -> WasiThreadId {
        self.state.id
    }

    /// Returns true if this thread is the main thread
    pub fn is_main(&self) -> bool {
        self.state.is_main
    }

    /// Get a join handle to watch the task status.
    pub fn join_handle(&self) -> TaskJoinHandle {
        self.state.status.handle()
    }

    // TODO: this should be private, access should go through utility methods.
    pub fn signals(&self) -> &Mutex<(Vec<Signal>, Vec<Waker>)> {
        &self.state.signals
    }

    pub fn set_status_running(&self) {
        self.state.status.set_running();
    }

    /// Gets or sets the exit code based of a signal that was received
    /// Note: if the exit code was already set earlier this method will
    /// just return that earlier set exit code
    pub fn set_or_get_exit_code_for_signal(&self, sig: Signal) -> ExitCode {
        // The process ends by the signal: the parent's waitpid sees WIFSIGNALED with `sig`,
        // and the host's exit status is 128 + sig (ExitCode::raw).
        let default_exitcode = ExitCode::signaled(sig);
        match self.try_join() {
            Some(ended) => ended.unwrap_or(default_exitcode),
            None => *self
                .state
                .ends_with
                .lock()
                .unwrap()
                .get_or_insert(default_exitcode),
        }
    }

    /// Marks the thread as finished (which will cause anyone that
    /// joined on it to wake up)
    pub fn set_status_finished(&self, res: Result<ExitCode, WasiRuntimeError>) {
        self.state.status.set_finished(res.map_err(Arc::new));
    }

    /// Waits until the thread is finished or the timeout is reached
    pub async fn join(&self) -> Result<ExitCode, Arc<WasiRuntimeError>> {
        self.state.status.await_termination().await
    }

    /// Attempts to join on the thread
    pub fn try_join(&self) -> Option<Result<ExitCode, Arc<WasiRuntimeError>>> {
        self.state.status.status().into_finished()
    }

    /// Adds a signal for this thread to process
    pub fn signal(&self, signal: Signal) {
        let tid = self.tid();
        tracing::trace!(%tid, "signal-thread({:?})", signal);

        let mut guard = self.state.signals.lock().unwrap();
        let is_new = !guard.0.contains(&signal);
        if is_new {
            guard.0.push(signal);
        }
        guard.1.drain(..).for_each(|w| w.wake());
        drop(guard);
        if is_new {
            self.stop_if_it_does_not_listen(signal);
        }
    }

    /// Says how the code of this thread is stopped. A new program in the same
    /// thread has a store of its own and says it again.
    pub(crate) fn set_stopper(&self, stopper: ThreadStopper) {
        *self.state.stopper.lock().unwrap() = Some(stopper);
    }

    /// Stops the thread when `signal` ends the program and still waits after a
    /// moment: the thread has made no call since.
    fn stop_if_it_does_not_listen(&self, signal: Signal) {
        let (interrupt, tasks) = match self.state.stopper.lock().unwrap().as_ref() {
            Some(stopper) if stopper.is_ended_by(signal) => {
                (stopper.interrupt.clone(), stopper.tasks.clone())
            }
            _ => return,
        };
        if self.state.status.status().is_finished() {
            return;
        }
        let state = Arc::downgrade(&self.state);
        let sleeper = tasks.clone();
        let spawned = tasks.task_shared(Box::new(move || {
            Box::pin(async move {
                sleeper.sleep_now(ThreadStopper::PATIENCE).await;
                for _ in 0..ThreadStopper::MOST_RETRIES {
                    {
                        let Some(state) = state.upgrade() else {
                            return;
                        };
                        let waits = state.signals.lock().unwrap().0.contains(&signal);
                        if !waits || state.status.status().is_finished() {
                            return;
                        }
                        state.stopped_by.lock().unwrap().get_or_insert(signal);
                    }
                    interrupt();
                    sleeper.sleep_now(ThreadStopper::RETRY).await;
                }
            })
        }));
        if let Err(err) = spawned {
            tracing::warn!(
                ?signal,
                error = &err as &dyn std::error::Error,
                "failed to watch a thread that was signalled"
            );
        }
    }

    /// The exit code of a thread whose code was stopped for a signal.
    pub(crate) fn exit_code_of_stop(&self, err: &wasmer::RuntimeError) -> Option<ExitCode> {
        if err.clone().to_trap() != Some(wasmer_types::TrapCode::HostInterrupt) {
            return None;
        }
        let signal = (*self.state.stopped_by.lock().unwrap())?;
        Some(self.set_or_get_exit_code_for_signal(signal))
    }

    /// [`WasiThread::signal`] for a host thread that unwinds from a panic: a
    /// poisoned lock is taken as it is, since a second panic would abort.
    fn signal_while_unwinding(&self, signal: Signal) {
        let mut guard = self
            .state
            .signals
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !guard.0.contains(&signal) {
            guard.0.push(signal);
        }
        guard.1.drain(..).for_each(|w| w.wake());
    }

    /// Returns all the signals that are waiting to be processed
    pub fn has_signal(&self, signals: &[Signal]) -> bool {
        let guard = self.state.signals.lock().unwrap();
        for s in guard.0.iter() {
            if signals.contains(s) {
                return true;
            }
        }
        false
    }

    /// Waits for a signal to arrive
    pub async fn wait_for_signal(&self) {
        // This poller will process any signals when the main working function is idle
        struct SignalPoller<'a> {
            thread: &'a WasiThread,
        }
        impl std::future::Future for SignalPoller<'_> {
            type Output = ();
            fn poll(
                self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Self::Output> {
                if self.thread.has_signals_or_subscribe(cx.waker()) {
                    return std::task::Poll::Ready(());
                }
                std::task::Poll::Pending
            }
        }
        SignalPoller { thread: self }.await
    }

    /// Returns all the signals that are waiting to be processed
    pub fn pop_signals_or_subscribe(&self, waker: &Waker) -> Option<Vec<Signal>> {
        let mut guard = self.state.signals.lock().unwrap();
        let mut ret = Vec::new();
        std::mem::swap(&mut ret, &mut guard.0);
        match ret.is_empty() {
            true => {
                if !guard.1.iter().any(|w| w.will_wake(waker)) {
                    guard.1.push(waker.clone());
                }
                None
            }
            false => Some(ret),
        }
    }

    pub fn signals_subscribe(&self, waker: &Waker) {
        let mut guard = self.state.signals.lock().unwrap();
        if !guard.1.iter().any(|w| w.will_wake(waker)) {
            guard.1.push(waker.clone());
        }
    }

    /// Whether a signal waits to be processed.
    pub fn has_signals(&self) -> bool {
        !self.state.signals.lock().unwrap().0.is_empty()
    }

    /// Returns all the signals that are waiting to be processed
    pub fn has_signals_or_subscribe(&self, waker: &Waker) -> bool {
        let mut guard = self.state.signals.lock().unwrap();
        let has_signals = !guard.0.is_empty();
        if !has_signals && !guard.1.iter().any(|w| w.will_wake(waker)) {
            guard.1.push(waker.clone());
        }
        has_signals
    }

    /// Takes every `signal` off the queue.
    pub fn discard_signal(&self, signal: Signal) {
        let mut guard = self.state.signals.lock().unwrap();
        guard.0.retain(|queued| *queued != signal);
    }

    /// Returns all the signals that are waiting to be processed
    pub fn pop_signals(&self) -> Vec<Signal> {
        let mut guard = self.state.signals.lock().unwrap();
        let mut ret = Vec::new();
        std::mem::swap(&mut ret, &mut guard.0);
        ret
    }

    /// Adds a stack snapshot and removes the ones of functions that have returned
    pub fn add_snapshot(
        &self,
        memory_stack: &[u8],
        hash: u128,
        rewind_stack: &[u8],
        store_data: &[u8],
    ) {
        let mut stack = self.state.stack.lock().unwrap();
        let dropped = stack.add(memory_stack.len(), hash, rewind_stack, store_data);
        if dropped > 0 {
            tracing::trace!(
                "wasi[{}]::stack snapshots of returned functions dropped (cnt={}, depth={})",
                self.pid(),
                dropped,
                memory_stack.len()
            );
        }
    }

    /// Gets the call stack and the store data of a snapshot that was previously added
    pub fn get_snapshot(&self, hash: u128) -> Option<(Bytes, Bytes)> {
        self.state.stack.lock().unwrap().get(hash)
    }

    // Copy the stacks from another thread
    pub fn copy_stack_from(&self, other: &WasiThread) {
        let mut stack = {
            let stack_guard = other.state.stack.lock().unwrap();
            stack_guard.clone()
        };

        let mut stack_guard = self.state.stack.lock().unwrap();
        std::mem::swap(stack_guard.deref_mut(), &mut stack);
    }
}

#[derive(Debug)]
pub struct WasiThreadHandleProtected {
    thread: WasiThread,
    inner: Weak<(Mutex<WasiProcessInner>, Condvar)>,
}

#[derive(Debug, Clone)]
pub struct WasiThreadHandle {
    protected: Arc<WasiThreadHandleProtected>,
}

impl WasiThreadHandle {
    pub(crate) fn new(
        thread: WasiThread,
        inner: &Arc<(Mutex<WasiProcessInner>, Condvar)>,
    ) -> WasiThreadHandle {
        Self {
            protected: Arc::new(WasiThreadHandleProtected {
                thread,
                inner: Arc::downgrade(inner),
            }),
        }
    }

    pub fn id(&self) -> WasiThreadId {
        self.protected.thread.tid()
    }

    pub fn as_thread(&self) -> WasiThread {
        self.protected.thread.clone()
    }
}

impl Drop for WasiThreadHandleProtected {
    fn drop(&mut self) {
        let id = self.thread.tid();
        if let Some(inner) = Weak::upgrade(&self.inner) {
            // Unwinding from a panic: a poisoned lock must not panic again (abort).
            let mut inner = inner
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let panicking = std::thread::panicking();
            if let Some(ctrl) = inner.threads.remove(&id) {
                // A thread whose host side panicked did not finish: its status must
                // not read as success, or the process ends with exit code 0.
                let status = if panicking {
                    Err(WasiRuntimeError::Anyhow(Arc::new(anyhow::anyhow!(
                        "the host thread that ran WASIX thread {id} panicked"
                    ))))
                } else {
                    // A thread that a signal ends has not ended well, also when nobody
                    // said so before its handle went.
                    let ends_with = *ctrl
                        .state
                        .ends_with
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    Ok(ends_with.unwrap_or_else(|| Errno::Success.into()))
                };
                ctrl.set_status_finished(status);
            }
            inner.thread_count -= 1;
            if panicking {
                // The other threads may wait forever for this one (a lock it
                // held, a condition it would signal): end the whole process.
                end_process_after_host_panic(&inner, id);
            }
            if inner.threads.is_empty() {
                // the process has ended: stop its interval timers
                inner.signal_intervals.clear();
            }
        }
    }
}

/// Ends every thread left in the process after the host thread that ran
/// WASIX thread `id` panicked, the way a fatal signal does: each thread
/// finishes with an error (the main thread's status is the process's, so the
/// process ends with it), then gets SIGKILL, which wakes it from a blocked
/// syscall, and atomic waits are woken and fail.
///
/// Runs under the process lock, as `signal_process` does, and takes only the
/// locks that `signal_process` takes under it, in the same order. None of them
/// panics when poisoned. The unwinding thread holds none of them: the guards
/// of the frames it unwinds are dropped before the handle that owns this call.
fn end_process_after_host_panic(process: &WasiProcessInner, id: WasiThreadId) {
    for thread in process.threads.values() {
        thread.set_status_finished(Err(WasiRuntimeError::Anyhow(Arc::new(anyhow::anyhow!(
            "the process ended because the host thread that ran WASIX thread {id} panicked"
        )))));
        thread.signal_while_unwinding(Signal::Sigkill);
    }
    wake_atomic_waiters(process, Signal::Sigkill);
}

impl std::ops::Deref for WasiThreadHandle {
    type Target = WasiThread;

    fn deref(&self) -> &Self::Target {
        &self.protected.thread
    }
}

#[derive(thiserror::Error, Debug, Clone)]
pub enum WasiThreadError {
    #[error("Multithreading is not supported")]
    Unsupported,
    #[error("The method named is not an exported function")]
    MethodNotFound,
    #[error("Failed to create the requested memory - {0}")]
    MemoryCreateFailed(MemoryError),
    #[error("{0}")]
    ExportError(ExportError),
    #[error("Failed to create additional imports - {0}")]
    AdditionalImportCreationFailed(Arc<anyhow::Error>),
    #[error(transparent)]
    ImportNotAllowed(ImportNotAllowed),
    #[error("Failed to prepare imports - {0}")]
    ImportPreparationFailed(Arc<anyhow::Error>),
    #[error("Failed to configure the new instance - {0}")]
    InstanceConfigurationFailed(Arc<anyhow::Error>),
    #[error("Linker error: {0}")]
    LinkError(Arc<LinkError>),
    #[error("Failed to create the instance - {0}")]
    // Note: Boxed so we can keep the error size down
    InstanceCreateFailed(Box<InstantiationError>),
    #[error("Initialization function failed - {0}")]
    InitFailed(Arc<anyhow::Error>),
    /// This will happen if WASM is running in a thread has not been created by the spawn_wasm call
    #[error("WASM context is invalid")]
    InvalidWasmContext,
}

impl From<WasiThreadError> for Errno {
    fn from(a: WasiThreadError) -> Errno {
        match a {
            WasiThreadError::Unsupported => Errno::Notsup,
            WasiThreadError::MethodNotFound => Errno::Inval,
            WasiThreadError::MemoryCreateFailed(_) => Errno::Nomem,
            WasiThreadError::ExportError(_) => Errno::Noexec,
            WasiThreadError::AdditionalImportCreationFailed(_) => Errno::Noexec,
            WasiThreadError::ImportNotAllowed(_) => Errno::Access,
            WasiThreadError::ImportPreparationFailed(_) => Errno::Noexec,
            WasiThreadError::InstanceConfigurationFailed(_) => Errno::Noexec,
            WasiThreadError::LinkError(_) => Errno::Noexec,
            WasiThreadError::InstanceCreateFailed(_) => Errno::Noexec,
            WasiThreadError::InitFailed(_) => Errno::Noexec,
            WasiThreadError::InvalidWasmContext => Errno::Noexec,
        }
    }
}

#[cfg(test)]
mod stack_snapshot_tests {
    use super::ThreadStack;

    fn add(stack: &mut ThreadStack, depth: usize, hash: u128) -> usize {
        stack.add(depth, hash, &hash.to_le_bytes(), b"store")
    }

    #[test]
    fn an_outer_snapshot_survives_deeper_checkpoints_that_returned() {
        // bash: setjmp(top) in the reader loop, then function calls that each
        // checkpoint deeper and return, then a checkpoint shallower than those,
        // then longjmp(top) from a deep call chain.
        let mut stack = ThreadStack::default();
        add(&mut stack, 1_000, 1);
        add(&mut stack, 9_000, 2);
        add(&mut stack, 17_000, 3);
        add(&mut stack, 1_016, 4);
        add(&mut stack, 30_000, 5);
        let (call_stack, store_data) = stack.get(1).expect("the outer snapshot is still there");
        assert_eq!(&call_stack[..], &1u128.to_le_bytes()[..]);
        assert_eq!(&store_data[..], b"store");
        assert!(stack.get(4).is_some());
        assert!(stack.get(5).is_some());
    }

    #[test]
    fn a_snapshot_far_below_a_new_checkpoint_is_dropped() {
        let mut stack = ThreadStack::default();
        add(&mut stack, 1_000, 1);
        add(&mut stack, 9_000, 2);
        add(&mut stack, 4_000 + ThreadStack::SETJMP_FRAMES, 3);
        let dropped = add(&mut stack, 4_000, 4);
        assert_eq!(dropped, 1);
        assert!(stack.get(2).is_none(), "its function has returned");
        assert!(stack.get(3).is_some(), "within the frames of setjmp");
        assert!(stack.get(1).is_some());
        assert!(stack.get(4).is_some());
    }

    #[test]
    fn a_shallower_checkpoint_keeps_the_ones_of_the_same_depth() {
        // sigsetjmp and setjmp of one function differ in the frames below it
        let mut stack = ThreadStack::default();
        add(&mut stack, 2_048, 1);
        add(&mut stack, 2_000, 2);
        add(&mut stack, 2_048, 3);
        for hash in 1..=3 {
            assert!(stack.get(hash).is_some(), "{hash}");
        }
    }

    #[test]
    fn the_same_snapshot_again_replaces_it() {
        let mut stack = ThreadStack::default();
        add(&mut stack, 1_000, 7);
        add(&mut stack, 1_000, 7);
        assert_eq!(stack.snapshots.len(), 1);
        assert_eq!(stack.bytes, 16 + b"store".len());
    }

    #[test]
    fn past_the_cap_a_live_outer_setjmp_survives_a_loop_of_nested_ones() {
        // for (i..) { if (setjmp(top) == 0) mid(i); }, where mid does setjmp(outer),
        // calls leaf (setjmp(inner)) and then longjmp(outer). Every round takes three
        // new snapshots at the same three depths.
        let mut stack = ThreadStack::default();
        let mut hash = 0u128;
        for round in 0..5_000 {
            let mut take = |stack: &mut ThreadStack, depth| {
                hash += 1;
                add(stack, depth, hash);
                hash
            };
            let top = take(&mut stack, 1_000);
            let outer = take(&mut stack, 1_100);
            take(&mut stack, 1_200);
            assert!(stack.get(outer).is_some(), "outer, round {round}");
            assert!(stack.get(top).is_some(), "top, round {round}");
            assert!(stack.snapshots.len() <= ThreadStack::MAX_SNAPSHOTS);
        }
    }

    #[test]
    fn past_the_cap_a_top_taken_once_and_three_live_levels_survive() {
        let mut stack = ThreadStack::default();
        add(&mut stack, 1_000, 0);
        let mut hash = 0u128;
        for round in 0..5_000 {
            let mut live = Vec::new();
            for depth in [1_100, 1_200, 1_300] {
                hash += 1;
                add(&mut stack, depth, hash);
                live.push(hash);
            }
            assert!(stack.get(0).is_some(), "top, round {round}");
            for h in live {
                assert!(stack.get(h).is_some(), "{h}, round {round}");
            }
        }
    }

    #[test]
    fn past_the_cap_with_nothing_shadowed_the_deepest_goes_and_never_the_new_one() {
        // A chain that gets deeper with every snapshot: each one may be live
        let mut stack = ThreadStack::default();
        for hash in 0..=ThreadStack::MAX_SNAPSHOTS as u128 {
            add(&mut stack, 1_000 + hash as usize, hash);
        }
        assert_eq!(stack.snapshots.len(), ThreadStack::MAX_SNAPSHOTS);
        let last = ThreadStack::MAX_SNAPSHOTS as u128;
        assert!(
            stack.get(last).is_some(),
            "the new one is never the one to go"
        );
        assert!(stack.get(last - 1).is_none(), "the deepest other one went");
        assert!(stack.get(0).is_some());
    }

    #[test]
    fn the_bytes_of_the_snapshots_stay_under_the_budget() {
        let big = vec![7u8; 256 * 1024];
        let mut stack = ThreadStack::default();
        stack.add(1_000, 0, &big, b"store");
        for hash in 1..1_000u128 {
            stack.add(1_100, hash, &big, b"store");
            assert!(stack.bytes <= ThreadStack::MAX_BYTES, "{hash}");
            assert!(stack.get(0).is_some(), "the outer one stays, {hash}");
            assert!(stack.get(hash).is_some());
        }
        let held: usize = stack
            .snapshots
            .values()
            .map(|s| s.call_stack.len() + s.store_data.len())
            .sum();
        assert_eq!(held, stack.bytes);
    }

    #[test]
    fn a_copy_for_a_forked_thread_keeps_the_snapshots() {
        let mut stack = ThreadStack::default();
        add(&mut stack, 1_000, 1);
        let copy = stack.clone();
        assert!(copy.get(1).is_some());
    }
}
