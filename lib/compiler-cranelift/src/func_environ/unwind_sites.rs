//! Code that lets the wasm stack of a function unwind to the host and rewind.
//!
//! The host starts an unwind inside an imported function. From then on the
//! store's state word is not zero. Every call that may come back in that
//! state is a *site*. Behind a site, the function checks the state word. When
//! it is set, the function saves a frame and returns to its caller, which
//! does the same.
//!
//! A frame holds the index of the site, all locals, and the operand stack as
//! it was before the call, arguments included.
//!
//! For a rewind, the host calls the outermost function again. An instrumented
//! function checks the state word on entry. During a rewind it takes its
//! frame back, loads the locals and the operand stack, and jumps to the site.
//! There it makes the real call again, with the real arguments. The callee
//! rewinds in the same way. The innermost call is the import that started the
//! unwind. It ends the rewind and returns, and the code behind the site runs
//! as if the call had just returned.
//!
//! Shape of the code at one site:
//!
//! ```text
//!   (operand stack -> stack variables)
//!   jump call
//! call:                         ; also entered from the rewind path
//!   (stack variables -> operand stack)
//!   results = call callee(args)
//!   brif state_word, save, next
//! save:                         ; cold
//!   frame = unwind_push(vmctx, ident, site | size << 32, flags)
//!   store locals and operand stack to frame
//!   return zeros
//! next:
//! ```
//!
//! The jump from the rewind path into `call` skips the code that defined the
//! values on the operand stack. So the values are kept in variables around a
//! site, and the SSA builder merges both paths. A value that lives through a
//! block, a loop or an `if` is put in its variable when the construct starts,
//! and read back where control flow joins behind a site.

use super::FuncEnvironment;
use crate::HashMap;
use crate::translator::{FuncTranslationState, materialize_global_value};
use crate::unwind_plan::UnwindPlan;
use cranelift_codegen::ir::{
    self, AbiParam, ArgumentPurpose, InstBuilder, JumpTableData, MemFlagsData, Signature,
    condcodes::IntCC,
    immediates::{Ieee32, Ieee64},
    types::{I8X16, I32, I64},
};
use cranelift_frontend::{FunctionBuilder, Variable};
use wasmer_compiler::wasmparser::Operator;
use wasmer_types::{
    FunctionIndex, LocalFunctionIndex, UNWIND_FRAME_FLAG_NOT_A_SITE, UNWIND_FRAME_PAYLOAD_OFFSET,
    UNWIND_FRAME_PAYLOAD_SIZE_OFFSET, UNWIND_FRAME_SITE_OFFSET, UNWIND_STATE_REWINDING,
    UNWIND_STATE_WORD_OFFSET, VMBuiltinFunctionIndex, WasmResult, vmctx_offset,
};

/// What the environment knows about unwinding while it translates a function.
#[derive(Default)]
pub(crate) struct UnwindCodegen<'module> {
    /// The plan of the module. `None` when the module has no unwind import.
    plan: Option<&'module UnwindPlan>,
    /// The identity that the frames of the function being translated carry.
    ident: u64,
    /// Set when the function being translated is instrumented.
    function: Option<UnwindFunction>,
    unwind_push_sig: Option<ir::SigRef>,
    rewind_pop_sig: Option<ir::SigRef>,
}

/// The state of the instrumentation of one function.
struct UnwindFunction {
    /// The `UNWIND_FRAME_FLAG_*` bits of the frames of the function.
    flags: u32,
    /// The block that takes the frame back. It is filled in when the body is
    /// translated and all sites are known.
    rewind_block: Option<ir::Block>,
    /// Where each local lies in a frame.
    locals: Vec<FrameSlot>,
    /// The size of the locals in a frame, in bytes.
    locals_size: u32,
    /// The sites seen so far.
    sites: Vec<UnwindSite>,
    /// The variable for an operand stack position and a type.
    stack_vars: HashMap<(usize, ir::Type), Variable>,
    /// For each open control frame: the number of sites when it was opened.
    frame_sites: Vec<usize>,
}

