use super::*;
use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::{AbiParam, Function, InstBuilder, Signature, UserFuncName, types::I64};
use cranelift_codegen::isa::unwind::{UnwindInfo, UnwindInfoKind};
use cranelift_codegen::isa::{self, CallConv};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use target_lexicon::triple;

/// The encoding of a function that keeps `kept` values over a call, or makes
/// no call at all.
fn encoding(kept: Option<usize>) -> u32 {
    let mut flags = settings::builder();
    // as the compiler has it for macOS: registers are saved in pairs
    flags.enable("enable_compact_unwind_abi").unwrap();
    let isa = isa::lookup(triple!("aarch64-apple-darwin"))
        .unwrap()
        .finish(settings::Flags::new(flags))
        .unwrap();
    let mut signature = Signature::new(CallConv::AppleAarch64);
    signature.params.push(AbiParam::new(I64));
    signature.returns.push(AbiParam::new(I64));
    let mut function = Function::with_name_signature(UserFuncName::default(), signature.clone());
    let mut builder_context = FunctionBuilderContext::new();
    let mut builder = FunctionBuilder::new(&mut function, &mut builder_context);
    let block = builder.create_block();
    builder.append_block_params_for_function_params(block);
    builder.switch_to_block(block);
    let param = builder.block_params(block)[0];
    let result = match kept {
        None => builder.ins().iadd_imm(param, 1),
        Some(kept) => {
            let values: Vec<_> = (0..kept)
                .map(|value| builder.ins().imul_imm(param, value as i64 + 3))
                .collect();
            let signature = builder.import_signature(signature);
            let call = builder.ins().call_indirect(signature, param, &[param]);
            let mut sum = builder.inst_results(call)[0];
            for value in values {
                sum = builder.ins().iadd(sum, value);
            }
            sum
        }
    };
    builder.ins().return_(&[result]);
    builder.seal_all_blocks();
    builder.finalize(isa.frontend_config());

    let mut context = Context::for_function(function);
    let code = context
        .compile(&*isa, &mut ControlPlane::default())
        .unwrap();
    let Some(UnwindInfo::SystemV(prologue)) = code
        .create_unwind_info_of_kind(&*isa, UnwindInfoKind::SystemV)
        .unwrap()
    else {
        panic!("no description of the prologue");
    };
    compact_unwind_encoding_aarch64(&prologue, isa.create_systemv_cie().unwrap()).unwrap()
}

#[test]
fn a_leaf_function_has_no_frame() {
    assert_eq!(encoding(None), UNWIND_ARM64_MODE_FRAMELESS);
}

#[test]
fn a_function_that_calls_has_a_frame() {
    assert_eq!(encoding(Some(0)), UNWIND_ARM64_MODE_FRAME);
}

#[test]
fn the_saved_registers_are_in_the_encoding() {
    assert_eq!(
        encoding(Some(2)),
        UNWIND_ARM64_MODE_FRAME | UNWIND_ARM64_FRAME_X19_X20_PAIR
    );
    assert_eq!(
        encoding(Some(4)),
        UNWIND_ARM64_MODE_FRAME | UNWIND_ARM64_FRAME_X19_X20_PAIR | UNWIND_ARM64_FRAME_X21_X22_PAIR
    );
}

#[test]
fn a_table_for_windows_points_at_its_tags_itself() {
    let lsda = FunctionLsdaData {
        bytes: vec![9, 0, 0, 0, 0, 0, 0, 0, 0],
        relocations: vec![
            TagRelocation { offset: 1, tag: 7 },
            TagRelocation { offset: 5, tag: 300 },
        ],
    };
    let bytes = windows_x64_table(Some(&lsda));
    let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    assert_eq!((word(0), word(4) as usize), (wasmer_types::UNWIND_TABLE_MARK, bytes.len() - 8));
    let table = 8;
    for reloc in &lsda.relocations {
        let entry = table + reloc.offset as usize;
        assert_eq!(word(entry + word(entry) as usize), reloc.tag);
    }

    let none = windows_x64_table(None);
    assert_eq!((none.len(), &none[4..]), (8, &[0; 4][..]));
}
