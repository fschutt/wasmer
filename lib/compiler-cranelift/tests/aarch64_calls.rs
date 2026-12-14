//! Which relocations calls between functions use on each target.

use std::str::FromStr;
use std::sync::Arc;
use wasmer_compiler::types::{
    function::Compilation,
    module::CompileModuleInfo,
    relocation::{RelocationKind, RelocationTarget},
};
use wasmer_compiler::{CompilerConfig, ModuleEnvironment};
use wasmer_compiler_cranelift::Cranelift;
use wasmer_types::entity::PrimaryMap;
use wasmer_types::target::{CpuFeature, Target, Triple};
use wasmer_types::{Features, MemoryStyle};

// Three functions and one memory. The first function calls the other two.
//   (func (call 1) (call 2))
//   (func (drop (memory.grow (i32.const 1))))
//   (func)
const WASM: &[u8] = &[
    0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, // header
    0x01, 0x04, 0x01, 0x60, 0x00, 0x00, // type: () -> ()
    0x03, 0x04, 0x03, 0x00, 0x00, 0x00, // three functions of that type
    0x05, 0x03, 0x01, 0x00, 0x01, // one memory with one page
    0x0a, 0x13, 0x03, // code: three bodies
    0x06, 0x00, 0x10, 0x01, 0x10, 0x02, 0x0b, // call 1, call 2
    0x07, 0x00, 0x41, 0x01, 0x40, 0x00, 0x1a, 0x0b, // memory.grow 1, drop
    0x02, 0x00, 0x0b, // nothing
];

/// The kinds of the relocations that point at another function of the module.
fn call_relocations(mut config: Cranelift, triple: &str) -> Vec<RelocationKind> {
    config.num_threads(std::num::NonZero::new(1).unwrap());
    let mut cpu_features = CpuFeature::set();
    cpu_features.insert(CpuFeature::SSE2);
    let target = Target::new(Triple::from_str(triple).unwrap(), cpu_features);

    let translation = ModuleEnvironment::new().translate(WASM).unwrap();
    let mut memory_styles = PrimaryMap::new();
    memory_styles.push(MemoryStyle::Dynamic {
        offset_guard_size: 0,
    });
    let compile_info = CompileModuleInfo {
        features: Features::default(),
        module: Arc::new(translation.module),
        memory_styles,
        table_styles: PrimaryMap::new(),
        function_max_stack_usage: PrimaryMap::new(),
    };

    let compiler = Box::new(config).compiler();
    let compilation = compiler
        .compile_module(
            &target,
            &compile_info,
            &[],
            translation.module_translation_state.as_ref().unwrap(),
            translation.function_body_inputs,
            None,
        )
        .unwrap();
    let Compilation::Rkyv { compilation, .. } = compilation else {
        panic!("expected the compilation of functions");
    };
    compilation
        .functions
        .values()
        .flat_map(|function| function.relocations.iter())
        .filter(|relocation| matches!(relocation.reloc_target, RelocationTarget::LocalFunc(_)))
        .map(|relocation| relocation.kind)
        .collect()
}

#[test]
fn calls_on_x86_64_are_direct() {
    let kinds = call_relocations(Cranelift::new(), "x86_64-unknown-linux-gnu");
    assert!(!kinds.is_empty());
    assert!(
        kinds.iter().all(|k| *k == RelocationKind::X86CallPCRel4),
        "{kinds:?}"
    );
}

#[test]
fn calls_on_aarch64_do_not_depend_on_the_distance() {
    // A `bl` instruction reaches 128 MB. A module with more code than that
    // needs an absolute address for each call.
    let kinds = call_relocations(Cranelift::new(), "aarch64-unknown-linux-gnu");
    assert!(!kinds.is_empty());
    assert!(
        kinds.iter().all(|k| *k == RelocationKind::Abs8),
        "{kinds:?}"
    );
}

#[test]
fn position_independent_code_on_aarch64_uses_relocations_that_exist() {
    // The linker does not know the relocations of a call through the GOT.
    let mut config = Cranelift::new();
    config.enable_pic();
    let kinds = call_relocations(config, "aarch64-unknown-linux-gnu");
    assert!(!kinds.is_empty());
    assert!(
        kinds.iter().all(|k| *k == RelocationKind::Arm64Call),
        "{kinds:?}"
    );
}

#[test]
fn position_independent_code_on_aarch64_macos_uses_relocations_that_exist() {
    let mut config = Cranelift::new();
    config.enable_pic();
    let kinds = call_relocations(config, "aarch64-apple-darwin");
    assert!(!kinds.is_empty());
    assert!(
        kinds.iter().all(|k| *k == RelocationKind::Arm64Call),
        "{kinds:?}"
    );
}