/// The place of one value in a frame.
#[derive(Clone, Copy)]
struct FrameSlot {
    ty: ir::Type,
    /// The offset from the start of the frame.
    offset: i32,
}

/// One call that may come back with the stack unwinding.
struct UnwindSite {
    /// The block that makes the call.
    call_block: ir::Block,
    /// The operand stack before the call, from the bottom.
    stack: Vec<(Variable, FrameSlot)>,
    /// The size of the payload of a frame saved at this site, in bytes.
    payload_size: u32,
}

/// What to do behind a call, see [`FuncEnvironment::unwind_before_call`].
pub(crate) enum UnwindCall {
    /// The call cannot come back with the stack unwinding.
    None,
    /// The call must not come back with the stack unwinding: this function
    /// cannot save its frame.
    Guard,
    /// The call is a site.
    Site(PendingSite),
}

/// A site whose call is being translated.
pub(crate) struct PendingSite {
    index: usize,
    /// The operand stack before the call, as it is known in the call block.
    stack: Vec<ir::Value>,
}

/// What [`FuncEnvironment::unwind_before_operator`] saw.
pub(crate) struct UnwindOperator {
    /// The number of open control frames.
    depth: usize,
    /// For `end`: the size of the operand stack below the frame that ends.
    stack_size_below: usize,
}

/// Appends a value of type `ty` to a payload of `size` bytes.
fn push_slot(size: &mut u32, ty: ir::Type) -> FrameSlot {
    let bytes = ty.bytes().max(1);
    let start = size.next_multiple_of(bytes);
    *size = start + bytes;
    FrameSlot {
        ty,
        offset: UNWIND_FRAME_PAYLOAD_OFFSET + start as i32,
    }
}

/// Flags for reading and writing a frame. The VM allocated it, so the access
/// cannot trap.
fn frame_flags() -> MemFlagsData {
    MemFlagsData::new().with_notrap()
}

fn zero_value(builder: &mut FunctionBuilder, ty: ir::Type) -> ir::Value {
    if ty.is_vector() {
        let zeros = builder.func.dfg.constants.insert(vec![0u8; 16].into());
        let value = builder.ins().vconst(I8X16, zeros);
        if ty == I8X16 {
            value
        } else {
            builder.ins().bitcast(
                ty,
                MemFlagsData::new().with_endianness(ir::Endianness::Little),
                value,
            )
        }
    } else if ty == ir::types::F32 {
        builder.ins().f32const(Ieee32::with_bits(0))
    } else if ty == ir::types::F64 {
        builder.ins().f64const(Ieee64::with_bits(0))
    } else {
        builder.ins().iconst(ty, 0)
    }
}

impl UnwindFunction {
    fn stack_var(
        &mut self,
        builder: &mut FunctionBuilder,
        position: usize,
        ty: ir::Type,
    ) -> Variable {
        *self
            .stack_vars
            .entry((position, ty))
            .or_insert_with(|| builder.declare_var(ty))
    }

    /// Puts every value of the operand stack in its variable.
    fn spill_stack(&mut self, builder: &mut FunctionBuilder, stack: &[ir::Value]) {
        for (position, value) in stack.iter().enumerate() {
            let ty = builder.func.dfg.value_type(*value);
            let var = self.stack_var(builder, position, ty);
            builder.def_var(var, *value);
        }
    }

    /// Reads the lowest `count` values of the operand stack back from their
    /// variables, in the current block.
    fn reload_stack(
        &mut self,
        builder: &mut FunctionBuilder,
        stack: &mut [ir::Value],
        count: usize,
    ) {
        let count = count.min(stack.len());
        for (position, value) in stack.iter_mut().enumerate().take(count) {
            let ty = builder.func.dfg.value_type(*value);
            let var = self.stack_var(builder, position, ty);
            *value = builder.use_var(var);
        }
    }
}

