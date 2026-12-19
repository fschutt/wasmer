//! `fd_fdstat_get` on fds 0 to 2 answers a character device only for the streams that the TTY
//! bridge reports as terminals. wasi-libc's `isatty()` takes a character device without seek
//! rights for a terminal, so a stdout that is a pipe or a file on the host must not answer as one.
#![cfg(not(target_family = "wasm"))]

use std::sync::Arc;

use wasmer::{Instance, Module, Store, Value};
use wasmer_wasix::os::TtyBridge;
use wasmer_wasix::wasmer_wasix_types::wasi::Errno;
use wasmer_wasix::{WasiEnvBuilder, WasiTtyState};

const BUF: u32 = 1024;
const UNKNOWN: u8 = 0;
const CHARACTER_DEVICE: u8 = 2;

const GUEST: &str = r#"
(module
  (import "wasi_snapshot_preview1" "fd_fdstat_get" (func $fd_fdstat_get (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (export "fd_fdstat_get" (func $fd_fdstat_get))
)
"#;

/// A TTY bridge whose answer is fixed: which of stdin, stdout and stderr are terminals.
#[derive(Debug)]
struct FixedTty {
    stdin: bool,
    stdout: bool,
    stderr: bool,
}

impl TtyBridge for FixedTty {
    fn reset(&self) {}

    fn tty_get(&self) -> WasiTtyState {
        WasiTtyState {
            stdin_tty: self.stdin,
            stdout_tty: self.stdout,
            stderr_tty: self.stderr,
            ..Default::default()
        }
    }

    fn tty_set(&self, _tty_state: WasiTtyState) {}
}

/// The file type that `fd_fdstat_get` gives for fds 0, 1 and 2.
fn stdio_filetypes(tty: Option<FixedTty>) -> [u8; 3] {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = runtime.enter();
    let mut store = Store::default();
    let module = Module::new(&store, GUEST).unwrap();
    let mut builder = WasiEnvBuilder::new("stdio-isatty").engine(store.engine().clone());
    if let Some(tty) = tty {
        builder = builder.tty(Arc::new(tty));
    }
    let (instance, _env): (Instance, _) = builder.instantiate(module, &mut store).unwrap();
    let memory = instance.exports.get_memory("memory").unwrap().clone();
    let func = instance.exports.get_function("fd_fdstat_get").unwrap().clone();
    let mut types = [0u8; 3];
    for (fd, slot) in types.iter_mut().enumerate() {
        let result = func
            .call(&mut store, &[Value::I32(fd as i32), Value::I32(BUF as i32)])
            .unwrap();
        assert_eq!(
            Errno::try_from(result[0].unwrap_i32() as u16).unwrap(),
            Errno::Success,
            "fd_fdstat_get({fd})"
        );
        let mut b = [0u8; 1];
        memory.view(&store).read(BUF as u64, &mut b).unwrap();
        *slot = b[0];
    }
    types
}

/// stdout piped on the host (`prog | cat`, `prog > file`): fd 1 is no character device, so
/// `isatty(1)` is false; stdin and stderr, still terminals, stay character devices.
#[test]
fn fd_fdstat_get_on_a_piped_stdout_is_no_character_device() {
    let types = stdio_filetypes(Some(FixedTty {
        stdin: true,
        stdout: false,
        stderr: true,
    }));
    assert_eq!(types, [CHARACTER_DEVICE, UNKNOWN, CHARACTER_DEVICE]);
}

/// Nothing on a terminal (a CI job): none of the three answers as a character device.
#[test]
fn fd_fdstat_get_without_a_terminal() {
    let types = stdio_filetypes(Some(FixedTty {
        stdin: false,
        stdout: false,
        stderr: false,
    }));
    assert_eq!(types, [UNKNOWN, UNKNOWN, UNKNOWN]);
}

/// All three on a terminal: all three stay character devices.
#[test]
fn fd_fdstat_get_on_a_terminal() {
    let types = stdio_filetypes(Some(FixedTty {
        stdin: true,
        stdout: true,
        stderr: true,
    }));
    assert_eq!(types, [CHARACTER_DEVICE; 3]);
}

/// Without a TTY bridge the engine cannot tell, and the answer stays as before.
#[test]
fn fd_fdstat_get_without_a_tty_bridge() {
    assert_eq!(stdio_filetypes(None), [CHARACTER_DEVICE; 3]);
}
