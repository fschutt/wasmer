//! WARNING: the API exposed here is unstable and very experimental.  Certain things are not ready
//! yet and may be broken in patch releases.  If you're using this and have any specific needs,
//! please [let us know here](https://github.com/wasmerio/wasmer/issues/583) or by filing an issue.
//!
//! Wasmer always has a virtual root directory located at `/` at which all pre-opened directories can
//! be found.  It's possible to traverse between preopened directories this way as well (for example
//! `preopen-dir1/../preopen-dir2`).
//!
//! A preopened directory is a directory or directory + name combination passed into the
//! `generate_import_object` function.  These are directories that the caller has given
//! the WASI module permission to access.
//!
//! You can implement `VirtualFile` for your own types to get custom behavior and extend WASI, see the
//! [WASI plugin example](https://github.com/wasmerio/wasmer/blob/main/examples/plugin.rs).

#![allow(clippy::cognitive_complexity, clippy::too_many_arguments)]

mod builder;
pub mod context_switching;
mod env;
mod func_env;
mod handles;
mod instantiate;
mod linker;
pub(crate) mod file_futexes;
pub(crate) mod mmap;
pub(crate) mod sysv_shm;
mod types;

use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    sync::{Arc, Mutex},
    task::Waker,
    time::Duration,
};

use virtual_fs::{FileOpener, FileSystem, FsError, OpenOptions, VirtualFile};
use wasmer_wasix_types::wasi::{
    Disposition, Errno, Fd as WasiFd, Rights, Signal, Snapshot0Clockid,
};

pub use self::{
    builder::*,
    env::{WasiEnv, WasiEnvInit, WasiModuleInstanceHandles, WasiModuleTreeHandles},
    func_env::WasiFunctionEnv,
    types::*,
};
pub use crate::fs::{InodeGuard, InodeWeakGuard};
use crate::{
    fs::{WasiFs, WasiFsRoot, WasiInodes, WasiStateFileGuard, fs_error_into_wasi_err},
    syscalls::types::*,
    utils::WasiParkingLot,
};
pub(crate) use handles::*;
pub(crate) use linker::*;

/// all the rights enabled
pub const ALL_RIGHTS: Rights = Rights::all();

#[allow(dead_code)]
struct WasiStateOpener {
    root_fs: WasiFsRoot,
}

impl FileOpener for WasiStateOpener {
    fn open(
        &self,
        path: &Path,
        conf: &virtual_fs::OpenOptionsConfig,
    ) -> virtual_fs::Result<Box<dyn VirtualFile + Send + Sync + 'static>> {
        let mut new_options = self.root_fs.new_open_options();
        new_options.options(conf.clone());
        new_options.open(path)
    }
}

/// Represents a futex which will make threads wait for completion in a more
/// CPU efficient manner
#[derive(Debug, Default)]
pub struct WasiFutex {
    pub(crate) wakers: BTreeMap<u64, Option<Waker>>,
}

/// Structure that holds the state of BUS calls to this process and from
/// this process. BUS calls are the equivalent of RPC's with support
/// for all the major serializers
#[derive(Debug, Default)]
pub struct WasiBusState {
    poll_waker: WasiParkingLot,
}

impl WasiBusState {
    /// Gets a reference to the waker that can be used for
    /// asynchronous calls
    // TODO: review allow...
    #[allow(dead_code)]
    pub fn get_poll_waker(&self) -> Waker {
        self.poll_waker.get_waker()
    }

    /// Wakes one of the reactors thats currently waiting
    // TODO: review allow...
    #[allow(dead_code)]
    pub fn poll_wake(&self) {
        self.poll_waker.wake()
    }

    /// Will wait until either the reactor is triggered
    /// or the timeout occurs
    // TODO: review allow...
    #[allow(dead_code)]
    pub fn poll_wait(&self, timeout: Duration) -> bool {
        self.poll_waker.wait(timeout)
    }
}

/// Stores the state of the futexes
#[derive(Debug, Default)]
pub(crate) struct WasiFutexState {
    pub poller_seed: u64,
    pub futexes: HashMap<u64, WasiFutex>,
}

/// The user and group id an instance runs as unless it is given others.
pub const DEFAULT_UID: u32 = 1000;
/// See [`DEFAULT_UID`].
pub const DEFAULT_GID: u32 = 1000;
/// The id a file shows for an owner the instance does not map, as Linux's
/// `overflowuid`/`overflowgid` ("nobody").
pub const OVERFLOW_ID: u32 = 65534;