impl<'module> FuncEnvironment<'module> {
    /// Tells the environment how the module unwinds. Call it before the
    /// function `local_index` is translated.
    pub(crate) fn set_unwind_plan(
        &mut self,
        plan: &'module UnwindPlan,
        local_index: LocalFunctionIndex,
    ) {
        let func_index = self.module.func_index(local_index);
        self.unwind.plan = Some(plan);
        self.unwind.ident = plan.frame_ident(func_index);
        self.unwind.function = plan.instruments(func_index).then(|| UnwindFunction {
            flags: plan.frame_flags(local_index),
            rewind_block: None,
            locals: Vec::new(),
            locals_size: 0,
            sites: Vec::new(),
            stack_vars: HashMap::new(),
            frame_sites: vec![0],
        });
    }

    fn unwind_push_func(
        &mut self,
        func: &mut ir::Function,
    ) -> (ir::SigRef, VMBuiltinFunctionIndex) {
        let sig = self.unwind.unwind_push_sig.unwrap_or_else(|| {
            let mut signature = Signature::new(self.target_config.default_call_conv);
            signature.params.push(AbiParam::special(
                self.pointer_type(),
                ArgumentPurpose::VMContext,
            ));
            // The identity of the function.
            signature.params.push(AbiParam::new(I64));
            // The site, and the size of the payload in the high half.
            signature.params.push(AbiParam::new(I64));
            // The flags of the frame.
            signature.params.push(AbiParam::new(I64));
            signature.returns.push(AbiParam::new(self.pointer_type()));
            func.import_signature(signature)
        });
        self.unwind.unwind_push_sig = Some(sig);
        (
            sig,
            VMBuiltinFunctionIndex::get_imported_unwind_push_index(),
        )
    }

    fn rewind_pop_func(&mut self, func: &mut ir::Function) -> (ir::SigRef, VMBuiltinFunctionIndex) {
        let sig = self.unwind.rewind_pop_sig.unwrap_or_else(|| {
            let mut signature = Signature::new(self.target_config.default_call_conv);
            signature.params.push(AbiParam::special(
                self.pointer_type(),
                ArgumentPurpose::VMContext,
            ));
            // The identity of the function.
            signature.params.push(AbiParam::new(I64));
            signature.returns.push(AbiParam::new(self.pointer_type()));
            func.import_signature(signature)
        });
        self.unwind.rewind_pop_sig = Some(sig);
        (sig, VMBuiltinFunctionIndex::get_imported_rewind_pop_index())
    }

    /// Loads the state word of the store. It is zero while the wasm stack
    /// runs normally.
    fn unwind_state_word(&mut self, builder: &mut FunctionBuilder) -> WasmResult<ir::Value> {
        let pointer_type = self.pointer_type();
        let vmctx = self.vmctx(builder.func);
        let base = materialize_global_value(&mut builder.cursor(), pointer_type, vmctx);
        let offset = vmctx_offset(self.offsets.vmctx_unwind_state())?;
        // The pointer is written once, when the instance is created.
        let state = builder.ins().load(
            pointer_type,
            MemFlagsData::trusted().with_readonly(),
            base,
            offset,
        );
        Ok(builder.ins().load(
            I32,
            MemFlagsData::trusted(),
            state,
            UNWIND_STATE_WORD_OFFSET,
        ))
    }

    /// Calls `unwind_push` for the function being translated and returns the
    /// address of the new frame.
    fn unwind_push(
        &mut self,
        builder: &mut FunctionBuilder,
        site: u32,
        payload_size: u32,
        flags: u32,
    ) -> WasmResult<ir::Value> {
        let (sig, builtin) = self.unwind_push_func(builder.func);
        let (vmctx, func_addr) =
            self.translate_load_builtin_function_address(&mut builder.cursor(), builtin)?;
        let ident = builder.ins().iconst(I64, self.unwind.ident as i64);
        let site_and_size = u64::from(site) | (u64::from(payload_size) << 32);
        let site_and_size = builder.ins().iconst(I64, site_and_size as i64);
        let flags = builder.ins().iconst(I64, i64::from(flags));
        let call =
            builder
                .ins()
                .call_indirect(sig, func_addr, &[vmctx, ident, site_and_size, flags]);
        Ok(builder.inst_results(call)[0])
    }

