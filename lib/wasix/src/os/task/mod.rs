//! OS task management for processes and threads.

pub mod backoff;
pub mod control_plane;
pub mod file_locks;
pub mod process;
pub mod process_group;
pub mod signal;
mod task_join_handle;
pub mod thread;

#[allow(unused_imports)]
pub(crate) use process::WasiProcessInner;
pub use task_join_handle::{
    OwnedTaskStatus, TaskJoinHandle, TaskStatus, TaskTerminatedError, VirtualTaskHandle,
};