/// The credentials of an instance that runs as `uid`:`gid`.
pub fn credentials_for(uid: u32, gid: u32) -> wasmer_wasix_types::wasi::Credentials {
    wasmer_wasix_types::wasi::Credentials {
        uid,
        gid,
        euid: uid,
        egid: gid,
        suid: uid,
        sgid: gid,
    }
}

/// Top level data type containing all* the state with which WASI can
/// interact.
///
/// * The contents of files are not stored and may be modified by
///   other, concurrently running programs.  Data such as the contents
///   of directories are lazily loaded.
#[derive(Debug)]
pub(crate) struct WasiState {
    pub secret: [u8; 32],

    pub fs: WasiFs,
    pub inodes: WasiInodes,
    pub futexs: Mutex<WasiFutexState>,
    /// The guest's memory mappings (`mmap`); a fork copies them.
    pub(crate) mmaps: Mutex<mmap::MmapTable>,
    pub clock_offset: Mutex<HashMap<Snapshot0Clockid, i64>>,
    /// The program arguments, as raw bytes: like `envs`, they need not be
    /// valid UTF-8.
    pub args: Mutex<Vec<Vec<u8>>>,
    pub envs: Mutex<Vec<Vec<u8>>>,
    pub signals: Mutex<HashMap<Signal, Disposition>>,
    /// Whether this *process* has registered a signal handler callback.
    ///
    /// `WasiModuleInstanceHandles::signal_set` only records whether the
    /// instance doing the asking registered one, and every spawned thread gets
    /// its own instance. Signals are delivered to all of a process's threads,
    /// so a per-instance flag makes sibling threads believe the program handles
    /// no signals and apply the runtime's default disposition -- terminating a
    /// process that does in fact have a handler installed.
    pub signal_handler_registered: std::sync::atomic::AtomicBool,
    /// Which signals the guest handles and which handlers have SA_RESTART, as its libc
    /// reported them through `proc_sigaction`.
    pub sigactions: Mutex<crate::os::task::signal::SigactionTable>,
    /// The file mode creation mask of the process (`proc_umask`).
    pub umask: std::sync::atomic::AtomicU32,
    /// The real, effective and saved user and group ids of the process.
    /// Children inherit them; `proc_credentials_set` changes them. Read them
    /// with [`Self::credentials`].
    pub credentials: Arc<Mutex<wasmer_wasix_types::wasi::Credentials>>,
    /// The user and group the instance started as. A host file of the
    /// engine's own user shows these ids, as a Linux user namespace maps one
    /// outside id to one inside; a later `proc_credentials_set` does not move
    /// the mapping.
    pub instance_ids: (u32, u32),

    // TODO: should not be here, since this requires active work to resolve.
    // State should only hold active runtime state that can be reproducibly re-created.
    pub preopen: Vec<String>,
}

impl WasiState {
    // fn new(fs: WasiFs, inodes: Arc<RwLock<WasiInodes>>) -> Self {
    //     WasiState {
    //         fs,
    //         secret: rand::thread_rng().gen::<[u8; 32]>(),
    //         inodes,
    //         args: Vec::new(),
    //         preopen: Vec::new(),
    //         threading: Default::default(),
    //         futexs: Default::default(),
    //         clock_offset: Default::default(),
    //         envs: Vec::new(),
    //     }
    // }
}

// Implementations of direct to FS calls so that we can easily change their implementation
impl WasiState {
    pub(crate) fn fs_list_dir<P: AsRef<Path>>(
        &self,
        path: P,
    ) -> Result<Vec<virtual_fs::ListedEntry>, Errno> {
        self.fs
            .root_fs
            .list_dir(path.as_ref())
            .map_err(fs_error_into_wasi_err)
    }

    pub(crate) fn fs_create_dir<P: AsRef<Path>>(&self, path: P) -> Result<(), Errno> {
        self.fs_create_dir_mode(path, None)
    }

    /// Creates a directory, with the permission bits `mode` when given, and
    /// records the process's effective ids as its owner.
    pub(crate) fn fs_create_dir_mode<P: AsRef<Path>>(
        &self,
        path: P,
        mode: Option<u32>,
    ) -> Result<(), Errno> {
        let path = path.as_ref();
        match mode {
            Some(mode) => self.fs.root_fs.create_dir_mode(path, mode),
            None => self.fs.root_fs.create_dir(path),
        }
        .map_err(fs_error_into_wasi_err)?;
        self.record_creator(path);
        Ok(())
    }

