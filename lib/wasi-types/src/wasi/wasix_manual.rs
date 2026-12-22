#[cfg(feature = "enable-serde")]
use serde::{Deserialize, Serialize};
use std::mem::MaybeUninit;

use wasmer::{FromToNativeWasmType, MemorySize, ValueType};

use super::{
    Errno, ErrnoSignal, EventFdReadwrite, Eventtype, Fd, JoinStatusType, ProcSpawnFdOp, Signal,
    SignalDisposition, Snapshot0SubscriptionClock, SubscriptionClock, SubscriptionFsReadwrite,
    Userdata,
};

/// Thread local key
pub type TlKey = u32;
/// Thread local value
pub type TlVal = u64;
/// Thread local user data (associated with the value)
pub type TlUser = u64;
/// Long size used by checkpoints
pub type Longsize = u64;

/// The contents of a `subscription`, snapshot0 version.
#[repr(C)]
#[derive(Clone, Copy)]
pub union Snapshot0SubscriptionUnion {
    pub clock: Snapshot0SubscriptionClock,
    pub fd_readwrite: SubscriptionFsReadwrite,
}
/// The contents of a `subscription`.
#[repr(C)]
#[derive(Clone, Copy)]
pub union SubscriptionUnion {
    pub clock: SubscriptionClock,
    pub fd_readwrite: SubscriptionFsReadwrite,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct Snapshot0Subscription {
    pub userdata: Userdata,
    pub type_: Eventtype,
    pub u: Snapshot0SubscriptionUnion,
}
impl core::fmt::Debug for Snapshot0Subscription {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Snapshot0Subscription")
            .field("userdata", &self.userdata)
            .field("type", &self.type_)
            .finish()
    }
}
#[repr(C)]
#[derive(Copy, Clone)]
pub struct Subscription {
    pub userdata: Userdata,
    pub type_: Eventtype,
    pub data: SubscriptionUnion,
}
impl core::fmt::Debug for Subscription {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Subscription")
            .field("userdata", &self.userdata)
            .field("type", &self.type_)
            .finish()
    }
}

impl From<Snapshot0Subscription> for Subscription {
    fn from(other: Snapshot0Subscription) -> Self {
        Self {
            userdata: other.userdata,
            type_: other.type_,
            data: match other.type_ {
                Eventtype::Clock => SubscriptionUnion {
                    clock: unsafe {
                        SubscriptionClock {
                            clock_id: other.u.clock.id.into(),
                            timeout: other.u.clock.timeout,
                            precision: other.u.clock.precision,
                            flags: other.u.clock.flags,
                        }
                    },
                },
                Eventtype::FdRead => SubscriptionUnion {
                    fd_readwrite: unsafe { other.u.fd_readwrite },
                },
                Eventtype::FdWrite => SubscriptionUnion {
                    fd_readwrite: unsafe { other.u.fd_readwrite },
                },
                Eventtype::Unknown => SubscriptionUnion {
                    fd_readwrite: SubscriptionFsReadwrite {
                        file_descriptor: u32::MAX,
                    },
                },
            },
        }
    }
}

/// The contents of an `event`.
#[repr(C)]
#[derive(Clone, Copy)]
pub union EventUnion {
    pub clock: u8,
    pub fd_readwrite: EventFdReadwrite,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(C)]
pub struct StackSnapshot {
    pub user: u64,
    // The hash is defined as two u64s in wasix-libc, so we must do the same
    // here to make sure the alignment and padding are the same.
    pub hash_lower: u64,
    pub hash_upper: u64,
}

impl StackSnapshot {
    pub fn new(user: u64, hash: u128) -> Self {
        Self {
            user,
            hash_lower: (hash & 0xffff_ffff_ffff_ffff) as u64,
            hash_upper: (hash >> 64) as u64,
        }
    }

    pub fn hash(&self) -> u128 {
        ((self.hash_upper as u128) << 64) | (self.hash_lower as u128)
    }
}

#[test]
fn snapshot_hash_roundtrip() {
    let hash = 0x1234_5678_90ab_cdef_0987_6543_fedc_ba12;
    let snapshot = StackSnapshot::new(0, hash);
    assert_eq!(snapshot.hash(), hash);
}

