#![allow(
    unused,
    clippy::too_many_arguments,
    clippy::cognitive_complexity,
    clippy::result_large_err
)]

pub mod types {
    pub use wasmer_wasix_types::{types::*, wasi};
}

#[cfg(any(
    target_os = "freebsd",
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple"
))]
pub mod unix;
#[cfg(target_family = "wasm")]
pub mod wasm;
#[cfg(target_os = "windows")]
pub mod windows;

pub(crate) mod engine_unwind;
pub mod journal;
pub mod wasi;
pub mod wasix;

use bincode::config;
use bytes::{Buf, BufMut};
use futures::{
    Future,
    future::{BoxFuture, LocalBoxFuture},
};
use tracing::instrument;
use virtual_mio::block_on;
pub use wasi::*;
pub use wasix::*;
use wasmer_journal::SnapshotTrigger;
use wasmer_wasix_types::wasix::ThreadStartType;

pub mod legacy;

pub(crate) use std::{
    borrow::{Borrow, Cow},
    cell::RefCell,
    collections::{HashMap, HashSet, hash_map::Entry},
    convert::{Infallible, TryInto},
    io::{self, Read, Seek, Write},
    mem::transmute,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    num::NonZeroU64,
    ops::{Deref, DerefMut},
    path::Path,
    pin::Pin,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc,
    },
    task::{Context, Poll},
    thread::LocalKey,
    time::Duration,
};
use std::{io::IoSlice, marker::PhantomData, mem::MaybeUninit, task::Waker, time::Instant};

pub(crate) use bytes::{Bytes, BytesMut};
pub(crate) use cooked_waker::IntoWaker;
pub use journal::*;
pub(crate) use sha2::Sha256;
pub(crate) use tracing::{debug, error, trace, warn};
#[cfg(any(
    target_os = "freebsd",
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple"
))]
pub use unix::*;
#[cfg(target_family = "wasm")]
pub use wasm::*;

pub(crate) use virtual_fs::{
    AsyncSeekExt, AsyncWriteExt, DuplexPipe, FileSystem, FsError, VirtualFile,
};
pub(crate) use virtual_net::StreamSecurity;
pub(crate) use wasmer::{
    AsStoreMut, AsStoreRef, Extern, Function, FunctionEnv, FunctionEnvMut, Global, Instance,
    Memory, Memory32, Memory64, MemoryAccessError, MemoryError, MemorySize, MemoryView, Module,
    Pages, RuntimeError, Store, TypedFunction, Value, WasmPtr, WasmSlice,
};
pub(crate) use wasmer_asyncify::{
    Asyncify, AsyncifyData, AsyncifyError, AsyncifyFunction, OnCalledAction,
};
pub(crate) use wasmer_wasix_types::wasi::EventUnion;
#[cfg(target_os = "windows")]
pub use windows::*;

pub(crate) use self::types::{
    wasi::{
        Addressfamily, Advice, Clockid, Dircookie, Dirent, DlFlags, DlHandle, Errno, Event,
        EventFdReadwrite, Eventrwflags, Eventtype, ExitCode, Fd as WasiFd, Fdflags, Fdflagsext,
        Fdstat, Filesize, Filestat, Filetype, Fstflags, Linkcount, Longsize, OptionFd, Pid,
        Prestat, ProcSpawnFdOp, Rights, SignalDisposition, Snapshot0Clockid, Sockoption,
        Sockstatus, Socktype, StackSnapshot, StdioMode as WasiStdioMode, Streamsecurity,
        Subscription, SubscriptionFsReadwrite, Tid, Timestamp, TlKey, TlUser, TlVal, Tty, Whence,
    },
    *,
};
use self::{
    state::{WasiInstanceGuardMemory, conv_env_vars},
    utils::WasiDummyWaker,
};
pub(crate) use crate::os::task::{
    process::{WasiProcessId, WasiProcessWait},
    signal::{AfterHandler, HandlerRun},
    thread::{WasiThread, WasiThreadId},
};
use crate::{
    DeepSleepWork, RewindPostProcess, RewindState, RewindStateOption, SpawnError, WasiInodes,
    WasiResult, WasiRuntimeError,
    fs::{
        Fd, FdInner, InodeVal, Kind, LockTarget, MAX_SYMLINKS, fs_error_into_wasi_err,
        virtual_file_type_to_wasi_file_type,
    },
    journal::{DynJournal, DynReadableJournal, DynWritableJournal, JournalEffector},
    os::task::{
        process::{MaybeCheckpointResult, WasiProcessCheckpoint},
        thread::{RewindResult, RewindResultType},
    },
    utils::store::StoreSnapshot,
};
pub(crate) use crate::{
    Runtime, VirtualTaskManager, WasiEnv, WasiError, WasiFunctionEnv, WasiModuleTreeHandles,
    WasiVFork,
    bin_factory::spawn_exec_module,
    import_object_for_all_wasi_versions, mem_error_to_wasi,
    net::{
        read_ip_port,
        socket::{InodeHttpSocketType, InodeSocket, InodeSocketKind},
        write_ip_port,
    },
    runtime::SpawnType,
    state::{
        self, InodeGuard, InodeWeakGuard, PollEvent, PollEventBuilder, WasiFutex, WasiState,
        iterate_poll_events,
    },
    utils::{self, map_io_err},
};
pub(crate) use crate::{net::net_error_into_wasi_err, utils::WasiParkingLot};

pub(crate) fn to_offset<M: MemorySize>(offset: usize) -> Result<M::Offset, Errno> {
    let ret: M::Offset = offset.try_into().map_err(|_| Errno::Inval)?;
    Ok(ret)
}

pub(crate) fn from_offset<M: MemorySize>(offset: M::Offset) -> Result<usize, Errno> {
    let ret: usize = offset.try_into().map_err(|_| Errno::Inval)?;
    Ok(ret)
}

/// Converts a linear-memory address into the `i32` argument used to pass it to
/// a guest export that takes a wasm32 pointer (`wasi_thread_start`,
/// `asyncify_start_unwind`, ...).
///
/// Wasm integers carry no signedness, so every wasm32 address maps to the `i32`
/// with the same bit pattern. `i32::try_from` would wrongly reject valid
/// addresses at or above 2 GiB. Only addresses that do not fit into 32 bits
/// (reachable with memory64) are rejected, with [`Errno::Overflow`].
pub(crate) fn wasm32_ptr_to_i32_arg(ptr: u64) -> Result<i32, Errno> {
    u32::try_from(ptr)
        .map(u32::cast_signed)
        .map_err(|_| Errno::Overflow)
}

pub(crate) fn write_bytes_inner<T: Write, M: MemorySize>(
    mut write_loc: T,
    memory: &MemoryView,
    iovs_arr_cell: WasmSlice<__wasi_ciovec_t<M>>,
) -> Result<usize, Errno> {
    let mut bytes_written = 0usize;
    for iov in iovs_arr_cell.iter() {
        let iov_inner = iov.read().map_err(mem_error_to_wasi)?;
        let bytes = WasmPtr::<u8, M>::new(iov_inner.buf)
            .slice(memory, iov_inner.buf_len)
            .map_err(mem_error_to_wasi)?;
        let bytes = bytes.read_to_vec().map_err(mem_error_to_wasi)?;
        write_loc.write_all(&bytes).map_err(map_io_err)?;

        bytes_written += from_offset::<M>(iov_inner.buf_len)?;
    }
    Ok(bytes_written)
}

pub(crate) fn write_bytes<T: Write, M: MemorySize>(
    mut write_loc: T,
    memory: &MemoryView,
    iovs_arr: WasmSlice<__wasi_ciovec_t<M>>,
) -> Result<usize, Errno> {
    let result = write_bytes_inner::<_, M>(&mut write_loc, memory, iovs_arr);
    write_loc.flush();
    result
}

pub(crate) fn copy_from_slice<M: MemorySize>(
    mut read_loc: &[u8],
    memory: &MemoryView,
    iovs_arr: WasmSlice<__wasi_iovec_t<M>>,
) -> Result<usize, Errno> {
    let mut bytes_read = 0usize;

    let iovs_arr = iovs_arr.access().map_err(mem_error_to_wasi)?;
    for iovs in iovs_arr.iter() {
        let mut buf = WasmPtr::<u8, M>::new(iovs.buf)
            .slice(memory, iovs.buf_len)
            .map_err(mem_error_to_wasi)?
            .access()
            .map_err(mem_error_to_wasi)?;

        let to_read = from_offset::<M>(iovs.buf_len)?;
        let to_read = to_read.min(read_loc.len());
        if to_read == 0 {
            break;
        }
        let (left, right) = read_loc.split_at(to_read);
        let amt = buf.copy_from_slice_min(left);
        if amt != to_read {
            return Ok(bytes_read + amt);
        }

        read_loc = right;
        bytes_read += to_read;
    }
    Ok(bytes_read)
}