    /// Emits the check on entry of an instrumented function. Call it when
    /// the parameters and locals are declared, before the body is translated.
    pub(crate) fn unwind_begin_function(
        &mut self,
        builder: &mut FunctionBuilder,
    ) -> WasmResult<()> {
        if self.unwind.function.is_none() {
            return Ok(());
        }

        // The parameters and the declared locals, as the builder knows them.
        let mut locals = Vec::with_capacity(self.type_stack.len());
        let mut locals_size = 0;
        for index in 0..self.type_stack.len() {
            let value = builder.use_var(Variable::from_u32(index as u32));
            let ty = builder.func.dfg.value_type(value);
            locals.push(push_slot(&mut locals_size, ty));
        }

        let word = self.unwind_state_word(builder)?;
        let rewinding = builder.ins().iconst(I32, i64::from(UNWIND_STATE_REWINDING));
        let is_rewinding = builder.ins().icmp(IntCC::Equal, word, rewinding);
        let rewind_block = builder.create_block();
        let body_block = builder.create_block();
        builder.set_cold_block(rewind_block);
        builder
            .ins()
            .brif(is_rewinding, rewind_block, &[], body_block, &[]);
        builder.seal_block(rewind_block);
        builder.seal_block(body_block);
        builder.switch_to_block(body_block);

        let function = self.unwind.function.as_mut().unwrap();
        function.locals = locals;
        function.locals_size = locals_size;
        function.rewind_block = Some(rewind_block);
        Ok(())
    }

    /// Emits the code that takes a frame back and jumps to its site. Call it
    /// when the body is translated.
    pub(crate) fn unwind_finish_function(
        &mut self,
        builder: &mut FunctionBuilder,
    ) -> WasmResult<()> {
        let Some(function) = self.unwind.function.as_mut() else {
            return Ok(());
        };
        let Some(rewind_block) = function.rewind_block.take() else {
            return Ok(());
        };
        let locals = std::mem::take(&mut function.locals);
        let sites = std::mem::take(&mut function.sites);

        builder.switch_to_block(rewind_block);
        let (sig, builtin) = self.rewind_pop_func(builder.func);
        let (vmctx, func_addr) =
            self.translate_load_builtin_function_address(&mut builder.cursor(), builtin)?;
        let ident = builder.ins().iconst(I64, self.unwind.ident as i64);
        let call = builder.ins().call_indirect(sig, func_addr, &[vmctx, ident]);
        let frame = builder.inst_results(call)[0];

        for (index, slot) in locals.iter().enumerate() {
            let value = builder
                .ins()
                .load(slot.ty, frame_flags(), frame, slot.offset);
            builder.def_var(Variable::from_u32(index as u32), value);
        }
        let site = builder
            .ins()
            .load(I32, frame_flags(), frame, UNWIND_FRAME_SITE_OFFSET);
        let payload_size =
            builder
                .ins()
                .load(I32, frame_flags(), frame, UNWIND_FRAME_PAYLOAD_SIZE_OFFSET);

        // A frame that does not fit this function is refused.
        let refuse_block = builder.create_block();
        builder.set_cold_block(refuse_block);
        let restore_blocks: Vec<ir::Block> = sites
            .iter()
            .map(|_| {
                let block = builder.create_block();
                builder.set_cold_block(block);
                block
            })
            .collect();
        let refuse = builder.func.dfg.block_call(refuse_block, &[]);
        let table: Vec<ir::BlockCall> = restore_blocks
            .iter()
            .map(|block| builder.func.dfg.block_call(*block, &[]))
            .collect();
        let table = builder.create_jump_table(JumpTableData::new(refuse, &table));
        builder.ins().br_table(site, table);
        builder.seal_block(refuse_block);
        for block in &restore_blocks {
            builder.seal_block(*block);
        }

        builder.switch_to_block(refuse_block);
        builder.ins().trap(crate::TRAP_UNREACHABLE);

        for (site, restore_block) in sites.iter().zip(&restore_blocks) {
            builder.switch_to_block(*restore_block);
            let expected = builder.ins().iconst(I32, i64::from(site.payload_size));
            let fits = builder.ins().icmp(IntCC::Equal, payload_size, expected);
            builder.ins().trapz(fits, crate::TRAP_UNREACHABLE);
            for (var, slot) in &site.stack {
                let value = builder
                    .ins()
                    .load(slot.ty, frame_flags(), frame, slot.offset);
                builder.def_var(*var, value);
            }
            builder.ins().jump(site.call_block, &[]);
            // Both ways into the call block are known now.
            builder.seal_block(site.call_block);
        }
        Ok(())
    }