    /// Records the process's effective uid and gid as the owner of `path`,
    /// which it has just created: what `stat` shows for it from then on, also
    /// after a later `proc_credentials_set`. A file system that keeps no
    /// owners shows the instance's ids instead.
    pub(crate) fn record_creator(&self, path: &Path) {
        let creds = self.credentials();
        match self.fs.root_fs.set_owner(path, creds.euid, creds.egid) {
            Ok(()) | Err(virtual_fs::FsError::Unsupported) => {}
            Err(err) => {
                tracing::debug!(path = %path.display(), %err, "the owner of a new file was not recorded")
            }
        }
    }

    pub(crate) fn fs_remove_dir<P: AsRef<Path>>(&self, path: P) -> Result<(), Errno> {
        self.fs
            .root_fs
            .remove_dir(path.as_ref())
            .map_err(fs_error_into_wasi_err)
    }

    pub(crate) async fn fs_rename<P: AsRef<Path>, Q: AsRef<Path>>(
        &self,
        from: P,
        to: Q,
    ) -> Result<(), Errno> {
        self.fs
            .root_fs
            .rename(from.as_ref(), to.as_ref())
            .await
            .map_err(fs_error_into_wasi_err)
    }

    pub(crate) fn fs_remove_file<P: AsRef<Path>>(&self, path: P) -> Result<(), Errno> {
        self.fs
            .root_fs
            .remove_file(path.as_ref())
            .map_err(fs_error_into_wasi_err)
    }

    pub(crate) fn fs_new_open_options(&self) -> OpenOptions<'_> {
        self.fs.root_fs.new_open_options()
    }

    /// Get the `VirtualFile` object at stdout
    pub fn stdout(&self) -> Result<Option<Box<dyn VirtualFile + Send + Sync + 'static>>, FsError> {
        self.std_dev_get(__WASI_STDOUT_FILENO)
    }

    /// Get the `VirtualFile` object at stderr
    pub fn stderr(&self) -> Result<Option<Box<dyn VirtualFile + Send + Sync + 'static>>, FsError> {
        self.std_dev_get(__WASI_STDERR_FILENO)
    }

    /// Get the `VirtualFile` object at stdin
    pub fn stdin(&self) -> Result<Option<Box<dyn VirtualFile + Send + Sync + 'static>>, FsError> {
        self.std_dev_get(__WASI_STDIN_FILENO)
    }

    /// Internal helper function to get a standard device handle.
    /// Expects one of `__WASI_STDIN_FILENO`, `__WASI_STDOUT_FILENO`, `__WASI_STDERR_FILENO`.
    fn std_dev_get(
        &self,
        fd: WasiFd,
    ) -> Result<Option<Box<dyn VirtualFile + Send + Sync + 'static>>, FsError> {
        let ret = WasiStateFileGuard::new(self, fd)?.map(|a| {
            let ret = Box::new(a);
            let ret: Box<dyn VirtualFile + Send + Sync + 'static> = ret;
            ret
        });
        Ok(ret)
    }

    /// The real, effective and saved ids the process runs with now.
    pub fn credentials(&self) -> wasmer_wasix_types::wasi::Credentials {
        *self.credentials.lock().unwrap()
    }

    /// What `execve` does to the ids: the saved ids become the effective
    /// ones.
    pub(crate) fn exec_credentials(&self) {
        let mut creds = self.credentials.lock().unwrap();
        creds.suid = creds.euid;
        creds.sgid = creds.egid;
    }

    /// Forking the WasiState is used when either fork or vfork is called
    pub fn fork(&self) -> Self {
        WasiState {
            fs: self.fs.fork(),
            secret: self.secret,
            inodes: self.inodes.clone(),
            futexs: Default::default(),
            mmaps: Mutex::new(self.mmaps.lock().unwrap().clone()),
            clock_offset: Mutex::new(self.clock_offset.lock().unwrap().clone()),
            args: Mutex::new(self.args.lock().unwrap().clone()),
            envs: Mutex::new(self.envs.lock().unwrap().clone()),
            signals: Mutex::new(self.signals.lock().unwrap().clone()),
            // A forked process re-registers from its own instance.
            signal_handler_registered: std::sync::atomic::AtomicBool::new(false),
            // A fork keeps its parent's handlers.
            sigactions: Mutex::new(*self.sigactions.lock().unwrap()),
            umask: self.umask.load(std::sync::atomic::Ordering::SeqCst).into(),
            credentials: Arc::new(Mutex::new(self.credentials())),
            instance_ids: self.instance_ids,
            preopen: self.preopen.clone(),
        }
    }
}