pub(crate) fn read_bytes<T: Read, M: MemorySize>(
    mut reader: T,
    memory: &MemoryView,
    iovs_arr: WasmSlice<__wasi_iovec_t<M>>,
) -> Result<usize, Errno> {
    let mut bytes_read = 0usize;

    let iovs_arr = iovs_arr.access().map_err(mem_error_to_wasi)?;
    for iovs in iovs_arr.iter() {
        let mut buf = WasmPtr::<u8, M>::new(iovs.buf)
            .slice(memory, iovs.buf_len)
            .map_err(mem_error_to_wasi)?
            .access()
            .map_err(mem_error_to_wasi)?;

        let to_read = buf.len();
        let has_read = reader.read(buf.as_mut()).map_err(map_io_err)?;

        bytes_read += has_read;
        if has_read != to_read {
            return Ok(bytes_read);
        }
    }
    Ok(bytes_read)
}

// TODO: remove allow once inodes are refactored (see comments on [`WasiState`])
/// Writes data to the stderr
#[allow(clippy::await_holding_lock)]
pub unsafe fn stderr_write<'a>(
    ctx: &FunctionEnvMut<'_, WasiEnv>,
    buf: &[u8],
) -> LocalBoxFuture<'a, Result<(), Errno>> {
    let env = ctx.data();
    let (memory, state, inodes) = unsafe { env.get_memory_and_wasi_state_and_inodes(ctx, 0) };

    let buf = buf.to_vec();
    let mut stderr = WasiInodes::stderr_mut(&state.fs.fd_map).map_err(fs_error_into_wasi_err);
    Box::pin(async move { stderr?.write_all(&buf).await.map_err(map_io_err) })
}

fn block_on_with_timeout<T, Fut>(
    tasks: &Arc<dyn VirtualTaskManager>,
    timeout: Option<Duration>,
    work: Fut,
) -> WasiResult<T>
where
    Fut: Future<Output = WasiResult<T>>,
{
    let mut nonblocking = false;
    if timeout == Some(Duration::ZERO) {
        nonblocking = true;
    }
    let timeout = async {
        if let Some(timeout) = timeout {
            if !nonblocking {
                tasks.sleep_now(timeout).await
            } else {
                InfiniteSleep::default().await
            }
        } else {
            InfiniteSleep::default().await
        }
    };

    let work = async move {
        tokio::select! {
            // The main work we are doing
            res = work => res,
            // Optional timeout
            _ = timeout => Ok(Err(Errno::Timedout)),
        }
    };

    // Fast path
    if nonblocking {
        let waker = WasiDummyWaker.into_waker();
        let mut cx = Context::from_waker(&waker);
        let mut pinned_work = Box::pin(work);
        if let Poll::Ready(res) = pinned_work.as_mut().poll(&mut cx) {
            return res;
        }
        return Ok(Err(Errno::Again));
    }

    // Slow path, block on the work and process process
    block_on(work)
}

/// Asyncify takes the current thread and blocks on the async runtime associated with it
/// thus allowed for asynchronous operations to execute. It has built in functionality
/// to (optionally) timeout the IO, force exit the process, callback signals and pump
/// synchronous IO engine
pub(crate) fn __asyncify<T, Fut>(
    ctx: &mut FunctionEnvMut<'_, WasiEnv>,
    timeout: Option<Duration>,
    work: Fut,
) -> WasiResult<T>
where
    T: 'static,
    Fut: std::future::Future<Output = Result<T, Errno>>,
{
    let mut env = ctx.data();

    // Check if we need to exit the asynchronous loop
    if let Some(exit_code) = env.should_exit() {
        return Err(WasiError::Exit(exit_code));
    }

    // This poller processes signals while the work is idle. A signal does not
    // end the call (SA_RESTART-like, as AsyncifyPoller): a handler runs and
    // the call keeps waiting, a signal without a handler gets its default
    // action, which either ignores it or ends the process. The work is only
    // dropped when the process ends.
    struct SignalPoller<'a, 'b, Fut, T>
    where
        Fut: Future<Output = Result<T, Errno>>,
    {
        ctx: &'a mut FunctionEnvMut<'b, WasiEnv>,
        pinned_work: Pin<Box<Fut>>,
    }
    impl<Fut, T> Future for SignalPoller<'_, '_, Fut, T>
    where
        Fut: Future<Output = Result<T, Errno>>,
    {
        type Output = Result<Fut::Output, WasiError>;
        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            // A few rounds catch the signals that arrive while a handler
            // runs. Signals that stay queued (a pending rewind) wait for the
            // next syscall; a new signal or the work wakes this poller.
            const SIGNAL_ROUNDS: usize = 4;

            if let Poll::Ready(res) = Pin::new(&mut self.pinned_work).poll(cx) {
                return Poll::Ready(Ok(res));
            }
            for _ in 0..SIGNAL_ROUNDS {
                // Subscribes only when the queue is empty, so no signal is missed
                if !self.ctx.data().thread.has_signals_or_subscribe(cx.waker()) {
                    return Poll::Pending;
                }
                match WasiEnv::process_signals_and_exit(self.ctx) {
                    Ok(Ok(_)) => {}
                    Ok(Err(err)) => {
                        return Poll::Ready(Err(WasiError::Exit(ExitCode::from(err))));
                    }
                    Err(err) => return Poll::Ready(Err(err)),
                }
                if let Some(exit_code) = self.ctx.data().should_exit() {
                    return Poll::Ready(Err(WasiError::Exit(exit_code)));
                }
                // Sigwakeup asks for pending dynamic-linking operations
                if let Err(err) = WasiEnv::do_pending_link_operations(self.ctx, false) {
                    return Poll::Ready(Err(err));
                }
            }
            self.ctx.data().thread.signals_subscribe(cx.waker());
            Poll::Pending
        }
    }

    // Block on the work
    let mut pinned_work = Box::pin(work);
    let tasks = env.tasks().clone();
    let poller = SignalPoller { ctx, pinned_work };
    block_on_with_timeout(&tasks, timeout, poller)
}

/// How a wait under [`AsyncifyPoller`] ended.
enum Waited<T> {
    /// The work finished with this value.
    Done(T),
    /// A guest signal handler ran first; the call returns EINTR.
    Interrupted,
}

/// Future that will be polled by asyncify methods
/// (the return value is what will be returned in rewind
///  or in the instant response)
pub type AsyncifyFuture = dyn Future<Output = Bytes> + Send + Sync + 'static;

// This poller will process any signals when the main working function is idle
struct AsyncifyPoller<'a, 'b, 'c, T, Fut>
where
    Fut: Future<Output = T> + Send + Sync + 'static,
{
    ctx: &'b mut FunctionEnvMut<'c, WasiEnv>,
    work: &'a mut Pin<Box<Fut>>,
    /// Whether a guest handler that ran ends the wait.
    after: AfterHandler,
}
impl<T, Fut> Future for AsyncifyPoller<'_, '_, '_, T, Fut>
where
    Fut: Future<Output = T> + Send + Sync + 'static,
{
    type Output = Result<Waited<T>, WasiError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if let Poll::Ready(res) = self.work.as_mut().poll(cx) {
            return Poll::Ready(Ok(Waited::Done(res)));
        }

        if let Err(err) = WasiEnv::do_pending_link_operations(self.ctx, false) {
            return Poll::Ready(Err(err));
        }

        let env = self.ctx.data();
        if let Some(forced_exit) = env.thread.try_join() {
            return Poll::Ready(Err(WasiError::Exit(forced_exit.unwrap_or_else(|err| {
                tracing::debug!("exit runtime error - {}", err);
                Errno::Child.into()
            }))));
        }
        if !env.replaced_by_exec && env.thread.has_signals_or_subscribe(cx.waker()) {
            // SIGKILL and a terminating signal without a handler end the process inside
            // process_signals_and_exit. After a guest handler, the wait ends with EINTR or
            // goes on by Linux's rule for the call (`after`); an ignored signal or a
            // host-only wake-up keeps it waiting.
            return match WasiEnv::process_signals_and_exit(self.ctx) {
                Ok(Ok(run)) if self.after.interrupts(run) => Poll::Ready(Ok(Waited::Interrupted)),
                Ok(Ok(_)) => {
                    // Re-subscribe so we get woken up for further signals as well
                    self.ctx.data().thread.signals_subscribe(cx.waker());
                    // Retry after Sigwakeup drain: dl ops may have started after the check above.
                    if let Err(err) = WasiEnv::do_pending_link_operations(self.ctx, false) {
                        return Poll::Ready(Err(err));
                    }
                    Poll::Pending
                }
                Ok(Err(err)) => Poll::Ready(Err(WasiError::Exit(ExitCode::from(err)))),
                Err(err) => Poll::Ready(Err(err)),
            };
        }
        Poll::Pending
    }
}

