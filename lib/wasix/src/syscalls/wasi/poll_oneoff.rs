use serde::{Deserialize, Serialize};
use wasmer_wasix_types::wasi::{Subclockflags, SubscriptionClock, Userdata};

use super::*;
use crate::{
    fs::{InodeValFilePollGuard, InodeValFilePollGuardJoin},
    state::PollEventSet,
    syscalls::*,
};

pub(crate) fn validate_poll_subscriptions_count(
    env: &WasiEnv,
    nsubscriptions: usize,
) -> Result<(), Errno> {
    if nsubscriptions == 0 {
        return Err(Errno::Inval);
    }
    if let Some(max) = env.capabilities.polling.max_poll_subscriptions
        && nsubscriptions > max
    {
        return Err(Errno::Toobig);
    }
    Ok(())
}

/// An event that occurred.
#[derive(Serialize, Deserialize)]
pub enum EventResultType {
    Clock(u8),
    Fd(EventFdReadwrite),
}

/// An event that occurred.
#[derive(Serialize, Deserialize)]
pub struct EventResult {
    /// User-provided value that got attached to `subscription::userdata`.
    pub userdata: Userdata,
    /// If non-zero, an error that occurred while processing the subscription request.
    pub error: Errno,
    /// Type of event that was triggered
    pub type_: Eventtype,
    /// The type of the event that occurred, and the contents of the event
    pub inner: EventResultType,
}
impl EventResult {
    pub fn into_event(self) -> Event {
        Event {
            userdata: self.userdata,
            error: self.error,
            type_: self.type_,
            u: match self.inner {
                EventResultType::Clock(id) => EventUnion { clock: id },
                EventResultType::Fd(fd) => EventUnion { fd_readwrite: fd },
            },
        }
    }
}

/// ### `poll_oneoff()`
/// Concurrently poll for a set of events
///
/// Inputs:
/// - `const __wasi_subscription_t *in`
///     The events to subscribe to
/// - `__wasi_event_t *out`
///     The events that have occurred
/// - `u32 nsubscriptions`
///     The number of subscriptions and the number of events
///
/// Output:
/// - `u32 nevents`
///     The number of events seen
#[instrument(level = "trace", skip_all, fields(timeout_ms = field::Empty, fd_guards = field::Empty, seen = field::Empty), ret)]
pub fn poll_oneoff<M: MemorySize + 'static>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    in_: WasmPtr<Subscription, M>,
    out_: WasmPtr<Event, M>,
    nsubscriptions: M::Offset,
    nevents: WasmPtr<M::Offset, M>,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;

    let Ok::<usize, _>(nsubscriptions_usize) = nsubscriptions.try_into() else {
        return Ok(Errno::Toobig);
    };
    wasi_try_ok!(validate_poll_subscriptions_count(
        ctx.data(),
        nsubscriptions_usize
    ));

    ctx = wasi_try_ok!(maybe_backoff::<M>(ctx)?);
    ctx = wasi_try_ok!(maybe_snapshot::<M>(ctx)?);
    ctx.data_mut().poll_seed += 1;

    let mut env = ctx.data();
    let mut memory = unsafe { env.memory_view(&ctx) };

    let subscription_array = wasi_try_mem_ok!(in_.slice(&memory, nsubscriptions));
    let mut subscriptions = Vec::new();
    wasi_try_ok!(
        subscriptions
            .try_reserve_exact(subscription_array.len() as usize)
            .map_err(|_| Errno::Nomem)
    );
    for n in 0..subscription_array.len() {
        let n = (n + env.poll_seed) % subscription_array.len();
        let sub = subscription_array.index(n);
        let s = wasi_try_mem_ok!(sub.read());
        subscriptions.push((None, PollEventSet::default(), s));
    }

    // We clear the number of events
    wasi_try_mem_ok!(nevents.write(&memory, M::ZERO));

    // Function to invoke once the poll is finished
    let process_events = |ctx: &FunctionEnvMut<'_, WasiEnv>, triggered_events: Vec<Event>| {
        let mut env = ctx.data();
        let mut memory = unsafe { env.memory_view(&ctx) };

        // Process all the events that were triggered
        let mut events_seen: u32 = 0;
        let event_array = wasi_try_mem!(out_.slice(&memory, nsubscriptions));
        for event in triggered_events {
            wasi_try_mem!(event_array.index(events_seen as u64).write(event));
            events_seen += 1;
        }
        let events_seen: M::Offset = events_seen.into();
        let out_ptr = nevents.deref(&memory);
        wasi_try_mem!(out_ptr.write(events_seen));
        Errno::Success
    };

    // Poll and receive all the events that triggered
    poll_oneoff_internal::<M, _>(ctx, subscriptions, process_events)
}