/// An event that occurred.
#[repr(C)]
#[derive(Copy, Clone)]
pub struct Event {
    /// User-provided value that got attached to `subscription::userdata`.
    pub userdata: Userdata,
    /// If non-zero, an error that occurred while processing the subscription request.
    pub error: Errno,
    /// Type of event that was triggered
    pub type_: Eventtype,
    /// The type of the event that occurred, and the contents of the event
    pub u: EventUnion,
}
impl core::fmt::Debug for Event {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Event")
            .field("userdata", &self.userdata)
            .field("error", &self.error)
            .field("type", &self.type_)
            .finish()
    }
}
/// An event that occurred.
#[repr(C)]
#[derive(Copy, Clone)]
pub struct Snapshot0Event {
    /// User-provided value that got attached to `subscription::userdata`.
    pub userdata: Userdata,
    /// If non-zero, an error that occurred while processing the subscription request.
    pub error: Errno,
    /// The type of event that occurred
    pub type_: Eventtype,
    /// The contents of the event, if it is an `eventtype::fd_read` or
    /// `eventtype::fd_write`. `eventtype::clock` events ignore this field.
    pub fd_readwrite: EventFdReadwrite,
}
impl core::fmt::Debug for Snapshot0Event {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Snapshot0Event")
            .field("userdata", &self.userdata)
            .field("error", &self.error)
            .field("type", &self.type_)
            .field("fd-readwrite", &self.fd_readwrite)
            .finish()
    }
}

unsafe impl ValueType for Snapshot0Subscription {
    #[inline]
    fn zero_padding_bytes(&self, _bytes: &mut [MaybeUninit<u8>]) {}
}

unsafe impl ValueType for Snapshot0Event {
    #[inline]
    fn zero_padding_bytes(&self, _bytes: &mut [MaybeUninit<u8>]) {}
}

unsafe impl ValueType for Subscription {
    #[inline]
    fn zero_padding_bytes(&self, _bytes: &mut [MaybeUninit<u8>]) {}
}

unsafe impl ValueType for Event {
    #[inline]
    fn zero_padding_bytes(&self, _bytes: &mut [MaybeUninit<u8>]) {}
}

unsafe impl ValueType for StackSnapshot {
    #[inline]
    fn zero_padding_bytes(&self, _bytes: &mut [MaybeUninit<u8>]) {}
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union JoinStatusUnion {
    pub nothing: u8,
    /// The exit code of the process, 0 to 255. The guest reads it as a `__wasi_errno_t` (a u16),
    /// but it is an exit status, not an errno: a code that is no errno must pass unchanged.
    pub exit_normal: u16,
    pub exit_signal: ErrnoSignal,
    pub stopped: Signal,
}
#[derive(Copy, Clone)]
#[repr(C)]
pub struct JoinStatus {
    pub tag: JoinStatusType,
    pub u: JoinStatusUnion,
}
impl core::fmt::Debug for JoinStatus {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut binding = f.debug_struct("JoinStatus");
        let mut f = binding.field("tag", &self.tag);
        f = unsafe {
            match self.tag {
                JoinStatusType::Nothing => f.field("nothing", &self.u.nothing),
                JoinStatusType::ExitNormal => f.field("exit_normal", &self.u.exit_normal),
                JoinStatusType::ExitSignal => f.field("exit_signal", &self.u.exit_signal),
                JoinStatusType::Stopped => f.field("stopped", &self.u.stopped),
            }
        };
        f.finish()
    }
}
unsafe impl ValueType for JoinStatus {
    #[inline]
    fn zero_padding_bytes(&self, _bytes: &mut [MaybeUninit<u8>]) {}
}
impl JoinStatus {
    /// The status of a finished process as the parent's `proc_join` reads it: `ExitSignal`
    /// for a process a signal ended (the guest's waitpid then sees WIFSIGNALED), else `ExitNormal`.
    pub fn exited(code: ExitCode) -> Self {
        match code.signal() {
            Some(signal) => JoinStatus {
                tag: JoinStatusType::ExitSignal,
                u: JoinStatusUnion {
                    exit_signal: ErrnoSignal {
                        exit_code: Errno::Success,
                        signal,
                    },
                },
            },
            None => Self::exit_normal(code),
        }
    }