pub enum AsyncifyAction<'a, R> {
    /// Indicates that asyncify callback finished and the
    /// caller now has ownership of the ctx again
    Finish(FunctionEnvMut<'a, WasiEnv>, R),
    /// Indicates that asyncify should unwind by immediately exiting
    /// the current function
    Unwind,
    /// A guest signal handler ran before the work finished. The caller has the ctx
    /// again and returns EINTR (or waits again where POSIX restarts the call).
    Interrupted(FunctionEnvMut<'a, WasiEnv>),
}

/// Exponentially increasing backoff of CPU usage
///
/// Under certain conditions the process will exponentially backoff
/// using waits that either put the thread into a low usage state
/// or even underload the thread completely when deep sleep is enabled
///
/// The use-case for this is to handle rogue WASM processes that
/// generate excessively high CPU usage and need to be artificially
/// throttled
///
pub(crate) fn maybe_backoff<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
) -> Result<Result<FunctionEnvMut<'_, WasiEnv>, Errno>, WasiError> {
    let env = ctx.data();

    // Fast path that exits this high volume call if we do not have
    // exponential backoff enabled
    if env.enable_exponential_cpu_backoff.is_none() {
        return Ok(Ok(ctx));
    }

    // Determine if we need to do a backoff, if so lets do one
    if let Some(backoff) = env.process.acquire_cpu_backoff_token(env.tasks()) {
        tracing::trace!("exponential CPU backoff {:?}", backoff.backoff_time());
        match __asyncify_with_deep_sleep::<M, _, _>(ctx, AfterHandler::Restart, backoff)? {
            // A handler that ran during the backoff does not concern the call itself.
            AsyncifyAction::Finish(ctx, _) | AsyncifyAction::Interrupted(ctx) => Ok(Ok(ctx)),
            AsyncifyAction::Unwind => Ok(Err(Errno::Success)),
        }
    } else {
        Ok(Ok(ctx))
    }
}

/// Asyncify takes the current thread and blocks on the async runtime associated with it
/// thus allowed for asynchronous operations to execute. It has built in functionality
/// to (optionally) timeout the IO, force exit the process, callback signals and pump
/// synchronous IO engine
///
/// This will either return the `ctx` as the asyncify has completed successfully
/// or it will return an WasiError which will exit the WASM call using asyncify
/// and instead process it on a shared task
///
pub(crate) fn __asyncify_with_deep_sleep<M: MemorySize, T, Fut>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    after: AfterHandler,
    work: Fut,
) -> Result<AsyncifyAction<'_, T>, WasiError>
where
    T: serde::Serialize + serde::de::DeserializeOwned,
    Fut: Future<Output = T> + Send + Sync + 'static,
{
    // Determine the deep sleep time
    let deep_sleep_time = match ctx.data().enable_journal {
        true => Duration::from_micros(100),
        false => Duration::from_millis(50),
    };

    // Box up the trigger
    let mut trigger = Box::pin(work);

    // Define the work
    let tasks = ctx.data().tasks().clone();
    let work = async move {
        let env = ctx.data();

        // Create the deep sleeper
        // Deep sleep breaks the linker completely, as it expects other modules to catch the
        // signal for DL ops
        let tasks_for_deep_sleep = if env.enable_deep_sleep && env.inner().linker().is_none() {
            Some(env.tasks().clone())
        } else {
            None
        };

        let deep_sleep_wait = async {
            if let Some(tasks) = tasks_for_deep_sleep {
                tasks.sleep_now(deep_sleep_time).await
            } else {
                InfiniteSleep::default().await
            }
        };

        Ok(tokio::select! {
            // Inner wait with finializer
            res = AsyncifyPoller {
                ctx: &mut ctx,
                work: &mut trigger,
                after,
            } => {
                match res? {
                    Waited::Done(result) => AsyncifyAction::Finish(ctx, result),
                    Waited::Interrupted => AsyncifyAction::Interrupted(ctx),
                }
            },
            // Determines when and if we should go into a deep sleep
            _ = deep_sleep_wait => {
                let pid = ctx.data().pid();
                let tid = ctx.data().tid();

                // We put thread into a deep sleeping state and
                // notify anyone who is waiting for that
                let thread = ctx.data().thread.clone();
                thread.set_deep_sleeping(true);
                ctx.data().process.inner.1.notify_one();

                tracing::trace!(%pid, %tid, "thread entering deep sleep");
                deep_sleep::<M>(ctx, Box::pin(async move {
                    // After this wakes the background work or waking
                    // event has triggered and its time to result
                    let result = trigger.await;
                    tracing::trace!(%pid, %tid, "thread leaving deep sleep");
                    thread.set_deep_sleeping(false);
                    bincode::serde::encode_to_vec(&result, config::legacy()).unwrap().into()
                }))?;
                AsyncifyAction::Unwind
            },
        })
    };

    // Block until the work is finished or until we
    // unload the thread using asyncify
    block_on(work)
}

/// Asyncify takes the current thread and blocks on the async runtime associated with it
/// thus allowed for asynchronous operations to execute. It has built in functionality
/// to (optionally) timeout the IO, force exit the process, callback signals and pump
/// synchronous IO engine
pub(crate) fn __asyncify_light<T, Fut>(
    env: &WasiEnv,
    _timeout: Option<Duration>,
    work: Fut,
) -> WasiResult<T>
where
    T: 'static,
    Fut: Future<Output = Result<T, Errno>>,
{
    let snapshot_wait = wait_for_snapshot(env);

    // Block until the work is finished or until we
    // unload the thread using asyncify
    Ok(block_on(work))
}

/// Like [`__asyncify_light`], for a blocking read, recv or accept that a signal may
/// interrupt (on a pipe, socket or terminal; never on a regular file). A queued signal
/// ends the wait with `Errno::Intr` and stays queued; the syscall then calls
/// [`rerun_after_signals`], which runs it and tells whether the call goes on.
///
/// The work must not have consumed anything when it waits (a readv reads the iovecs
/// after the first without blocking), so dropping it loses no data.
pub(crate) fn __asyncify_light_until_signal<T, Fut>(env: &WasiEnv, work: Fut) -> WasiResult<T>
where
    Fut: Future<Output = Result<T, Errno>>,
{
    Ok(block_on_until_signal(&env.thread, work))
}

/// Blocks on `work` until it finishes or a signal is queued for this thread
/// (`Errno::Intr`, the signal stays queued).
fn block_on_until_signal<T, Fut>(thread: &WasiThread, work: Fut) -> Result<T, Errno>
where
    Fut: Future<Output = Result<T, Errno>>,
{
    struct UntilSignal<'a, Fut> {
        thread: &'a WasiThread,
        work: Pin<Box<Fut>>,
    }
    impl<T, Fut> Future for UntilSignal<'_, Fut>
    where
        Fut: Future<Output = Result<T, Errno>>,
    {
        type Output = Result<T, Errno>;
        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            if let Poll::Ready(res) = self.work.as_mut().poll(cx) {
                return Poll::Ready(res);
            }
            if self.thread.has_signals_or_subscribe(cx.waker()) {
                return Poll::Ready(Err(Errno::Intr));
            }
            Poll::Pending
        }
    }
    block_on(UntilSignal {
        thread,
        work: Box::pin(work),
    })
}