struct PollBatch {
    pid: WasiProcessId,
    tid: WasiThreadId,
    evts: Vec<Event>,
    joins: Vec<InodeValFilePollGuardJoin>,
}
impl PollBatch {
    fn new(pid: WasiProcessId, tid: WasiThreadId, fds: Vec<InodeValFilePollGuard>) -> Self {
        Self {
            pid,
            tid,
            evts: Vec::new(),
            joins: fds
                .into_iter()
                .map(InodeValFilePollGuardJoin::new)
                .collect(),
        }
    }
}
impl Future for PollBatch {
    type Output = Result<Vec<EventResult>, Errno>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let pid = self.pid;
        let tid = self.tid;
        let mut done = false;

        let mut evts = Vec::new();
        for mut join in self.joins.iter_mut() {
            let fd = join.fd();
            let peb = join.peb();
            let mut guard = Pin::new(join);
            match guard.poll(cx) {
                Poll::Pending => {}
                Poll::Ready(e) => {
                    for (evt, readiness) in e {
                        tracing::trace!(
                            fd,
                            readiness = ?readiness,
                            userdata = evt.userdata,
                            ty = evt.type_ as u8,
                            peb,
                            "triggered"
                        );
                        evts.push(evt);
                    }
                }
            }
        }

        if !evts.is_empty() {
            return Poll::Ready(Ok(evts));
        }

        Poll::Pending
    }
}

pub(crate) fn poll_fd_guard(
    state: &Arc<WasiState>,
    peb: PollEventSet,
    fd: WasiFd,
    s: Subscription,
) -> Result<InodeValFilePollGuard, Errno> {
    let fd_entry = state.fs.get_fd(fd)?;
    let requires_access = match s.type_ {
        Eventtype::FdRead => Rights::FD_READ,
        Eventtype::FdWrite => Rights::FD_WRITE,
        _ => Rights::empty(),
    };

    if !(fd_entry.inner.rights.contains(Rights::POLL_FD_READWRITE)
        && fd_entry.inner.rights.contains(requires_access))
    {
        return Err(Errno::Access);
    }
    let inode = fd_entry.inode;

    let guard = inode.read();
    crate::fs::InodeValFilePollGuard::new(fd, peb, s, guard.deref()).ok_or(Errno::Badf)
}