    /// The status of a process that exited with `code`, as the parent's `proc_join` reads it.
    pub fn exit_normal(code: ExitCode) -> Self {
        JoinStatus {
            tag: JoinStatusType::ExitNormal,
            u: JoinStatusUnion {
                exit_normal: code.raw() as u16,
            },
        }
    }
}

#[doc = " Represents the thread start object"]
#[repr(C)]
#[derive(Copy, Clone)]
pub struct ThreadStart<M: MemorySize> {
    pub stack_upper: M::Offset,
    pub tls_base: M::Offset,
    pub start_funct: M::Offset,
    pub start_args: M::Offset,
    pub reserved: [M::Offset; 10],
    pub stack_size: M::Offset,
    pub guard_size: M::Offset,
}
impl<M: MemorySize> core::fmt::Debug for ThreadStart<M> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ThreadStart")
            .field("stack_upper", &self.stack_upper)
            .field("tls-base", &self.tls_base)
            .field("start-funct", &self.start_funct)
            .field("start-args", &self.start_args)
            .field("stack_size", &self.stack_size)
            .field("guard_size", &self.guard_size)
            .finish()
    }
}

// TODO: if necessary, must be implemented in wit-bindgen
unsafe impl<M: MemorySize> ValueType for ThreadStart<M> {
    #[inline]
    fn zero_padding_bytes(&self, _bytes: &mut [MaybeUninit<u8>]) {}
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub struct ExitCode(u16);

impl ExitCode {
    /// Marks a process that a signal ended. Normal exit codes are 0 to 255 (every
    /// conversion from a guest value keeps only its low 8 bits), so this bit never comes from a guest.
    const SIGNALED: u16 = 0x100;

    /// The exit of a process that the signal `sig` ended (the default action of a terminating signal).
    pub fn signaled(sig: Signal) -> Self {
        Self(Self::SIGNALED | sig as u16)
    }

    /// The signal that ended the process, if a signal ended it.
    pub fn signal(&self) -> Option<Signal> {
        if self.0 & Self::SIGNALED == 0 {
            return None;
        }
        Signal::try_from((self.0 & 0xff) as u8).ok()
    }

    /// The exit status a host shell sees: the exit code, or 128 + the signal for a process a signal ended.
    pub fn raw(&self) -> i32 {
        match self.signal() {
            Some(sig) => 128 + sig as i32,
            None => self.0 as i32,
        }
    }

    pub fn is_success(&self) -> bool {
        self.raw() == 0
    }
}
impl core::fmt::Debug for ExitCode {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.signal() {
            Some(sig) => write!(f, "ExitCode::Signaled({sig:?})"),
            None => write!(f, "ExitCode::{}", self.0),
        }
    }
}
impl core::fmt::Display for ExitCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        core::fmt::Debug::fmt(&self, f)
    }
}

unsafe impl wasmer::FromToNativeWasmType for ExitCode {
    type Native = i32;

    fn to_native(self) -> Self::Native {
        self.into()
    }

    fn from_native(n: Self::Native) -> Self {
        n.into()
    }

    fn is_from_store(&self, _store: &impl wasmer::AsStoreRef) -> bool {
        false
    }
}

impl From<Errno> for ExitCode {
    fn from(val: Errno) -> Self {
        Self((val.to_native() & 0xff) as u16)
    }
}

impl From<i32> for ExitCode {
    /// Keeps the low 8 bits, as Linux does for `exit(val)`: `exit(-1)` is 255 and
    /// `exit(-241)` is 15, never a signal exit.
    fn from(val: i32) -> Self {
        Self((val & 0xff) as u16)
    }
}

impl From<u16> for ExitCode {
    fn from(value: u16) -> Self {
        Self(value % 256)
    }
}

impl From<ExitCode> for Errno {
    fn from(code: ExitCode) -> Self {
        if code.signal().is_some() {
            return Errno::Intr;
        }
        Errno::from_native(code.0 as i32)
    }
}