/// [`__asyncify_light_until_signal`] when `interruptible`, else [`__asyncify_light`].
pub(crate) fn __asyncify_light_maybe_until_signal<T, Fut>(
    env: &WasiEnv,
    interruptible: bool,
    work: Fut,
) -> WasiResult<T>
where
    T: 'static,
    Fut: Future<Output = Result<T, Errno>>,
{
    if interruptible {
        __asyncify_light_until_signal(env, work)
    } else {
        __asyncify_light(env, None, work)
    }
}

/// After a read, recv, accept or wait ended with EINTR: runs the queued signals and
/// tells whether the call goes on (no handler ran, or every handler that ran has
/// SA_RESTART) or returns EINTR. An EINTR with no signal queued is the host's own and
/// is returned.
pub(crate) fn rerun_after_signals(
    ctx: &mut FunctionEnvMut<'_, WasiEnv>,
) -> Result<bool, WasiError> {
    rerun_after_signals_unless(ctx, AfterHandler::InterruptUnlessRestart)
}

/// [`rerun_after_signals`] for a call that `after` tells when a handler ends it.
pub(crate) fn rerun_after_signals_unless(
    ctx: &mut FunctionEnvMut<'_, WasiEnv>,
    after: AfterHandler,
) -> Result<bool, WasiError> {
    if !ctx.data().thread.has_signals() {
        return Ok(false);
    }
    WasiEnv::do_pending_link_operations(ctx, false)?;
    match WasiEnv::process_signals_and_exit(ctx)? {
        Ok(run) => Ok(runs_again(run, after, ctx.data().thread.has_signals())),
        Err(_) => Ok(false),
    }
}

/// Whether a read, write, recv or accept runs again after its signals were processed: with
/// no handler, or when `after` lets it go on after those that ran. Never when no handler ran
/// and signals are still queued (process_signals leaves them for a pending rewind):
/// the next wait would end at once, and the call would spin. Each rerun thus follows
/// a signal that was taken off the queue.
fn runs_again(run: HandlerRun, after: AfterHandler, still_queued: bool) -> bool {
    if run == HandlerRun::None && still_queued {
        return false;
    }
    !after.interrupts(run)
}

#[cfg(test)]
mod rerun_tests {
    use super::*;
    use crate::os::task::{
        control_plane::{ControlPlaneConfig, WasiControlPlane},
        thread::WasiMemoryLayout,
    };
    use wasmer_types::ModuleHash;
    use wasmer_wasix_types::wasix::ThreadStartType;

    #[test]
    fn a_read_runs_again_only_after_a_signal_left_the_queue() {
        use AfterHandler::*;
        use HandlerRun::*;
        let read = |run, queued| runs_again(run, InterruptUnlessRestart, queued);
        assert!(read(None, false));
        assert!(read(Restarting, false) && read(Restarting, true));
        assert!(!read(Interrupting, false));
        assert!(!read(None, true));

        // a write that has written a part
        assert!(runs_again(None, Interrupt, false));
        assert!(!runs_again(Restarting, Interrupt, false));
    }

    /// The state #25's rewind guard can leave: signals that processing does not take
    /// off the queue. The syscall loop must end after one round with EINTR.
    #[test]
    fn a_read_whose_signals_stay_queued_ends_with_eintr_and_does_not_spin() {
        let plane = WasiControlPlane::new(ControlPlaneConfig {
            max_task_count: None,
            enable_asynchronous_threading: false,
            enable_exponential_cpu_backoff: None,
        });
        let process = plane.new_process(ModuleHash::random()).unwrap();
        let handle = process
            .new_thread(WasiMemoryLayout::default(), ThreadStartType::MainThread)
            .unwrap();
        let thread = handle.as_thread();
        thread.signal(Signal::Sigusr1);

        let again = || {
            let after = AfterHandler::InterruptUnlessRestart;
            runs_again(HandlerRun::None, after, thread.has_signals())
        };

        let mut rounds = 0;
        let res = loop {
            rounds += 1;
            assert!(
                rounds <= 2,
                "the read ran again with its signal still queued"
            );
            let res = block_on_until_signal(&thread, std::future::pending::<Result<(), Errno>>());
            // Processing that leaves the queue as it is, as process_signals does while a
            // rewind is pending.
            if res == Err(Errno::Intr) && again() {
                continue;
            }
            break res;
        };
        assert_eq!(res, Err(Errno::Intr));
        assert_eq!(rounds, 1);
        assert!(thread.has_signals());

        // Once processing takes the signal off the queue, the read runs again.
        thread.pop_signals();
        assert!(again());
    }
}

// This should be compiled away, it will simply wait forever however its never
// used by itself, normally this is passed into asyncify which will still abort
// the operating on timeouts, signals or other work due to a select! around the await
#[derive(Default)]
pub struct InfiniteSleep {}
impl std::future::Future for InfiniteSleep {
    type Output = ();
    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        Poll::Pending
    }
}

/// Performs an immutable operation on the socket while running in an asynchronous runtime
/// This has built in signal support
pub(crate) fn __sock_asyncify<T, F, Fut>(
    env: &WasiEnv,
    sock: WasiFd,
    rights: Rights,
    actor: F,
) -> Result<T, Errno>
where
    F: FnOnce(crate::net::socket::InodeSocket, Fd) -> Fut,
    Fut: std::future::Future<Output = Result<T, Errno>>,
{
    let fd_entry = __sock_check_rights(env, sock, rights)?;

    let mut work = {
        let inode = fd_entry.inode.clone();
        let tasks = env.tasks().clone();
        let mut guard = inode.write();
        match guard.deref_mut() {
            Kind::Socket { socket } => {
                // Clone the socket and release the lock
                let socket = socket.clone();
                drop(guard);

                // Start the work using the socket
                actor(socket, fd_entry)
            }
            _ => {
                return Err(Errno::Notsock);
            }
        }
    };

    // Block until the work is finished or until we
    // unload the thread using asyncify
    block_on(work)
}

/// Like [`__sock_asyncify`], for a blocking recv or accept that a signal may interrupt:
/// a queued signal ends the wait with `Errno::Intr` and stays queued, and the syscall
/// calls [`rerun_after_signals`]. The work must not have consumed anything when it waits.
pub(crate) fn __sock_asyncify_until_signal<T, F, Fut>(
    env: &WasiEnv,
    sock: WasiFd,
    rights: Rights,
    actor: F,
) -> Result<T, Errno>
where
    F: FnOnce(crate::net::socket::InodeSocket, Fd) -> Fut,
    Fut: std::future::Future<Output = Result<T, Errno>>,
{
    let fd_entry = __sock_check_rights(env, sock, rights)?;
    let work = {
        let inode = fd_entry.inode.clone();
        let mut guard = inode.write();
        match guard.deref_mut() {
            Kind::Socket { socket } => {
                let socket = socket.clone();
                drop(guard);
                actor(socket, fd_entry)
            }
            _ => return Err(Errno::Notsock),
        }
    };
    block_on_until_signal(&env.thread, work)
}

pub(crate) fn __sock_check_rights(
    env: &WasiEnv,
    sock: WasiFd,
    rights: Rights,
) -> Result<Fd, Errno> {
    let fd_entry = env.state.fs.get_fd(sock)?;
    if !rights.is_empty() && !fd_entry.inner.rights.contains(rights) {
        return Err(Errno::Access);
    }
    Ok(fd_entry)
}

/// Performs mutable work on a socket under an asynchronous runtime with
/// built in signal processing
pub(crate) fn __sock_asyncify_mut<T, F, Fut>(
    ctx: &'_ mut FunctionEnvMut<'_, WasiEnv>,
    sock: WasiFd,
    rights: Rights,
    actor: F,
) -> Result<T, Errno>
where
    F: FnOnce(crate::net::socket::InodeSocket, Fd) -> Fut,
    Fut: std::future::Future<Output = Result<T, Errno>>,
{
    let env = ctx.data();
    let tasks = env.tasks().clone();

    let fd_entry = env.state.fs.get_fd(sock)?;
    if !rights.is_empty() && !fd_entry.inner.rights.contains(rights) {
        return Err(Errno::Access);
    }

    let inode = fd_entry.inode.clone();
    let mut guard = inode.write();
    match guard.deref_mut() {
        Kind::Socket { socket } => {
            // Clone the socket and release the lock
            let socket = socket.clone();
            drop(guard);

            // Start the work using the socket
            let mut work = actor(socket, fd_entry);

            // Otherwise we block on the work and process it
            // using an asynchronou context
            block_on(work)
        }
        _ => Err(Errno::Notsock),
    }
}