    /// Call it before a direct call of `callee` is translated, while the
    /// arguments are on the operand stack.
    pub(crate) fn unwind_before_call(
        &mut self,
        builder: &mut FunctionBuilder,
        state: &mut FuncTranslationState,
        callee: FunctionIndex,
    ) -> UnwindCall {
        let Some(plan) = self.unwind.plan else {
            return UnwindCall::None;
        };
        if plan.call_may_unwind(callee) {
            return self.unwind_begin_site(builder, state);
        }
        if self.module.is_imported_function(callee) {
            // The host may call back into wasm from any import. An unwind
            // that starts there cannot pass through this call.
            return UnwindCall::Guard;
        }
        UnwindCall::None
    }

    /// Call it before an indirect call is translated, while the callee and
    /// the arguments are on the operand stack.
    pub(crate) fn unwind_before_call_indirect(
        &mut self,
        builder: &mut FunctionBuilder,
        state: &mut FuncTranslationState,
    ) -> UnwindCall {
        if self.unwind.plan.is_none() {
            return UnwindCall::None;
        }
        self.unwind_begin_site(builder, state)
    }

    fn unwind_begin_site(
        &mut self,
        builder: &mut FunctionBuilder,
        state: &mut FuncTranslationState,
    ) -> UnwindCall {
        let Some(function) = self.unwind.function.as_mut() else {
            // Only a middleware can put such a call in a function that the
            // plan did not instrument.
            return UnwindCall::Guard;
        };

        function.spill_stack(builder, &state.stack);
        let mut payload_size = function.locals_size;
        let mut stack = Vec::with_capacity(state.stack.len());
        for (position, value) in state.stack.iter().enumerate() {
            let ty = builder.func.dfg.value_type(*value);
            let var = function.stack_var(builder, position, ty);
            stack.push((var, push_slot(&mut payload_size, ty)));
        }

        // The rewind path jumps to this block too. It stays unsealed until
        // that jump exists.
        let call_block = builder.create_block();
        builder.ins().jump(call_block, &[]);
        builder.switch_to_block(call_block);
        let count = state.stack.len();
        function.reload_stack(builder, &mut state.stack, count);

        let index = function.sites.len();
        function.sites.push(UnwindSite {
            call_block,
            stack,
            payload_size,
        });
        UnwindCall::Site(PendingSite {
            index,
            stack: state.stack.clone(),
        })
    }

    /// Call it when the call is translated and its results are on the
    /// operand stack.
    pub(crate) fn unwind_after_call(
        &mut self,
        builder: &mut FunctionBuilder,
        call: UnwindCall,
    ) -> WasmResult<()> {
        if matches!(call, UnwindCall::None) {
            return Ok(());
        }
        let word = self.unwind_state_word(builder)?;
        let unwind_block = builder.create_block();
        let next_block = builder.create_block();
        builder.set_cold_block(unwind_block);
        builder.ins().brif(word, unwind_block, &[], next_block, &[]);
        builder.seal_block(unwind_block);
        builder.seal_block(next_block);

        builder.switch_to_block(unwind_block);
        match call {
            UnwindCall::None => unreachable!(),
            UnwindCall::Guard => {
                // The VM raises a trap that names the problem.
                self.unwind_push(builder, 0, 0, UNWIND_FRAME_FLAG_NOT_A_SITE)?;
                builder.ins().trap(crate::TRAP_UNREACHABLE);
            }
            UnwindCall::Site(site) => self.unwind_save_frame(builder, site)?,
        }

        builder.switch_to_block(next_block);
        Ok(())
    }