impl From<ExitCode> for i32 {
    fn from(val: ExitCode) -> Self {
        val.0 as i32
    }
}

wai_bindgen_rust::bitflags::bitflags! {
    /// What `proc_sigaction` reports for one signal: the libc's disposition after
    /// sigaction() or signal() changed it.
    #[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
    #[derive(Default)]
    pub struct SigactionFlags : u32 {
        /// A function handles the signal (not SIG_DFL, not SIG_IGN).
        const HANDLER = 1 << 0;
        /// The handler has SA_RESTART: waitpid, read and accept go on after it.
        const RESTART = 1 << 1;
    }
}

// TODO: if necessary, must be implemented in wit-bindgen
unsafe impl ValueType for EpollType {
    #[inline]
    fn zero_padding_bytes(&self, _bytes: &mut [MaybeUninit<u8>]) {}
}

wai_bindgen_rust::bitflags::bitflags! {
    #[doc = " Epoll available event types."]
    #[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
    pub struct EpollType : u32 {
        #[doc = " The associated file is available for read(2) operations."]
        const EPOLLIN = 1 << 0;
        #[doc = " The associated file is available for write(2) operations."]
        const EPOLLOUT = 1 << 1;
        #[doc = " Stream socket peer closed connection, or shut down writing"]
        #[doc = " half of connection.  (This flag is especially useful for"]
        #[doc = " writing simple code to detect peer shutdown when using"]
        #[doc = " edge-triggered monitoring.)"]
        const EPOLLRDHUP = 1 << 2;
        #[doc = " There is an exceptional condition on the file descriptor."]
        #[doc = " See the discussion of POLLPRI in poll(2)."]
        const EPOLLPRI = 1 << 3;
        #[doc = " Error condition happened on the associated file"]
        #[doc = " descriptor.  This event is also reported for the write end"]
        #[doc = " of a pipe when the read end has been closed."]
        const EPOLLERR = 1 << 4;
        #[doc = " Hang up happened on the associated file descriptor."]
        const EPOLLHUP = 1 << 5;
        #[doc = " Requests edge-triggered notification for the associated"]
        #[doc = " file descriptor.  The default behavior for epoll is level-"]
        #[doc = " triggered.  See epoll(7) for more detailed information"]
        #[doc = " about edge-triggered and level-triggered notification."]
        const EPOLLET = 1 << 6;
        #[doc = " Requests one-shot notification for the associated file"]
        #[doc = " descriptor.  This means that after an event notified for"]
        #[doc = " the file descriptor by epoll_wait(2), the file descriptor"]
        #[doc = " is disabled in the interest list and no other events will"]
        #[doc = " be reported by the epoll interface.  The user must call"]
        #[doc = " epoll_ctl() with EPOLL_CTL_MOD to rearm the file"]
        #[doc = " descriptor with a new event mask."]
        const EPOLLONESHOT = 1 << 7;
    }
}

#[doc = " Epoll operation."]
#[repr(u32)]
#[derive(Clone, Copy, PartialEq, Eq, num_enum :: TryFromPrimitive, Hash)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub enum EpollCtl {
    #[doc = " Add an entry to the interest list of the epoll file descriptor, epfd."]
    Add,
    #[doc = " Change the settings associated with fd in the interest list to the new settings specified in event."]
    Mod,
    #[doc = " Remove (deregister) the target file descriptor fd from the interest list."]
    Del,
    #[doc = " Unknown."]
    Unknown,
}
impl core::fmt::Debug for EpollCtl {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            EpollCtl::Add => f.debug_tuple("EPOLL_CTL_ADD").finish(),
            EpollCtl::Mod => f.debug_tuple("EPOLL_CTL_MOD").finish(),
            EpollCtl::Del => f.debug_tuple("EPOLL_CTL_DEL").finish(),
            EpollCtl::Unknown => f.debug_tuple("Unknown").finish(),
        }
    }
}
// TODO: if necessary, must be implemented in wit-bindgen
unsafe impl ValueType for EpollCtl {
    #[inline]
    fn zero_padding_bytes(&self, _bytes: &mut [MaybeUninit<u8>]) {}
}