/// Performs an immutable operation on the socket while running in an asynchronous runtime
/// This has built in signal support
pub(crate) fn __sock_actor<T, F>(
    ctx: &mut FunctionEnvMut<'_, WasiEnv>,
    sock: WasiFd,
    rights: Rights,
    actor: F,
) -> Result<T, Errno>
where
    T: 'static,
    F: FnOnce(crate::net::socket::InodeSocket, Fd) -> Result<T, Errno>,
{
    let env = ctx.data();
    let tasks = env.tasks().clone();

    let fd_entry = env.state.fs.get_fd(sock)?;
    if !rights.is_empty() && !fd_entry.inner.rights.contains(rights) {
        return Err(Errno::Access);
    }

    let inode = fd_entry.inode.clone();

    let tasks = env.tasks().clone();
    let mut guard = inode.write();
    match guard.deref_mut() {
        Kind::Socket { socket } => {
            // Clone the socket and release the lock
            let socket = socket.clone();
            drop(guard);

            // Start the work using the socket
            actor(socket, fd_entry)
        }
        _ => Err(Errno::Notsock),
    }
}

/// Performs mutable work on a socket under an asynchronous runtime with
/// built in signal processing
pub(crate) fn __sock_actor_mut<T, F>(
    ctx: &mut FunctionEnvMut<'_, WasiEnv>,
    sock: WasiFd,
    rights: Rights,
    actor: F,
) -> Result<T, Errno>
where
    T: 'static,
    F: FnOnce(crate::net::socket::InodeSocket, Fd) -> Result<T, Errno>,
{
    let env = ctx.data();
    let tasks = env.tasks().clone();

    let fd_entry = env.state.fs.get_fd(sock)?;
    if !rights.is_empty() && !fd_entry.inner.rights.contains(rights) {
        return Err(Errno::Access);
    }

    let inode = fd_entry.inode.clone();
    let mut guard = inode.write();
    match guard.deref_mut() {
        Kind::Socket { socket } => {
            // Clone the socket and release the lock
            let socket = socket.clone();
            drop(guard);

            // Start the work using the socket
            actor(socket, fd_entry)
        }
        _ => Err(Errno::Notsock),
    }
}

/// Replaces a socket with another socket in under an asynchronous runtime.
/// This is used for opening sockets or connecting sockets which changes
/// the fundamental state of the socket to another state machine
pub(crate) fn __sock_upgrade<'a, F, Fut>(
    ctx: &'a mut FunctionEnvMut<'_, WasiEnv>,
    sock: WasiFd,
    rights: Rights,
    actor: F,
) -> Result<(), Errno>
where
    F: FnOnce(crate::net::socket::InodeSocket, Fdflags) -> Fut,
    Fut: std::future::Future<Output = Result<Option<crate::net::socket::InodeSocket>, Errno>> + 'a,
{
    let env = ctx.data();
    let fd_entry = env.state.fs.get_fd(sock)?;
    if !rights.is_empty() && !fd_entry.inner.rights.contains(rights) {
        tracing::warn!(
            "wasi[{}:{}]::sock_upgrade(fd={}, rights={:?}) - failed - no access rights to upgrade",
            ctx.data().pid(),
            ctx.data().tid(),
            sock,
            rights
        );
        return Err(Errno::Access);
    }

    let tasks = env.tasks().clone();
    {
        let inode = fd_entry.inode;
        let mut guard = inode.write();
        match guard.deref_mut() {
            Kind::Socket { socket } => {
                let socket = socket.clone();
                drop(guard);

                // Start the work using the socket
                let work = actor(socket, fd_entry.inner.flags);

                // Block on the work and process it
                let res = block_on(work);
                let new_socket = res?;

                if let Some(mut new_socket) = new_socket {
                    let mut guard = inode.write();
                    match guard.deref_mut() {
                        Kind::Socket { socket, .. } => {
                            std::mem::swap(socket, &mut new_socket);
                        }
                        _ => {
                            tracing::warn!(
                                "wasi[{}:{}]::sock_upgrade(fd={}, rights={:?}) - failed - not a socket",
                                ctx.data().pid(),
                                ctx.data().tid(),
                                sock,
                                rights
                            );
                            return Err(Errno::Notsock);
                        }
                    }
                }
            }
            _ => {
                tracing::warn!(
                    "wasi[{}:{}]::sock_upgrade(fd={}, rights={:?}) - failed - not a socket",
                    ctx.data().pid(),
                    ctx.data().tid(),
                    sock,
                    rights
                );
                return Err(Errno::Notsock);
            }
        }
    }

    Ok(())
}

#[must_use]
pub(crate) fn write_buffer_array<M: MemorySize>(
    memory: &MemoryView,
    from: &[Vec<u8>],
    ptr_buffer: WasmPtr<WasmPtr<u8, M>, M>,
    buffer: WasmPtr<u8, M>,
) -> Errno {
    let ptrs = wasi_try_mem!(ptr_buffer.slice(memory, wasi_try!(to_offset::<M>(from.len()))));

    let mut current_buffer_offset = 0usize;
    for ((i, sub_buffer), ptr) in from.iter().enumerate().zip(ptrs.iter()) {
        let mut buf_offset = buffer.offset();
        buf_offset += wasi_try!(to_offset::<M>(current_buffer_offset));
        let new_ptr = WasmPtr::new(buf_offset);
        wasi_try_mem!(ptr.write(new_ptr));

        let data =
            wasi_try_mem!(new_ptr.slice(memory, wasi_try!(to_offset::<M>(sub_buffer.len()))));
        wasi_try_mem!(data.write_slice(sub_buffer));
        wasi_try_mem!(
            wasi_try_mem!(new_ptr.add_offset(wasi_try!(to_offset::<M>(sub_buffer.len()))))
                .write(memory, 0)
        );

        current_buffer_offset += sub_buffer.len() + 1;
    }

    Errno::Success
}

pub(crate) fn read_string_array<M: MemorySize>(
    memory: &MemoryView,
    ptrs: WasmPtr<WasmPtr<u8, M>, M>,
    count: M::Offset,
) -> Result<Vec<String>, Errno> {
    if ptrs.is_null() || count == M::ZERO {
        return Ok(vec![]);
    }

    let ptr_slice = ptrs.slice(memory, count).map_err(mem_error_to_wasi)?;
    let capacity = from_offset::<M>(count)?;
    let mut result = Vec::with_capacity(capacity);
    for ptr in ptr_slice.access().map_err(mem_error_to_wasi)?.iter() {
        let s = ptr
            .read_utf8_string_with_nul(memory)
            .map_err(mem_error_to_wasi)?;
        result.push(s);
    }
    Ok(result)
}

/// Reads an array of nul-terminated byte strings (such as `argv`) from guest
/// memory. The bytes are returned unchanged: unlike [`read_string_array`],
/// entries that are not valid UTF-8 are not rejected, as on a native exec.
pub(crate) fn read_bytes_array<M: MemorySize>(
    memory: &MemoryView,
    ptrs: WasmPtr<WasmPtr<u8, M>, M>,
    count: M::Offset,
) -> Result<Vec<Vec<u8>>, Errno> {
    if ptrs.is_null() || count == M::ZERO {
        return Ok(vec![]);
    }

    let ptr_slice = ptrs.slice(memory, count).map_err(mem_error_to_wasi)?;
    let capacity = from_offset::<M>(count)?;
    let mut result = Vec::with_capacity(capacity);
    for ptr in ptr_slice.access().map_err(mem_error_to_wasi)?.iter() {
        let bytes = ptr
            .read_until(memory, |&byte| byte == 0)
            .map_err(mem_error_to_wasi)?;
        result.push(bytes);
    }
    Ok(result)
}

pub(crate) fn parse_env_entries(envs: Vec<String>) -> Result<Vec<(String, String)>, Errno> {
    envs.into_iter()
        .map(|env| {
            let (key, value) = env.split_once('=').ok_or(Errno::Inval)?;
            Ok((key.to_string(), value.to_string()))
        })
        .collect()
}

pub(crate) fn parse_delimited_string_list(s: &str) -> Vec<String> {
    s.split(&['\n', '\r'])
        .map(|a| a.to_string())
        .filter(|a| !a.is_empty())
        .collect()
}

