//! Program arguments are bytes, as on a native exec: an argument that is not
//! valid UTF-8 must reach the guest unchanged, and a guest must be able to
//! hand such an argument to `proc_exec4`.
#![cfg(not(target_family = "wasm"))]

use wasmer::{Instance, Memory, Module, Store, Value};
use wasmer_wasix::WasiEnvBuilder;
use wasmer_wasix::wasmer_wasix_types::wasi::Errno;

/// `a`, a lone continuation byte, `b`: not valid UTF-8.
const NON_UTF8: &[u8] = &[0x61, 0x80, 0x62];
const PROGRAM: &str = "argv-bytes";

const ARGC: u32 = 1024;
const ARGV_BUF_SIZE: u32 = 1028;
const ARGV: u32 = 2048;
const ARGV_BUF: u32 = 4096;

const NAME: u32 = 1024;
const EXEC_ARGV: u32 = 2048;
const EXEC_ARG0: u32 = 3072;
const EXEC_ARG1: u32 = 3584;

const ARGS_GUEST: &str = r#"
(module
  (import "wasi_snapshot_preview1" "args_sizes_get" (func $args_sizes_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "args_get" (func $args_get (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (export "args_sizes_get" (func $args_sizes_get))
  (export "args_get" (func $args_get))
)
"#;

const EXEC_GUEST: &str = r#"
(module
  (import "wasix_32v1" "proc_exec4" (func $proc_exec4 (param i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (export "proc_exec4" (func $proc_exec4))
)
"#;

struct Guest {
    runtime: tokio::runtime::Runtime,
    store: Store,
    instance: Instance,
    memory: Memory,
}

impl Guest {
    fn new(wat: &str, builder: impl FnOnce(WasiEnvBuilder) -> WasiEnvBuilder) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = runtime.enter();

        let mut store = Store::default();
        let module = Module::new(&store, wat).unwrap();
        let builder = builder(WasiEnvBuilder::new(PROGRAM).engine(store.engine().clone()));
        let (instance, _env) = builder.instantiate(module, &mut store).unwrap();
        let memory = instance.exports.get_memory("memory").unwrap().clone();

        Self {
            runtime,
            store,
            instance,
            memory,
        }
    }

    fn call(&mut self, name: &str, args: &[Value]) -> Errno {
        let _guard = self.runtime.enter();
        let func = self.instance.exports.get_function(name).unwrap().clone();
        let result = func.call(&mut self.store, args).unwrap();
        Errno::try_from(result[0].unwrap_i32() as u16).unwrap()
    }

    fn write(&self, offset: u32, bytes: &[u8]) {
        self.memory
            .view(&self.store)
            .write(offset as u64, bytes)
            .unwrap();
    }

    fn read(&self, offset: u32, len: usize) -> Vec<u8> {
        let mut bytes = vec![0u8; len];
        self.memory
            .view(&self.store)
            .read(offset as u64, &mut bytes)
            .unwrap();
        bytes
    }

    fn read_u32(&self, offset: u32) -> u32 {
        u32::from_le_bytes(self.read(offset, 4).try_into().unwrap())
    }
}

#[test]
fn a_non_utf8_argument_reaches_the_guest_unchanged() {
    let mut guest = Guest::new(ARGS_GUEST, |builder| builder.arg(NON_UTF8));

    assert_eq!(
        guest.call(
            "args_sizes_get",
            &[Value::I32(ARGC as i32), Value::I32(ARGV_BUF_SIZE as i32)]
        ),
        Errno::Success
    );
    assert_eq!(guest.read_u32(ARGC), 2);
    let buf_size = guest.read_u32(ARGV_BUF_SIZE) as usize;
    assert_eq!(buf_size, PROGRAM.len() + 1 + NON_UTF8.len() + 1);

    assert_eq!(
        guest.call(
            "args_get",
            &[Value::I32(ARGV as i32), Value::I32(ARGV_BUF as i32)]
        ),
        Errno::Success
    );
    let argv0 = guest.read_u32(ARGV);
    let argv1 = guest.read_u32(ARGV + 4);
    assert_eq!(argv0, ARGV_BUF);

    let mut expected_arg0 = PROGRAM.as_bytes().to_vec();
    expected_arg0.push(0);
    assert_eq!(guest.read(argv0, expected_arg0.len()), expected_arg0);

    let mut expected_arg1 = NON_UTF8.to_vec();
    expected_arg1.push(0);
    assert_eq!(guest.read(argv1, expected_arg1.len()), expected_arg1);

    // The whole buffer is exactly the two arguments, nothing more.
    let mut expected_buf = expected_arg0;
    expected_buf.extend_from_slice(&expected_arg1);
    assert_eq!(guest.read(ARGV_BUF, buf_size), expected_buf);
}

#[test]
fn proc_exec4_reads_a_non_utf8_argv() {
    // Before arguments were bytes, reading this argv failed with EINVAL and
    // the guest was terminated. Now the argv is read and the exec gets as far
    // as looking up the program, which does not exist.
    let mut guest = Guest::new(EXEC_GUEST, |builder| builder);

    let name = b"/no-such-program";
    guest.write(NAME, name);
    guest.write(EXEC_ARG0, b"/no-such-program\0");
    let mut arg1 = NON_UTF8.to_vec();
    arg1.push(0);
    guest.write(EXEC_ARG1, &arg1);
    let mut argv = Vec::new();
    argv.extend_from_slice(&EXEC_ARG0.to_le_bytes());
    argv.extend_from_slice(&EXEC_ARG1.to_le_bytes());
    guest.write(EXEC_ARGV, &argv);

    let errno = guest.call(
        "proc_exec4",
        &[
            Value::I32(NAME as i32),
            Value::I32(name.len() as i32),
            Value::I32(EXEC_ARGV as i32),
            Value::I32(2),
            // A null envs pointer inherits the current environment.
            Value::I32(0),
            Value::I32(0),
            // search_path = false
            Value::I32(0),
            // no PATH
            Value::I32(0),
            Value::I32(0),
        ],
    );
    assert_eq!(errno, Errno::Noent);
}
