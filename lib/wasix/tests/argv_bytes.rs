//! Arguments and variables are bytes, as on a native exec: an argument that is
//! not valid UTF-8 must reach the guest unchanged, and a guest must be able to
//! hand such an argument or variable to `proc_exec4`.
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
const EXEC_ENVP: u32 = 4096;
const EXEC_VARIABLE: u32 = 4608;
const MISSING: &[u8] = b"/no-such-program";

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

/// Calls `proc_exec4` with the name, two arguments and one variable.
fn exec4(guest: &mut Guest, name_len: usize, variable: &[u8]) -> Errno {
    let terminated = |bytes: &[u8]| [bytes, &[0]].concat();
    guest.write(NAME, MISSING);
    guest.write(EXEC_ARG0, &terminated(MISSING));
    guest.write(EXEC_ARG1, &terminated(NON_UTF8));
    guest.write(EXEC_ARGV, &EXEC_ARG0.to_le_bytes());
    guest.write(EXEC_ARGV + 4, &EXEC_ARG1.to_le_bytes());
    guest.write(EXEC_VARIABLE, &terminated(variable));
    guest.write(EXEC_ENVP, &EXEC_VARIABLE.to_le_bytes());
    // no search, and no PATH
    let args = [NAME, name_len as u32, EXEC_ARGV, 2, EXEC_ENVP, 1, 0, 0, 0];
    guest.call("proc_exec4", &args.map(|arg| Value::I32(arg as i32)))
}

#[test]
fn proc_exec4_reads_arguments_and_variables_that_are_not_utf8() {
    // The lists are read, and the exec gets as far as looking up the program,
    // which does not exist. A variable without a `=` is no error either.
    for variable in [b"A=\xff".as_slice(), b"\xff=1", b"A"] {
        let mut guest = Guest::new(EXEC_GUEST, |builder| builder);
        assert_eq!(exec4(&mut guest, MISSING.len(), variable), Errno::Noent);
    }
}

#[test]
fn proc_exec4_that_cannot_read_its_name_returns_to_the_caller() {
    // The guest has one page. Ending it here would end the parent of a vfork.
    let mut guest = Guest::new(EXEC_GUEST, |builder| builder);
    assert_eq!(exec4(&mut guest, 1 << 17, b"A=1"), Errno::Memviolation);
}