pub(crate) fn parse_delimited_exec_args(s: &str) -> Vec<String> {
    s.trim_end_matches(['\r', '\n'])
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The variables as the older calls hand them over: one line each. A value can have
/// lines as well (a function that bash exports, a text in a secret of a job), so a
/// line that does not start with a name goes on with the value before it.
pub(crate) fn parse_delimited_env_list(s: &str) -> Result<Vec<(String, String)>, Errno> {
    let is_name = |name: &str| {
        !name.is_empty()
            && !name.contains(|c: char| {
                c.is_whitespace() || c.is_control() || "\"'`(){}<>;|&$".contains(c)
            })
    };
    let mut entries: Vec<String> = Vec::new();
    for line in s.strip_suffix('\n').unwrap_or(s).split('\n') {
        let starts = line.split_once('=').is_some_and(|(name, _)| is_name(name));
        match entries.last_mut() {
            Some(value) if !starts => {
                value.push('\n');
                value.push_str(line);
            }
            None if line.is_empty() => {}
            _ => entries.push(line.to_string()),
        }
    }
    parse_env_entries(entries)
}

#[cfg(test)]
mod env_list_tests {
    use super::parse_delimited_env_list;

    #[test]
    fn a_line_without_a_name_belongs_to_the_value_before_it() {
        let pairs = |s: &str| parse_delimited_env_list(s).unwrap();
        let pair = |name: &str, value: &str| (name.to_string(), value.to_string());
        assert_eq!(pairs(""), []);
        assert_eq!(pairs("A=1\nB=\n"), [pair("A", "1"), pair("B", "")]);
        assert_eq!(
            pairs("BASH_FUNC_f%%=() {  local x=1;\n echo \"a=b\"\n}\nKEY=two\n\nlines\nC=c=d\n"),
            [
                pair("BASH_FUNC_f%%", "() {  local x=1;\n echo \"a=b\"\n}"),
                pair("KEY", "two\n\nlines"),
                pair("C", "c=d"),
            ]
        );
        assert!(parse_delimited_env_list("no name\nA=1").is_err());
    }
}

/// The time of day, as the times of a file have it.
pub(crate) fn get_current_time_in_nanos() -> Result<Timestamp, Errno> {
    let now = platform_clock_time_get(Snapshot0Clockid::Realtime, 1_000_000)?;
    Ok(now as Timestamp)
}

pub(crate) fn get_stack_lower(env: &WasiEnv) -> u64 {
    env.layout.stack_lower
}

pub(crate) fn get_stack_upper(env: &WasiEnv) -> u64 {
    env.layout.stack_upper
}

pub(crate) unsafe fn get_memory_stack_pointer(
    ctx: &mut FunctionEnvMut<'_, WasiEnv>,
) -> Result<u64, String> {
    // Get the current value of the stack pointer (which we will use
    // to save all of the stack)
    let stack_upper = get_stack_upper(ctx.data());
    let stack_pointer = if let Some(stack_pointer) = ctx
        .data()
        .inner()
        .main_module_instance_handles()
        .stack_pointer
        .clone()
    {
        match stack_pointer.get(ctx) {
            Value::I32(a) => a as u64,
            Value::I64(a) => a as u64,
            _ => stack_upper,
        }
    } else {
        return Err("failed to save stack: no __stack_pointer global".to_string());
    };
    Ok(stack_pointer)
}

pub(crate) unsafe fn get_memory_stack_offset(
    ctx: &mut FunctionEnvMut<'_, WasiEnv>,
) -> Result<u64, String> {
    let stack_upper = get_stack_upper(ctx.data());
    let stack_pointer = unsafe { get_memory_stack_pointer(ctx) }?;
    Ok(stack_upper - stack_pointer)
}

pub(crate) fn set_memory_stack_offset(
    env: &WasiEnv,
    store: &mut impl AsStoreMut,
    offset: u64,
) -> Result<(), String> {
    // Sets the stack pointer
    let stack_upper = get_stack_upper(env);
    let stack_pointer = stack_upper - offset;
    if let Some(stack_pointer_ptr) = env
        .inner()
        .main_module_instance_handles()
        .stack_pointer
        .clone()
    {
        match stack_pointer_ptr.get(store) {
            Value::I32(_) => {
                stack_pointer_ptr.set(store, Value::I32(stack_pointer as i32));
            }
            Value::I64(_) => {
                stack_pointer_ptr.set(store, Value::I64(stack_pointer as i64));
            }
            _ => {
                return Err(
                    "failed to save stack: __stack_pointer global is of an unknown type"
                        .to_string(),
                );
            }
        }
    } else {
        return Err("failed to save stack: no __stack_pointer global".to_string());
    }
    Ok(())
}

#[allow(dead_code)]
pub(crate) fn get_memory_stack<M: MemorySize>(
    env: &WasiEnv,
    store: &mut impl AsStoreMut,
) -> Result<BytesMut, String> {
    // Get the current value of the stack pointer (which we will use
    // to save all of the stack)
    let stack_base = get_stack_upper(env);
    let stack_pointer = if let Some(stack_pointer) = env
        .inner()
        .main_module_instance_handles()
        .stack_pointer
        .clone()
    {
        match stack_pointer.get(store) {
            Value::I32(a) => a as u64,
            Value::I64(a) => a as u64,
            _ => stack_base,
        }
    } else {
        return Err("failed to save stack: no __stack_pointer global".to_string());
    };
    let memory = env
        .try_memory_view(store)
        .ok_or_else(|| "unable to access the memory of the instance".to_string())?;
    let stack_offset = env.layout.stack_upper - stack_pointer;

    // Read the memory stack into a vector
    let memory_stack_ptr = WasmPtr::<u8, M>::new(
        stack_pointer
            .try_into()
            .map_err(|err| format!("failed to save stack: stack pointer overflow (stack_pointer={}, stack_lower={}, stack_upper={})", stack_offset, env.layout.stack_lower, env.layout.stack_upper))?,
    );

    memory_stack_ptr
        .slice(
            &memory,
            stack_offset
                .try_into()
                .map_err(|err| format!("failed to save stack: stack pointer overflow (stack_pointer={}, stack_lower={}, stack_upper={})", stack_offset, env.layout.stack_lower, env.layout.stack_upper))?,
        )
        .and_then(|memory_stack| memory_stack.read_to_bytes())
        .map_err(|err| format!("failed to read stack: {err}"))
}

#[allow(dead_code)]
pub(crate) fn set_memory_stack<M: MemorySize>(
    env: &WasiEnv,
    store: &mut impl AsStoreMut,
    stack: Bytes,
) -> Result<(), String> {
    // First we restore the memory stack
    let stack_upper = get_stack_upper(env);
    let stack_offset = stack.len() as u64;
    let stack_pointer = stack_upper - stack_offset;
    let stack_ptr = WasmPtr::<u8, M>::new(
        stack_pointer
            .try_into()
            .map_err(|_| "failed to restore stack: stack pointer overflow".to_string())?,
    );

    let memory = env
        .try_memory_view(store)
        .ok_or_else(|| "unable to set the stack pointer of the instance".to_string())?;
    stack_ptr
        .slice(
            &memory,
            stack_offset
                .try_into()
                .map_err(|_| "failed to restore stack: stack pointer overflow".to_string())?,
        )
        .and_then(|memory_stack| memory_stack.write_slice(&stack[..]))
        .map_err(|err| format!("failed to write stack: {err}"))?;

    // Set the stack pointer itself and return
    set_memory_stack_offset(env, store, stack_offset)?;
    Ok(())
}

/// Puts the process to deep sleep and wakes it again when
/// the supplied future completes
#[must_use = "you must return the result immediately so the stack can unwind"]
pub(crate) fn deep_sleep<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    trigger: Pin<Box<AsyncifyFuture>>,
) -> Result<(), WasiError> {
    // Grab all the globals and serialize them
    let store_data = crate::utils::store::capture_store_snapshot(&mut ctx.as_store_mut())
        .serialize()
        .unwrap();
    let store_data = Bytes::from(store_data);
    let thread_start = ctx.data().thread.thread_start_type();

    // Perform the unwind action
    let tasks = ctx.data().tasks().clone();
    let res = unwind::<M, _>(ctx, move |mut ctx, memory_stack, rewind_stack| {
        let memory_stack = memory_stack.freeze();
        let rewind_stack = rewind_stack.freeze();
        let thread_layout = ctx.data().thread.memory_layout().clone();

        // If journal'ing is enabled then we dump the stack into the journal
        if ctx.data().enable_journal {
            // Grab all the globals and serialize them
            let store_data = crate::utils::store::capture_store_snapshot(&mut ctx.as_store_mut())
                .serialize()
                .unwrap();
            let store_data = Bytes::from(store_data);

            tracing::trace!(
                "stack snapshot unwind (memory_stack={}, rewind_stack={}, store_data={})",
                memory_stack.len(),
                rewind_stack.len(),
                store_data.len(),
            );

            #[cfg(feature = "journal")]
            {
                // Write our thread state to the snapshot
                let tid = ctx.data().thread.tid();
                let thread_start = ctx.data().thread.thread_start_type();
                if let Err(err) = JournalEffector::save_thread_state::<M>(
                    &mut ctx,
                    tid,
                    memory_stack.clone(),
                    rewind_stack.clone(),
                    store_data.clone(),
                    thread_start,
                    thread_layout.clone(),
                ) {
                    return OnCalledAction::Trap(err.into());
                }
            }

            // If all the threads are now in a deep sleep state
            // then we can trigger the idle snapshot event
            let inner = ctx.data().process.inner.clone();
            let is_idle = {
                let mut guard = inner.0.lock().unwrap();
                guard.threads.values().all(WasiThread::is_deep_sleeping)
            };

            // When we idle the journal functionality may be set
            // will take a snapshot of the memory and threads so
            // that it can resumed.
            #[cfg(feature = "journal")]
            {
                if is_idle && ctx.data_mut().has_snapshot_trigger(SnapshotTrigger::Idle) {
                    let mut guard = inner.0.lock().unwrap();
                    if let Err(err) = JournalEffector::save_memory_and_snapshot(
                        &mut ctx,
                        &mut guard,
                        SnapshotTrigger::Idle,
                    ) {
                        return OnCalledAction::Trap(err.into());
                    }
                }
            }
        }

        // Schedule the process on the stack so that it can be resumed
        OnCalledAction::Trap(Box::new(WasiError::DeepSleep(DeepSleepWork {
            trigger,
            rewind: RewindState {
                memory_stack,
                rewind_stack,
                store_data,
                start: thread_start,
                layout: thread_layout,
                is_64bit: M::is_64bit(),
            },
        })))
    })?;

    // If there is an error then exit the process, otherwise we are done
    match res {
        Errno::Success => Ok(()),
        err => Err(WasiError::Exit(ExitCode::from(err))),
    }
}