unsafe impl wasmer::FromToNativeWasmType for EpollCtl {
    type Native = i32;

    fn to_native(self) -> Self::Native {
        self as i32
    }

    fn from_native(n: Self::Native) -> Self {
        match n {
            // Linux epoll op constants are 1/2/3 for ADD/MOD/DEL.
            // Keep 0=>ADD for backward compatibility with older WASIX encodings.
            0 | 1 => Self::Add,
            2 => Self::Del,
            3 => Self::Mod,

            q => {
                tracing::debug!("could not serialize number {q} to enum EpollCtl");
                Self::Unknown
            }
        }
    }

    fn is_from_store(&self, _store: &impl wasmer::AsStoreRef) -> bool {
        false
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub struct EpollEventCtl {
    pub events: EpollType,
    pub ptr: u64,
    pub fd: Fd,
    pub data1: u32,
    pub data2: u64,
}

/// An event that can be triggered
#[repr(C)]
#[derive(Copy, Clone)]
pub struct EpollData<M: MemorySize> {
    /// Pointer to the data
    pub ptr: M::Offset,
    /// File descriptor
    pub fd: Fd,
    /// Associated user data
    pub data1: u32,
    /// Associated user data
    pub data2: u64,
}
impl<M> core::fmt::Debug for EpollData<M>
where
    M: MemorySize,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("EpollData")
            .field("ptr", &self.ptr)
            .field("fd", &self.fd)
            .field("data1", &self.data1)
            .field("data2", &self.data2)
            .finish()
    }
}

/// An event that can be triggered
#[repr(C)]
#[derive(Copy, Clone)]
pub struct EpollEvent<M: MemorySize> {
    /// Pointer to the data
    pub events: EpollType,
    /// File descriptor
    pub data: EpollData<M>,
}
impl<M> core::fmt::Debug for EpollEvent<M>
where
    M: MemorySize,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("EpollData")
            .field("events", &self.events)
            .field("data", &self.data)
            .finish()
    }
}
unsafe impl<M> ValueType for EpollEvent<M>
where
    M: MemorySize,
{
    #[inline]
    fn zero_padding_bytes(&self, _bytes: &mut [MaybeUninit<u8>]) {}
}

unsafe impl ValueType for SignalDisposition {
    #[inline]
    fn zero_padding_bytes(&self, _bytes: &mut [MaybeUninit<u8>]) {}
}

unsafe impl<M: MemorySize> ValueType for ProcSpawnFdOp<M> {
    #[inline]
    fn zero_padding_bytes(&self, _bytes: &mut [MaybeUninit<u8>]) {}
}

#[cfg(test)]
mod join_status_tests {
    use super::*;

    #[test]
    fn an_exit_code_that_is_no_errno_reaches_the_parent_unchanged() {
        // 79 is the last errno (Unknown); a shell's 127 for "command not found" is above it
        for code in [0u16, 1, 2, 79, 80, 100, 126, 127, 128, 200, 255] {
            let status = JoinStatus::exit_normal(ExitCode::from(code));
            assert!(matches!(status.tag, JoinStatusType::ExitNormal));
            assert_eq!(unsafe { status.u.exit_normal }, code, "exit code {code}");
        }
    }

    #[test]
    fn a_process_a_signal_ended_reaches_the_parent_as_exit_signal() {
        for sig in [
            Signal::Sigint,
            Signal::Sigkill,
            Signal::Sigterm,
            Signal::Sigabrt,
            Signal::Sigpipe,
        ] {
            let code = ExitCode::signaled(sig);
            assert_eq!(code.signal(), Some(sig));
            assert_eq!(code.raw(), 128 + sig as i32, "host exit status for {sig:?}");
            assert!(!code.is_success());
            let status = JoinStatus::exited(code);
            assert!(matches!(status.tag, JoinStatusType::ExitSignal), "{sig:?}");
            let es = unsafe { status.u.exit_signal };
            assert_eq!(es.signal as u8, sig as u8);
            assert_eq!(es.exit_code as u16, 0);
        }
    }

