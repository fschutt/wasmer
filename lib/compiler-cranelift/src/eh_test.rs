use super::*;
use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::{
    AbiParam, Function, InstBuilder, Signature, UserFuncName,
    types::{F64, I64},
};
use cranelift_codegen::isa::unwind::{UnwindInfo, UnwindInfoKind};
use cranelift_codegen::isa::{self, CallConv};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use target_lexicon::triple;

/// The encoding of a function that keeps `kept` whole numbers over a call and
/// then holds `floats` floating point numbers at the same time, or makes no
/// call at all. With it the pairs of registers that its machine code really
/// saves, as bits of the encoding.
fn encoding(kept: Option<usize>, floats: usize) -> (u32, u32) {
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
            let number = builder.ins().fcvt_from_sint(F64, param);
            let float_values: Vec<_> = (0..floats)
                .map(|value| {
                    let factor = builder.ins().f64const(value as f64 + 3.0);
                    builder.ins().fmul(number, factor)
                })
                .collect();
            for value in float_values {
                let value = builder.ins().fcvt_to_sint_sat(I64, value);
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
    let encoding =
        compact_unwind_encoding_aarch64(&prologue, isa.create_systemv_cie().unwrap()).unwrap();
    (encoding, saved_pairs(code.code_buffer()))
}

/// The bits for the registers that `stp b, a, [sp, #-16]!` saves in `code`. The
/// unwinder of macOS reads them down from the frame: a before b in each pair,
/// and the pairs in the order of their bits.
fn saved_pairs(code: &[u8]) -> u32 {
    code.chunks_exact(4)
        .map(|word| u32::from_le_bytes(word.try_into().unwrap()))
        .map(|word| {
            let pair = (word & 0x1f, (word >> 10) & 0x1f);
            match (word & 0xffff_83e0, pair) {
                (0xa9bf_03e0, (29, 30)) => 0,
                (0xa9bf_03e0, (20, 19)) => UNWIND_ARM64_FRAME_X19_X20_PAIR,
                (0xa9bf_03e0, (22, 21)) => UNWIND_ARM64_FRAME_X21_X22_PAIR,
                (0xa9bf_03e0, (24, 23)) => UNWIND_ARM64_FRAME_X23_X24_PAIR,
                (0xa9bf_03e0, (26, 25)) => UNWIND_ARM64_FRAME_X25_X26_PAIR,
                (0xa9bf_03e0, (28, 27)) => UNWIND_ARM64_FRAME_X27_X28_PAIR,
                (0x6dbf_03e0, (9, 8)) => UNWIND_ARM64_FRAME_D8_D9_PAIR,
                (0x6dbf_03e0, (11, 10)) => UNWIND_ARM64_FRAME_D10_D11_PAIR,
                (0x6dbf_03e0, (13, 12)) => UNWIND_ARM64_FRAME_D12_D13_PAIR,
                (0x6dbf_03e0, (15, 14)) => UNWIND_ARM64_FRAME_D14_D15_PAIR,
                (0xa9bf_03e0 | 0x6dbf_03e0, pair) => panic!("an unknown pair {pair:?}"),
                _ => 0,
            }
        })
        .filter(|bit| *bit != 0)
        .fold(0, |all, bit| {
            assert!(all < bit, "{bit:#x} is saved after {all:#x}");
            all | bit
        })
}

const INT_PAIRS: u32 = UNWIND_ARM64_FRAME_X19_X20_PAIR
    | UNWIND_ARM64_FRAME_X21_X22_PAIR
    | UNWIND_ARM64_FRAME_X23_X24_PAIR
    | UNWIND_ARM64_FRAME_X25_X26_PAIR
    | UNWIND_ARM64_FRAME_X27_X28_PAIR;
const FLOAT_PAIRS: u32 = UNWIND_ARM64_FRAME_D8_D9_PAIR
    | UNWIND_ARM64_FRAME_D10_D11_PAIR
    | UNWIND_ARM64_FRAME_D12_D13_PAIR
    | UNWIND_ARM64_FRAME_D14_D15_PAIR;

#[test]
fn a_leaf_function_has_no_frame() {
    assert_eq!(encoding(None, 0), (UNWIND_ARM64_MODE_FRAMELESS, 0));
}

#[test]
fn a_function_that_calls_has_a_frame() {
    assert_eq!(encoding(Some(0), 0), (UNWIND_ARM64_MODE_FRAME, 0));
}

/// How many registers are saved is the choice of the register allocator; the
/// encoding has to name exactly those that the code saves.
#[test]
fn the_saved_registers_are_in_the_encoding() {
    let mut seen = 0;
    for kept in 1..=12 {
        for floats in [0, 1, 26, 40] {
            let (encoding, saved) = encoding(Some(kept), floats);
            assert_eq!(
                encoding,
                UNWIND_ARM64_MODE_FRAME | saved,
                "{kept} whole numbers, {floats} floating point numbers"
            );
            assert_ne!(saved & INT_PAIRS, 0, "{kept} whole numbers are kept");
            seen |= saved;
        }
    }
    assert_eq!(seen, INT_PAIRS | FLOAT_PAIRS, "every pair was tried");
}