/// The asyncify exports of the static module, when it was built with asyncify.
fn static_module_asyncify(env: &WasiEnv) -> Option<Asyncify> {
    env.inner()
        .static_module_instance_handles()
        .and_then(|handles| handles.asyncify.clone())
}

fn asyncify_err_to_errno(err: AsyncifyError) -> Errno {
    match err {
        AsyncifyError::Memory(err) => mem_error_to_wasi(err),
        AsyncifyError::InvalidData => Errno::Overflow,
        _ => Errno::Unknown,
    }
}

#[must_use = "you must return the result immediately so the stack can unwind"]
pub fn unwind<M: MemorySize, F>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    callback: F,
) -> Result<Errno, WasiError>
where
    F: FnOnce(FunctionEnvMut<'_, WasiEnv>, BytesMut, BytesMut) -> OnCalledAction
        + Send
        + Sync
        + 'static,
{
    // Get the current stack pointer (this will be used to determine the
    // upper limit of stack space remaining to unwind into)
    let (env, mut store) = ctx.data_and_store_mut();
    let memory_stack = match get_memory_stack::<M>(env, &mut store) {
        Ok(a) => a,
        Err(err) => {
            warn!("unable to get the memory stack - {}", err);
            return Err(WasiError::Exit(Errno::Unknown.into()));
        }
    };

    let env = ctx.data();
    let Some(asyncify) = static_module_asyncify(env) else {
        warn!("failed to unwind the stack because the module does not export asyncify");
        return Err(WasiError::Exit(Errno::Noexec.into()));
    };

    // The free part of the stack holds the asyncify data while unwinding
    let data = AsyncifyData {
        header: env.layout.stack_lower,
        end: env.layout.stack_upper - memory_stack.len() as u64,
    };
    wasi_try_ok!(
        asyncify
            .start_unwind(&mut ctx, data)
            .map_err(asyncify_err_to_errno)
    );

    // Set callback that will be invoked when this process finishes
    let env = ctx.data();
    let total_stack_space = env.layout.stack_size;
    let func = ctx.as_ref();
    trace!(
        stack_upper = env.layout.stack_upper,
        stack_lower = env.layout.stack_lower,
        "wasi[{}:{}]::unwinding (used_stack_space={} total_stack_space={})",
        ctx.data().pid(),
        ctx.data().tid(),
        memory_stack.len(),
        total_stack_space
    );
    ctx.data_mut().set_on_called(move |mut store| {
        let mut ctx = func.into_mut(&mut store);
        let saved = asyncify.stop_unwind(&mut ctx, data)?;
        let unwind_size = saved.end - saved.start;
        trace!(
            "wasi[{}:{}]::unwound (memory_stack_size={} unwind_size={})",
            ctx.data().pid(),
            ctx.data().tid(),
            memory_stack.len(),
            unwind_size
        );

        // Read the memory stack into a vector
        let memory = ctx
            .data()
            .try_memory_view(&ctx)
            .ok_or_else(|| "failed to save stack: stack pointer overflow - unable to access the memory of the instance".to_string())?;
        let unwind_stack_ptr = WasmPtr::<u8, M>::new(
            saved
                .start
                .try_into()
                .map_err(|_| "failed to save stack: stack pointer overflow".to_string())?,
        );
        let unwind_stack = unwind_stack_ptr
            .slice(
                &memory,
                unwind_size
                    .try_into()
                    .map_err(|_| "failed to save stack: stack pointer overflow".to_string())?,
            )
            .and_then(|memory_stack| memory_stack.read_to_bytes())
            .map_err(|err| format!("failed to read stack: {err}"))?;

        Ok(callback(ctx, memory_stack, unwind_stack))
    });

    // We need to exit the function so that it can unwind and then invoke the callback
    Ok(Errno::Success)
}

// NOTE: not tracing-instrumented because [`rewind_ext`] already is.
#[must_use = "the action must be passed to the call loop"]
pub fn rewind<M: MemorySize, T>(
    mut ctx: FunctionEnvMut<WasiEnv>,
    memory_stack: Option<Bytes>,
    rewind_stack: Bytes,
    store_data: Bytes,
    result: T,
) -> Errno
where
    T: serde::Serialize,
{
    let rewind_result = bincode::serde::encode_to_vec(&result, config::legacy())
        .unwrap()
        .into();
    rewind_ext::<M>(
        &mut ctx,
        memory_stack,
        rewind_stack,
        store_data,
        RewindResultType::RewindWithResult(rewind_result),
    )
}

#[instrument(level = "trace", skip_all, fields(rewind_stack_len = rewind_stack.len(), store_data_len = store_data.len()))]
#[must_use = "the action must be passed to the call loop"]
pub fn rewind_ext<M: MemorySize>(
    ctx: &mut FunctionEnvMut<WasiEnv>,
    memory_stack: Option<Bytes>,
    rewind_stack: Bytes,
    store_data: Bytes,
    rewind_result: RewindResultType,
) -> Errno {
    // Store the memory stack so that it can be restored later
    ctx.data_mut().thread.set_rewind(RewindResult {
        memory_stack,
        rewind_result,
    });

    // Deserialize the store data back into a snapshot
    let store_snapshot = match StoreSnapshot::deserialize(&store_data[..]) {
        Ok(a) => a,
        Err(err) => {
            warn!("snapshot restore failed - the store snapshot could not be deserialized");
            return Errno::Unknown;
        }
    };
    crate::utils::store::restore_store_snapshot(ctx, &store_snapshot);
    let env = ctx.data();
    let memory = match env.try_memory_view(&ctx) {
        Some(v) => v,
        None => {
            warn!("snapshot restore failed - unable to access the memory of the instance");
            return Errno::Unknown;
        }
    };

    let Some(asyncify) = static_module_asyncify(env) else {
        warn!("failed to rewind the stack because the module does not export asyncify");
        return Errno::Noexec;
    };

    // The stack space holds the asyncify data while rewinding
    let data = AsyncifyData {
        header: env.layout.stack_lower,
        end: env.layout.stack_upper,
    };
    let rewind_data_start = data.header + asyncify.header_size();
    let rewind_data_end = rewind_data_start + (rewind_stack.len() as u64);
    if rewind_data_end > env.layout.stack_upper {
        warn!(
            "attempting to rewind a stack bigger than the allocated stack space ({} > {})",
            rewind_data_end, env.layout.stack_upper
        );
        return Errno::Overflow;
    }

    // Copy the data to the address
    let rewind_stack_ptr = WasmPtr::<u8, M>::new(wasi_try!(
        rewind_data_start.try_into().map_err(|_| Errno::Overflow)
    ));
    wasi_try_mem!(
        rewind_stack_ptr
            .slice(
                &memory,
                wasi_try!(rewind_stack.len().try_into().map_err(|_| Errno::Overflow))
            )
            .and_then(|stack| { stack.write_slice(&rewind_stack[..]) })
    );

    // Invoke the callback that will prepare to rewind
    wasi_try!(
        asyncify
            .start_rewind(ctx, data, rewind_stack.len() as u64)
            .map_err(asyncify_err_to_errno)
    );

    Errno::Success
}

pub fn rewind_ext2(
    ctx: &mut FunctionEnvMut<WasiEnv>,
    rewind_state: RewindStateOption,
) -> Result<(), ExitCode> {
    if let Some((rewind_state, rewind_result)) = rewind_state {
        tracing::trace!("Rewinding");
        let errno = if rewind_state.is_64bit {
            crate::rewind_ext::<wasmer_types::Memory64>(
                ctx,
                Some(rewind_state.memory_stack),
                rewind_state.rewind_stack,
                rewind_state.store_data,
                rewind_result,
            )
        } else {
            crate::rewind_ext::<wasmer_types::Memory32>(
                ctx,
                Some(rewind_state.memory_stack),
                rewind_state.rewind_stack,
                rewind_state.store_data,
                rewind_result,
            )
        };

        if errno != Errno::Success {
            let exit_code = ExitCode::from(errno);
            ctx.data().blocking_on_exit(Some(exit_code));
            return Err(exit_code);
        }
    }

    Ok(())
}

pub fn anyhow_err_to_runtime_err(err: anyhow::Error) -> WasiRuntimeError {
    WasiRuntimeError::Runtime(RuntimeError::user(err.into()))
}

pub(crate) unsafe fn handle_rewind<M: MemorySize, T>(
    ctx: &mut FunctionEnvMut<'_, WasiEnv>,
) -> Result<Option<T>, WasiError>
where
    T: serde::de::DeserializeOwned,
{
    Ok(unsafe { handle_rewind_ext::<M, T>(ctx, HandleRewindType::ResultDriven) }?.flatten())
}

pub(crate) enum HandleRewindType {
    /// Handle rewind types that have a result to be processed
    ResultDriven,
    /// Handle rewind types that are result-less (generally these
    /// are caused by snapshot events)
    ResultLess,
}

pub(crate) unsafe fn handle_rewind_ext_with_default<M: MemorySize, T>(
    ctx: &mut FunctionEnvMut<'_, WasiEnv>,
    type_: HandleRewindType,
) -> Result<Option<T>, WasiError>
where
    T: serde::de::DeserializeOwned + Default,
{
    let ret = unsafe { handle_rewind_ext::<M, T>(ctx, type_) }?;
    Ok(ret.unwrap_or_default())
}

pub(crate) unsafe fn handle_rewind_ext<M: MemorySize, T>(
    ctx: &mut FunctionEnvMut<'_, WasiEnv>,
    type_: HandleRewindType,
) -> Result<Option<Option<T>>, WasiError>
where
    T: serde::de::DeserializeOwned,
{
    let env = ctx.data();
    if !env.thread.has_rewind_of_type(type_) {
        return Ok(None);
    };

    // If the stack has been restored
    let tid = env.tid();
    let pid = env.pid();
    if let Some(result) = ctx.data_mut().thread.take_rewind() {
        // Deserialize the result
        let memory_stack = result.memory_stack;

        // Notify asyncify that we are no longer rewinding
        let Some(asyncify) = static_module_asyncify(ctx.data()) else {
            warn!("failed to handle rewind because the module does not export asyncify");
            return Ok(Some(None));
        };
        if let Err(err) = asyncify.stop_rewind(ctx) {
            warn!("failed to stop rewinding the stack - {err}");
        }

        // Restore the memory stack
        let (env, mut store) = ctx.data_and_store_mut();
        if let Some(memory_stack) = memory_stack {
            set_memory_stack::<M>(env, &mut store, memory_stack);
        }

        Ok(match result.rewind_result {
            RewindResultType::RewindRestart => {
                tracing::trace!(%pid, %tid, "rewind for syscall restart");
                None
            }
            RewindResultType::RewindWithoutResult => {
                tracing::trace!(%pid, %tid, "rewind with no result");
                Some(None)
            }
            RewindResultType::RewindWithResult(rewind_result) => {
                tracing::trace!(%pid, %tid, "rewind with result (data={})", rewind_result.len());
                let (ret, _) =
                    match bincode::serde::decode_from_slice(&rewind_result, config::legacy()) {
                        Ok(ret) => ret,
                        Err(err) => {
                            // The saved result belongs to another call: the stack was
                            // rewound into a syscall other than the one that suspended
                            // it. The process cannot continue, but the host must not
                            // panic for it.
                            tracing::error!(
                                %pid,
                                %tid,
                                %err,
                                "the rewind result does not fit this syscall"
                            );
                            return Err(WasiError::Exit(Errno::Fault.into()));
                        }
                    };
                Some(Some(ret))
            }
        })
    } else {
        tracing::trace!(%pid, %tid, "rewind miss");
        Ok(Some(None))
    }
}

// Function to prepare the WASI environment
pub(crate) fn _prepare_wasi(
    wasi_env: &mut WasiEnv,
    args: Option<Vec<Vec<u8>>>,
    envs: Option<Vec<(String, String)>>,
    signals: Option<Vec<SignalDisposition>>,
) {
    // A new image starts without handlers: its libc reports its own (exec, spawn).
    *wasi_env.state.sigactions.lock().unwrap() = Default::default();
    // The new program gets a new memory: none of the old mappings exist.
    *wasi_env.state.mmaps.lock().unwrap() = Default::default();

    // Swap out the arguments with the new ones
    if let Some(args) = args {
        *wasi_env.state.args.lock().unwrap() = args;
    }

    // A new program image: the saved ids become the effective ones, and a
    // parent may no longer move the process to another group.
    wasi_env.state.exec_credentials();
    wasi_env.process.lock().has_execd = true;

    // The list is the whole environment of the program, as execve and posix_spawn
    // define it: a variable that the caller unset stays unset. An empty list keeps
    // the environment, because system() and execv() of the wasix-libc releases up
    // to 2026-10-02 pass one and mean "the same as mine".
    if let Some(envs) = envs.filter(|envs| !envs.is_empty()) {
        let envs = envs
            .into_iter()
            .map(|(key, val)| (key, val.into_bytes()))
            .collect();
        *wasi_env.state.envs.lock().unwrap() = conv_env_vars(envs);
    }

    if let Some(signals) = signals {
        let mut guard = wasi_env.state.signals.lock().unwrap();
        for signal in signals {
            guard.insert(signal.sig, signal.disp);
        }
        drop(guard);
    }
}

pub(crate) fn conv_spawn_err_to_errno(err: &SpawnError) -> Errno {
    match err {
        SpawnError::AccessDenied => Errno::Access,
        // A file that exists but holds nothing this runtime can execute is
        // ENOEXEC, as a file that is neither ELF nor a script is on Unix.
        SpawnError::Unsupported
        | SpawnError::InvalidShebang { .. }
        | SpawnError::CompileError { .. }
        | SpawnError::InvalidWasmer
        | SpawnError::ModuleLoad { .. } => Errno::Noexec,
        SpawnError::ShebangLoop => Errno::Loop,
        _ if err.is_not_found() => Errno::Noent,
        _ => Errno::Inval,
    }
}

pub(crate) fn conv_spawn_err_to_exit_code(err: &SpawnError) -> ExitCode {
    conv_spawn_err_to_errno(err).into()
}