    #[test]
    fn a_guest_exit_code_never_reads_as_a_signal() {
        // proc_exit(0x109) must not fake "ended by SIGKILL": guest values are taken modulo 256
        for raw in [0x109i32, 0x10f, 265, -1, 384, -241, -247, -255, -224, -497] {
            let code = ExitCode::from(raw);
            assert_eq!(code.signal(), None, "{raw:#x}");
            assert_eq!(code.raw(), raw & 0xff, "{raw}");
            let status = JoinStatus::exited(code);
            assert!(matches!(status.tag, JoinStatusType::ExitNormal));
            // SAFETY: the tag says the union holds exit_normal.
            let normal = unsafe { status.u.exit_normal };
            assert_eq!(normal, (raw & 0xff) as u16, "{raw}");
        }
        // Linux reads exit(-1) as 255 and exit(-241) as 15, a normal exit in both cases.
        assert_eq!(ExitCode::from(-1i32).raw(), 255);
        assert_eq!(ExitCode::from(-241i32).raw(), 15);
        assert_eq!(i32::from(ExitCode::from(-241i32)), 15);
        assert_eq!(ExitCode::from(0x109u16).signal(), None);
        assert!(matches!(
            JoinStatus::exited(ExitCode::from(7i32)).tag,
            JoinStatusType::ExitNormal
        ));
    }
}

/// Statistics of a file system, as `fd_statfs` and `path_statfs` write them.
///
/// Eleven little-endian `u64`s (88 bytes, align 8). Field meanings and values
/// follow Linux's `statfs(2)`, so a libc copies them into `struct statfs` and
/// `struct statvfs` unchanged.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct Fsstat {
    /// The Linux magic number of the file system type (`f_type`).
    pub fs_type: u64,
    /// The preferred I/O block size (`f_bsize`).
    pub bsize: u64,
    /// The fragment size, the unit of the block counts (`f_frsize`).
    pub frsize: u64,
    pub blocks: u64,
    pub bfree: u64,
    /// Free blocks for an unprivileged user (`f_bavail`).
    pub bavail: u64,
    /// Inodes; 0 when the file system does not count them.
    pub files: u64,
    pub ffree: u64,
    pub fsid: u64,
    /// The longest file name (`f_namelen` / `f_namemax`).
    pub namemax: u64,
    /// `ST_*` mount flags, Linux values (`ST_RDONLY` = 1, ...).
    pub flags: u64,
}

unsafe impl ValueType for Fsstat {
    #[inline]
    fn zero_padding_bytes(&self, _bytes: &mut [MaybeUninit<u8>]) {}
}

/// What `fd_filestat_get2` and `path_filestat_get2` report beyond WASI's
/// `filestat`. A field counts only when its bit is set in `valid`.
#[derive(Debug, Default, Copy, Clone, PartialEq, Eq)]
#[repr(C)]
pub struct Filestat2Ext {
    /// Permission bits, `st_mode & 0o7777`. With [`Filestat2Ext::MODE`] set, 0 is a real 0o000.
    /// A pipe has its type here as well (`S_IFIFO`): WASI's file types have none for it.
    pub mode: u32,
    /// The owner's user id as the guest sees it.
    pub uid: u32,
    /// The owner's group id as the guest sees it.
    pub gid: u32,
    /// Which fields are set: [`Filestat2Ext::MODE`], [`Filestat2Ext::UID`], [`Filestat2Ext::GID`].
    pub valid: u32,
}

impl Filestat2Ext {
    pub const MODE: u32 = 1;
    pub const UID: u32 = 2;
    pub const GID: u32 = 4;
}

unsafe impl ValueType for Filestat2Ext {
    #[inline]
    fn zero_padding_bytes(&self, _bytes: &mut [MaybeUninit<u8>]) {}
}

/// The user and group a process runs as: real, effective and saved ids, as
/// `getresuid`/`getresgid` report them (`proc_credentials_get`).
#[derive(Debug, Default, Copy, Clone, PartialEq, Eq)]
#[repr(C)]
pub struct Credentials {
    pub uid: u32,
    pub gid: u32,
    pub euid: u32,
    pub egid: u32,
    pub suid: u32,
    pub sgid: u32,
}

