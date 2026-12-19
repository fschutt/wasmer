//! Compiled code on memories backed by a host memory object: loads,
//! stores, data segments, `memory.grow` and out-of-bounds traps behave as
//! on anonymous memory, with every compiler built in.

use super::BaseTunables;
use crate::sys::NativeEngineExt;
use crate::{Engine, Instance, Memory, MemoryType, Module, Store, imports, wat2wasm};
use wasmer_compiler::Tunables;
use wasmer_vm::{LinearMemory, MemoryBacking, MemoryStyle};

const WAT: &[u8] = br#"(module
  (memory (export "memory") 1 16)
  (data (i32.const 16) "hello")
  (func (export "load") (param i32) (result i32)
    (i32.load8_u (local.get 0)))
  (func (export "store") (param i32 i32)
    (i32.store8 (local.get 0) (local.get 1)))
  (func (export "grow") (param i32) (result i32)
    (memory.grow (local.get 0)))
  (func (export "size") (result i32)
    (memory.size)))"#;

fn engines(backing: MemoryBacking) -> Vec<(&'static str, Engine)> {
    let mut out: Vec<(&'static str, Box<dyn wasmer_compiler::CompilerConfig>)> = Vec::new();
    #[cfg(feature = "cranelift")]
    out.push((
        "cranelift",
        Box::new(wasmer_compiler_cranelift::Cranelift::default())
            as Box<dyn wasmer_compiler::CompilerConfig>,
    ));
    #[cfg(feature = "singlepass")]
    out.push((
        "singlepass",
        Box::new(wasmer_compiler_singlepass::Singlepass::default())
            as Box<dyn wasmer_compiler::CompilerConfig>,
    ));
    #[cfg(feature = "llvm")]
    out.push((
        "llvm",
        Box::new(wasmer_compiler_llvm::LLVM::default()) as Box<dyn wasmer_compiler::CompilerConfig>,
    ));
    out.into_iter()
        .map(|(name, compiler)| {
            let mut engine =
                <Engine as NativeEngineExt>::new(compiler, Default::default(), Default::default());
            engine.set_tunables(BaseTunables::new().with_memory_backing(backing));
            (name, engine)
        })
        .collect()
}

#[test]
fn tunables_hand_out_the_backing() {
    let ty = MemoryType::new(1, Some(4), false);
    for backing in [MemoryBacking::Anonymous, MemoryBacking::Object] {
        let tunables = BaseTunables::new().with_memory_backing(backing);
        assert_eq!(tunables.memory_backing(), backing);
        let memory = tunables
            .create_host_memory(&ty, &MemoryStyle::Static)
            .unwrap();
        assert_eq!(memory.backing(), backing);
    }
}

#[test]
fn compiled_code_runs_on_object_backed_memory() {
    let wasm = wat2wasm(WAT).unwrap();
    for backing in [MemoryBacking::Anonymous, MemoryBacking::Object] {
        for (name, engine) in engines(backing) {
            let what = format!("{name} {backing:?}");
            let mut store = Store::new(engine);
            let module = Module::new(&store, &wasm).unwrap();
            let instance = Instance::new(&mut store, &module, &imports! {}).unwrap();
            let e = &instance.exports;
            let load = e.get_typed_function::<i32, i32>(&store, "load").unwrap();
            let store8 = e
                .get_typed_function::<(i32, i32), ()>(&store, "store")
                .unwrap();
            let grow = e.get_typed_function::<i32, i32>(&store, "grow").unwrap();
            let size = e.get_typed_function::<(), i32>(&store, "size").unwrap();
            let memory: Memory = e.get_memory("memory").unwrap().clone();

            assert_eq!(load.call(&mut store, 16).unwrap(), b'h' as i32, "{what}");
            store8.call(&mut store, 65535, 7).unwrap();
            assert_eq!(load.call(&mut store, 65535).unwrap(), 7, "{what}");
            assert!(
                load.call(&mut store, 65536).is_err(),
                "{what}: one past the end"
            );
            assert!(store8.call(&mut store, 70000, 1).is_err(), "{what}");

            assert_eq!(grow.call(&mut store, 2).unwrap(), 1, "{what}");
            assert_eq!(size.call(&mut store).unwrap(), 3, "{what}");
            assert_eq!(load.call(&mut store, 65535).unwrap(), 7, "{what}: kept");
            assert_eq!(
                load.call(&mut store, 70000).unwrap(),
                0,
                "{what}: new is zero"
            );
            store8.call(&mut store, 3 * 65536 - 1, 9).unwrap();
            assert!(load.call(&mut store, 3 * 65536).is_err(), "{what}");
            assert_eq!(grow.call(&mut store, 14).unwrap(), -1, "{what}: past max");

            let view = memory.view(&store);
            let mut buf = [0u8; 5];
            view.read(16, &mut buf).unwrap();
            assert_eq!(&buf, b"hello", "{what}");
            assert_eq!(view.read_u8(3 * 65536 - 1).unwrap(), 9, "{what}");
        }
    }
}

/// The object is what the process maps (Linux names memfd mappings).
#[test]
#[cfg(target_os = "linux")]
fn object_backed_memory_is_a_memfd_mapping() {
    let count = || {
        std::fs::read_to_string("/proc/self/maps")
            .unwrap()
            .lines()
            .filter(|l| l.contains("memfd:wasmer-memory"))
            .count()
    };
    let before = count();
    let (_, engine) = engines(MemoryBacking::Object).pop().unwrap();
    let mut store = Store::new(engine);
    let module = Module::new(&store, wat2wasm(WAT).unwrap()).unwrap();
    let _instance = Instance::new(&mut store, &module, &imports! {}).unwrap();
    assert!(count() > before);
}