    /// Saves the frame of the function at `site` and returns to the caller.
    fn unwind_save_frame(
        &mut self,
        builder: &mut FunctionBuilder,
        site: PendingSite,
    ) -> WasmResult<()> {
        let function = self.unwind.function.as_ref().unwrap();
        let flags = function.flags;
        let locals = function.locals.clone();
        let slots: Vec<FrameSlot> = function.sites[site.index]
            .stack
            .iter()
            .map(|(_, slot)| *slot)
            .collect();
        let payload_size = function.sites[site.index].payload_size;

        let frame = self.unwind_push(builder, site.index as u32, payload_size, flags)?;
        for (index, slot) in locals.iter().enumerate() {
            let value = builder.use_var(Variable::from_u32(index as u32));
            builder
                .ins()
                .store(frame_flags(), value, frame, slot.offset);
        }
        for (value, slot) in site.stack.iter().zip(&slots) {
            builder
                .ins()
                .store(frame_flags(), *value, frame, slot.offset);
        }

        // The caller sees the state word and does not look at the results.
        let mut zeros = Vec::with_capacity(self.return_types.len());
        for ty in self.return_types.clone() {
            let ty = self.map_wasmer_type_to_ir(ty)?;
            zeros.push(zero_value(builder, ty));
        }
        self.emit_wasm_return(builder, &zeros);
        Ok(())
    }

    /// Call it before an operator is translated.
    pub(crate) fn unwind_before_operator(
        &mut self,
        op: &Operator,
        builder: &mut FunctionBuilder,
        state: &FuncTranslationState,
    ) -> Option<UnwindOperator> {
        let function = self.unwind.function.as_mut()?;
        let opens_frame = matches!(
            op,
            Operator::Block { .. }
                | Operator::Loop { .. }
                | Operator::If { .. }
                | Operator::TryTable { .. }
        );
        if opens_frame && state.reachable {
            // A site inside the construct jumps into it from the rewind
            // path. The values below it must then be found in variables.
            function.spill_stack(builder, &state.stack);
        }
        let stack_size_below = state
            .control_stack
            .last()
            .map_or(0, |frame| frame.value_stack_size_after_end());
        Some(UnwindOperator {
            depth: state.control_stack.len(),
            stack_size_below,
        })
    }

    /// Call it when an operator is translated, with what
    /// [`Self::unwind_before_operator`] returned for it.
    pub(crate) fn unwind_after_operator(
        &mut self,
        op: &Operator,
        before: Option<UnwindOperator>,
        builder: &mut FunctionBuilder,
        state: &mut FuncTranslationState,
    ) {
        let (Some(before), Some(function)) = (before, self.unwind.function.as_mut()) else {
            return;
        };
        let depth = state.control_stack.len();
        let sites = function.sites.len();
        if depth > before.depth {
            function.frame_sites.push(sites);
        }
        match op {
            Operator::Loop { .. } if state.reachable => {
                // The loop header joins the entry and the back edges. A site
                // in the body is not known yet, so the values below the loop
                // are always read back.
                let below = state
                    .control_stack
                    .last()
                    .map_or(0, |frame| frame.value_stack_size_at_start());
                function.reload_stack(builder, &mut state.stack, below);
            }
            Operator::Else if state.reachable => {
                // The `else` branch is entered from the head of the `if`,
                // which a site in the consequent does not dominate.
                let opened_at = function.frame_sites.last().copied().unwrap_or(0);
                if sites > opened_at {
                    let count = state.stack.len();
                    function.reload_stack(builder, &mut state.stack, count);
                }
            }
            Operator::End if depth < before.depth => {
                let opened_at = function.frame_sites.pop().unwrap_or(0);
                if state.reachable && sites > opened_at {
                    function.reload_stack(builder, &mut state.stack, before.stack_size_below);
                }
            }
            _ => {}
        }
    }
}