unsafe impl ValueType for Credentials {
    #[inline]
    fn zero_padding_bytes(&self, _bytes: &mut [MaybeUninit<u8>]) {}
}

/// What posix_spawn's attributes ask of a new child (`proc_spawn4`).
#[derive(Debug, Default, Copy, Clone, PartialEq, Eq)]
#[repr(C)]
pub struct ProcSpawnAttrs {
    /// [`Self::SETPGROUP`], [`Self::SETSID`], [`Self::RESETIDS`].
    pub flags: u32,
    /// With `SETPGROUP`: the group to join; 0 is a new group of the child.
    pub pgroup: u32,
    /// Must be 0.
    pub reserved: u32,
}

impl ProcSpawnAttrs {
    pub const SETPGROUP: u32 = 1;
    pub const SETSID: u32 = 2;
    pub const RESETIDS: u32 = 4;
}

unsafe impl ValueType for ProcSpawnAttrs {
    #[inline]
    fn zero_padding_bytes(&self, _bytes: &mut [MaybeUninit<u8>]) {}
}

#[cfg(test)]
mod fsstat_layout_tests {
    use super::Fsstat;
    use std::mem::{align_of, offset_of, size_of};

    #[test]
    fn fsstat_is_eleven_u64s() {
        assert_eq!(size_of::<Fsstat>(), 88);
        assert_eq!(align_of::<Fsstat>(), 8);
        assert_eq!(offset_of!(Fsstat, fs_type), 0);
        assert_eq!(offset_of!(Fsstat, bsize), 8);
        assert_eq!(offset_of!(Fsstat, frsize), 16);
        assert_eq!(offset_of!(Fsstat, blocks), 24);
        assert_eq!(offset_of!(Fsstat, bfree), 32);
        assert_eq!(offset_of!(Fsstat, bavail), 40);
        assert_eq!(offset_of!(Fsstat, files), 48);
        assert_eq!(offset_of!(Fsstat, ffree), 56);
        assert_eq!(offset_of!(Fsstat, fsid), 64);
        assert_eq!(offset_of!(Fsstat, namemax), 72);
        assert_eq!(offset_of!(Fsstat, flags), 80);
    }
}

#[cfg(test)]
mod identity_layout_tests {
    use super::*;
    use std::mem::{align_of, offset_of, size_of};

    #[test]
    fn filestat2_ext_is_four_u32s() {
        assert_eq!(size_of::<Filestat2Ext>(), 16);
        assert_eq!(align_of::<Filestat2Ext>(), 4);
        assert_eq!(offset_of!(Filestat2Ext, mode), 0);
        assert_eq!(offset_of!(Filestat2Ext, uid), 4);
        assert_eq!(offset_of!(Filestat2Ext, gid), 8);
        assert_eq!(offset_of!(Filestat2Ext, valid), 12);
        assert_eq!(
            (Filestat2Ext::MODE, Filestat2Ext::UID, Filestat2Ext::GID),
            (1, 2, 4)
        );
    }

    #[test]
    fn credentials_are_six_u32s() {
        assert_eq!(size_of::<Credentials>(), 24);
        assert_eq!(align_of::<Credentials>(), 4);
        assert_eq!(offset_of!(Credentials, uid), 0);
        assert_eq!(offset_of!(Credentials, gid), 4);
        assert_eq!(offset_of!(Credentials, euid), 8);
        assert_eq!(offset_of!(Credentials, egid), 12);
        assert_eq!(offset_of!(Credentials, suid), 16);
        assert_eq!(offset_of!(Credentials, sgid), 20);
    }

    #[test]
    fn spawn_attrs_are_three_u32s() {
        assert_eq!(size_of::<ProcSpawnAttrs>(), 12);
        assert_eq!(align_of::<ProcSpawnAttrs>(), 4);
        assert_eq!(offset_of!(ProcSpawnAttrs, flags), 0);
        assert_eq!(offset_of!(ProcSpawnAttrs, pgroup), 4);
        assert_eq!(offset_of!(ProcSpawnAttrs, reserved), 8);
    }
}