/// ### `poll_oneoff()`
/// Concurrently poll for a set of events
///
/// Inputs:
/// - `const __wasi_subscription_t *in`
///   The events to subscribe to
/// - `__wasi_event_t *out`
///   The events that have occurred
/// - `u32 nsubscriptions`
///   The number of subscriptions and the number of events
///
/// Output:
/// - `u32 nevents`
///   The number of events seen
pub(crate) fn poll_oneoff_internal<'a, M: MemorySize, After>(
    mut ctx: FunctionEnvMut<'a, WasiEnv>,
    mut subs: Vec<(Option<WasiFd>, PollEventSet, Subscription)>,
    process_events: After,
) -> Result<Errno, WasiError>
where
    After: FnOnce(&FunctionEnvMut<'a, WasiEnv>, Vec<Event>) -> Errno,
{
    wasi_try_ok!(WasiEnv::process_signals_and_exit(&mut ctx)?);
    let subs_len = subs.len();
    wasi_try_ok!(validate_poll_subscriptions_count(ctx.data(), subs_len));

    let pid = ctx.data().pid();
    let tid = ctx.data().tid();

    // Determine if we are in silent polling mode
    let mut env = ctx.data();
    let state = ctx.data().state.deref();
    let memory = unsafe { env.memory_view(&ctx) };

    // These are used when we capture what clocks (timeouts) are being
    // subscribed too
    let clock_cnt = subs
        .iter()
        .filter(|a| a.2.type_ == Eventtype::Clock)
        .count();
    let mut clock_subs: Vec<(SubscriptionClock, u64)> = Vec::with_capacity(subs.len());
    let mut time_to_sleep = Duration::MAX;

    // First we extract all the subscriptions into an array so that they
    // can be processed
    let mut env = ctx.data();
    let state = ctx.data().state.deref();
    let mut memory = unsafe { env.memory_view(&ctx) };
    for (fd, peb, s) in subs.iter_mut() {
        let fd = match s.type_ {
            Eventtype::FdRead => {
                let file_descriptor = unsafe { s.data.fd_readwrite.file_descriptor };
                *fd = Some(file_descriptor);
                *peb |= (PollEvent::PollIn as PollEventSet);
                file_descriptor
            }
            Eventtype::FdWrite => {
                let file_descriptor = unsafe { s.data.fd_readwrite.file_descriptor };
                *fd = Some(file_descriptor);
                *peb |= (PollEvent::PollOut as PollEventSet);
                file_descriptor
            }
            Eventtype::Clock => {
                let clock_info = unsafe { s.data.clock };
                if clock_info.clock_id == Clockid::Realtime
                    || clock_info.clock_id == Clockid::Monotonic
                {
                    // Ignore duplicates
                    if clock_subs
                        .iter()
                        .any(|c| c.0.clock_id == clock_info.clock_id && c.1 == s.userdata)
                    {
                        continue;
                    }

                    // A timeout of zero is an immediate check, as in WASI preview1: select()
                    // with a zero timeout and ioctl(FIONREAD) of the libc pass it. poll()
                    // passes 1 for the same, from when zero meant to wait forever.
                    let sleep = if clock_info.timeout <= 1 {
                        Duration::ZERO
                    } else {
                        // if the timeout is specified as an absolute time in the future,
                        // we should calculate the duration we need to sleep
                        if clock_info
                            .flags
                            .contains(Subclockflags::SUBSCRIPTION_CLOCK_ABSTIME)
                        {
                            let clock = if clock_info.clock_id == Clockid::Realtime {
                                Snapshot0Clockid::Realtime
                            } else {
                                Snapshot0Clockid::Monotonic
                            };
                            let now = wasi_try_ok!(guest_clock(env, clock, 1)) as u64;

                            if clock_info.timeout <= now {
                                Duration::ZERO
                            } else {
                                Duration::from_nanos(clock_info.timeout) - Duration::from_nanos(now)
                            }
                        } else {
                            // if the timeout is not absolute, just use it as duration
                            Duration::from_nanos(clock_info.timeout)
                        }
                    };
                    // the first clock that is due ends the wait
                    time_to_sleep = time_to_sleep.min(sleep);
                    clock_subs.push((clock_info, s.userdata));
                    continue;
                } else {
                    error!("polling not implemented for these clocks yet");
                    return Ok(Errno::Inval);
                }
            }
            _ => {
                continue;
            }
        };
    }

    let mut events_seen: u32 = 0;

    let batch = {
        // Build the batch of things we are going to poll
        let state = ctx.data().state.clone();
        let tasks = ctx.data().tasks().clone();
        let mut guards = {
            // We start by building a list of files we are going to poll
            // and open a read lock on them all
            let mut fd_guards = Vec::with_capacity(subs.len());

            #[allow(clippy::significant_drop_in_scrutinee)]
            for (fd, peb, s) in subs {
                if let Some(fd) = fd {
                    let wasi_file_ref = wasi_try_ok!(poll_fd_guard(&state, peb, fd, s));
                    fd_guards.push(wasi_file_ref);
                }
            }

            if fd_guards.len() > 10 {
                let small_list: Vec<_> = fd_guards.iter().take(10).collect();
                tracing::Span::current().record("fd_guards", format!("{small_list:?}..."));
            } else {
                tracing::Span::current().record("fd_guards", format!("{fd_guards:?}"));
            }

            fd_guards
        };

        // Block polling the file descriptors
        PollBatch::new(pid, tid, guards)
    };

    // If the time is infinite then we omit the time_to_sleep parameter
    #[allow(unused_mut)]
    let mut timeout = match time_to_sleep {
        Duration::ZERO => {
            Span::current().record("timeout_ns", "nonblocking");
            Some(Duration::ZERO)
        }
        Duration::MAX => {
            Span::current().record("timeout_ns", "infinite");
            None
        }
        time => {
            Span::current().record("timeout_ns", time.as_millis());
            Some(time)
        }
    };

    // Function to process a timeout
    let process_timeout = {
        let clock_subs = clock_subs.clone();
        |ctx: &FunctionEnvMut<'a, WasiEnv>| {
            // The timeout has triggered so lets add that event
            if clock_subs.is_empty() {
                tracing::warn!("triggered_timeout (without any clock subscriptions)");
            }
            let mut evts = Vec::new();
            for (clock_info, userdata) in clock_subs {
                let evt = Event {
                    userdata,
                    error: Errno::Success,
                    type_: Eventtype::Clock,
                    u: EventUnion { clock: 0 },
                };
                Span::current().record(
                    "seen",
                    format!(
                        "clock(id={},userdata={})",
                        clock_info.clock_id as u32, evt.userdata
                    ),
                );
                evts.push(evt);
            }
            evts
        }
    };

    #[cfg(feature = "sys")]
    if env.capabilities.threading.enable_blocking_sleep && subs_len == 1 {
        // Here, `poll_oneoff` is merely in a sleeping state
        // due to a single relative timer event. This particular scenario was
        // added following experimental findings indicating that a sleep of the
        // OS thread yields more consistent sleep durations, allowing wasmer to
        // meet real-time demands with greater precision.
        //
        // The thread parks with a deadline, and a signal queued for it (also
        // SIGKILL) unparks it. The time that is left then goes through the
        // async wait below, which runs the handlers and ends with EINTR or
        // the exit, as any other wait does.
        if let Some(sleep) = timeout {
            match park_until_signal(&env.thread, sleep) {
                None => {
                    process_events(&ctx, process_timeout(&ctx));
                    return Ok(Errno::Success);
                }
                Some(left) => timeout = Some(left),
            }
        }
    }

    let tasks = env.tasks().clone();
    let timeout = async move {
        if let Some(timeout) = timeout {
            tasks.sleep_now(timeout).await;
        } else {
            InfiniteSleep::default().await
        }
    };

    // Build the trigger using the timeout
    let trigger = async move {
        tokio::select! {
            biased;
            res = batch => res,
            _ = timeout => Err(Errno::Timedout)
        }
    };

    // We replace the process events callback with another callback
    // which will interpret the error codes
    let process_events = {
        let clock_subs = clock_subs.clone();
        |ctx: &FunctionEnvMut<'a, WasiEnv>, events: Result<Vec<Event>, Errno>| {
            // Process the result
            match events {
                Ok(evts) => {
                    // If its a timeout then return an event for it
                    if evts.len() == 1 {
                        Span::current().record("seen", format!("{:?}", evts.first().unwrap()));
                    } else {
                        Span::current().record("seen", format!("trigger_cnt=({})", evts.len()));
                    }

                    // Process the events
                    process_events(ctx, evts)
                }
                Err(Errno::Timedout) => process_events(ctx, process_timeout(ctx)),
                // If nonblocking the Errno::Again needs to be turned into an empty list
                Err(Errno::Again) => process_events(ctx, Default::default()),
                // Otherwise process the error
                Err(err) => {
                    tracing::warn!("failed to poll during deep sleep - {}", err);
                    err
                }
            }
        }
    };

    // If we are rewound then its time to process them
    if let Some(events) = unsafe { handle_rewind::<M, Result<Vec<EventResult>, Errno>>(&mut ctx) }? {
        let events = events.map(|events| events.into_iter().map(EventResult::into_event).collect());
        process_events(&ctx, events);
        return Ok(Errno::Success);
    }

    // We use asyncify with a deep sleep to wait on new IO events
    let res = __asyncify_with_deep_sleep::<M, Result<Vec<EventResult>, Errno>, _>(
        ctx,
        AfterHandler::Interrupt,
        Box::pin(trigger),
    )?;
    match res {
        AsyncifyAction::Finish(ctx, events) => {
            let events =
                events.map(|events| events.into_iter().map(EventResult::into_event).collect());
            process_events(&ctx, events);
            Ok(Errno::Success)
        }
        // A signal handler ran before any event: poll and sleep give EINTR (nevents is 0).
        AsyncifyAction::Interrupted(_) => Ok(Errno::Intr),
        AsyncifyAction::Unwind => Ok(Errno::Success),
    }
}

/// Parks this OS thread for `timeout`, or until a signal is queued for `thread`
/// (signal delivery wakes the thread's signal wakers). Gives `None` when the
/// time ran out, else the time that was left when the signal came.
#[cfg(feature = "sys")]
pub(crate) fn park_until_signal(
    thread: &crate::os::task::thread::WasiThread,
    timeout: Duration,
) -> Option<Duration> {
    struct Unpark(std::thread::Thread);
    impl std::task::Wake for Unpark {
        fn wake(self: std::sync::Arc<Self>) {
            self.0.unpark();
        }
        fn wake_by_ref(self: &std::sync::Arc<Self>) {
            self.0.unpark();
        }
    }
    thread_local! {
        // One waker per OS thread: the thread's signal subscribers keep a waker
        // until the next signal, and they drop one that `will_wake` the same as a
        // waker they hold, so repeated sleeps do not grow that list.
        static UNPARK: std::task::Waker =
            std::task::Waker::from(std::sync::Arc::new(Unpark(std::thread::current())));
    }
    let waker = UNPARK.with(|w| w.clone());
    let start = std::time::Instant::now();
    // A timeout too far ahead for an Instant waits without a deadline.
    let deadline = start.checked_add(timeout);
    loop {
        if thread.has_signals_or_subscribe(&waker) {
            let now = std::time::Instant::now();
            return Some(match deadline {
                Some(deadline) => deadline.saturating_duration_since(now),
                None => timeout.saturating_sub(now - start),
            });
        }
        match deadline {
            Some(deadline) => {
                let now = std::time::Instant::now();
                if now >= deadline {
                    return None;
                }
                // Wakes early on an unpark, also a spurious one: the loop checks again.
                std::thread::park_timeout(deadline - now);
            }
            None => std::thread::park(),
        }
    }
}

#[cfg(all(test, feature = "sys"))]
mod park_until_signal_tests {
    use super::*;
    use crate::os::task::{
        control_plane::{ControlPlaneConfig, WasiControlPlane},
        thread::WasiMemoryLayout,
    };
    use std::time::Instant;
    use wasmer_types::ModuleHash;
    use wasmer_wasix_types::{wasi::Signal, wasix::ThreadStartType};

    fn main_thread() -> (WasiControlPlane, crate::os::task::thread::WasiThreadHandle) {
        let plane = WasiControlPlane::new(ControlPlaneConfig {
            max_task_count: None,
            enable_asynchronous_threading: false,
            enable_exponential_cpu_backoff: None,
        });
        let process = plane.new_process(ModuleHash::random()).unwrap();
        let handle = process
            .new_thread(WasiMemoryLayout::default(), ThreadStartType::MainThread)
            .unwrap();
        (plane, handle)
    }

    /// The blocking sleep of enable_blocking_sleep: a signal queued from another
    /// thread ends a 1000 s park at once, with the time that was left.
    #[test]
    fn a_signal_ends_a_long_blocking_sleep_at_once() {
        let (_plane, handle) = main_thread();
        let thread = handle.as_thread();
        let sender = thread.clone();
        let start = Instant::now();
        let kill = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            sender.signal(Signal::Sigkill);
        });
        let left = park_until_signal(&thread, Duration::from_secs(1000));
        let took = start.elapsed();
        kill.join().unwrap();
        let left = left.expect("the park ran out instead of ending on the signal");
        assert!(took < Duration::from_secs(1), "the park took {took:?}");
        assert!(left > Duration::from_secs(990), "left {left:?}");
    }

    /// Without a signal the park runs to its deadline; one already queued ends it
    /// before it starts.
    #[test]
    fn the_blocking_sleep_runs_out_without_a_signal() {
        let (_plane, handle) = main_thread();
        let thread = handle.as_thread();
        let start = Instant::now();
        assert_eq!(park_until_signal(&thread, Duration::from_millis(30)), None);
        assert!(start.elapsed() >= Duration::from_millis(30));

        thread.signal(Signal::Sigusr1);
        assert!(park_until_signal(&thread, Duration::from_secs(1000)).is_some());
    }
}
