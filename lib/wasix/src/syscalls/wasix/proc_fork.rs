use super::*;
use crate::{
    WasiThreadHandle, WasiVForkAsyncify, capture_store_snapshot,
    os::task::OwnedTaskStatus,
    runtime::task_manager::{TaskWasm, TaskWasmRunProperties},
    state::{LinkError, context_switching::ContextSwitchingEnvironment},
    syscalls::{
        engine_unwind::{
            engine_handle_rewind, engine_rewind, engine_unwind, engine_unwinds_through,
        },
        *,
    },
    utils::store::restore_store_snapshot,
};
use serde::{Deserialize, Serialize};
use wasmer::{Memory, UnwindSnapshot};

#[derive(Serialize, Deserialize)]
pub(crate) struct ForkResult {
    pub pid: Pid,
    pub ret: Errno,
}

/// ### `proc_fork()`
/// Forks the current process into a new subprocess. If the function
/// returns a zero then its the new subprocess. If it returns a positive
/// number then its the current process and the $pid represents the child.
#[instrument(level = "trace", skip_all, fields(pid = ctx.data().process.pid().raw()), ret)]
pub fn proc_fork<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    mut copy_memory: Bool,
    pid_ptr: WasmPtr<Pid, M>,
) -> Result<Errno, WasiError> {
    // A rewind by the engine ends in this call. The wasm stack is complete
    // again only then, so nothing else runs before.
    if let Some(result) = engine_handle_rewind::<ForkResult>(&mut ctx)? {
        if result.pid == 0 {
            trace!("engine rewind - i am child (ret={})", result.ret);
        } else {
            trace!(
                "engine rewind - i am parent (child={}, ret={})",
                result.pid, result.ret
            );
        }
        let memory = unsafe { ctx.data().memory_view(&ctx) };
        wasi_try_mem_ok!(pid_ptr.write(&memory, result.pid));
        return Ok(result.ret);
    }

    WasiEnv::do_pending_operations(&mut ctx)?;

    // A module that the engine can unwind needs no asyncify exports.
    let (engine_unwinds, is_dynamic) = {
        let inner = ctx.data().inner();
        match inner.linker() {
            // Any module of the tree may have made this call, and the unwind
            // passes through the frames of any module. So every module must
            // have the unwind code. The module that called then has this
            // import among its unwind imports.
            Some(linker) => (linker.engine_unwinds(), true),
            None => {
                let module = inner.main_module_instance_handles().module_clone();
                (engine_unwinds_through(&module, "proc_fork"), false)
            }
        }
    };
    if is_dynamic && !engine_unwinds {
        // Asyncify cannot unwind across the modules of a tree.
        warn!(
            "process forking in a dynamically linked module needs an engine that unwinds the wasm stack"
        );
        return Ok(Errno::Notsup);
    }

    if let Some(context_switching_environment) = ctx.data().context_switching_environment.as_ref()
        && context_switching_environment.active_context_id()
            != context_switching_environment.main_context_id()
    {
        warn!(
            "process forking is only supported from the main context when using WASIX context-switching features"
        );
        return Ok(Errno::Notsup);
    }

    // If we were just restored then we need to return the value instead
    if let Some(result) = unsafe { handle_rewind::<M, ForkResult>(&mut ctx) } {
        if result.pid == 0 {
            trace!("handle_rewind - i am child (ret={})", result.ret);
        } else {
            trace!(
                "handle_rewind - i am parent (child={}, ret={})",
                result.pid, result.ret
            );
        }
        let memory = unsafe { ctx.data().memory_view(&ctx) };
        wasi_try_mem_ok!(pid_ptr.write(&memory, result.pid));
        return Ok(result.ret);
    }
    trace!(%copy_memory, "capturing");

    if let Some(vfork) = ctx.data().vfork.as_ref() {
        warn!("process forking not supported in an active vfork");
        return Ok(Errno::Notsup);
    }

    if engine_unwinds && copy_memory == Bool::False {
        // Such a module has no asyncify code that could run the child on
        // the stack of the parent. Its libc builds `vfork` on
        // `proc_fork_env` instead.
        warn!("process forking without a copy of the memory needs asyncify");
        return Ok(Errno::Notsup);
    }

    // Fork the environment which will copy all the open file handlers
    // and associate a new context but otherwise shares things like the
    // file system interface. The handle to the forked process is stored
    // in the parent process context
    let (mut child_env, mut child_handle) = match ctx.data().fork() {
        Ok(p) => p,
        Err(err) => {
            debug!("could not fork process: {err}");
            // TODO: evaluate the appropriate error code, document it in the spec.
            return Ok(Errno::Perm);
        }
    };
    let child_pid = child_env.process.pid();
    let child_finished = child_env.process.finished.clone();

    // We write a zero to the PID before we capture the stack
    // so that this is what will be returned to the child
    {
        let mut inner = ctx.data().process.lock();
        inner.children.push(child_env.process.clone());
    }
    let env = ctx.data();
    let memory = unsafe { env.memory_view(&ctx) };

    // Setup some properties in the child environment
    wasi_try_mem_ok!(pid_ptr.write(&memory, 0));
    let pid = child_env.pid();
    let tid = child_env.tid();

    // Pass some offsets to the unwind function
    let pid_offset = pid_ptr.offset();

    // If we are not copying the memory then we act like a `vfork`
    // instead which will pretend to be the new process for a period
    // of time until `proc_exec` is called at which point the fork
    // actually occurs
    if copy_memory == Bool::False {
        // Perform the unwind action
        return unwind::<M, _>(ctx, move |mut ctx, mut memory_stack, rewind_stack| {
            // Grab all the globals and serialize them
            let store_data = crate::utils::store::capture_store_snapshot(&mut ctx.as_store_mut())
                .serialize()
                .unwrap();
            let store_data = Bytes::from(store_data);

            // We first fork the environment and replace the current environment
            // so that the process can continue to prepare for the real fork as
            // if it had actually forked
            if let Some(memory) = ctx.data().process.lock().memory.clone() {
                child_env.process.register_memory(memory);
            }
            child_env.swap_inner(ctx.data_mut());
            std::mem::swap(ctx.data_mut(), &mut child_env);
            let previous_vfork = ctx.data_mut().vfork.replace(WasiVFork {
                asyncify: Some(WasiVForkAsyncify {
                    rewind_stack: rewind_stack.clone(),
                    store_data: store_data.clone(),
                    is_64bit: M::is_64bit(),
                }),
                env: Box::new(child_env),
                handle: child_handle,
            });
            assert!(previous_vfork.is_none()); // Already checked above

            // Carry on as if the fork had taken place (which basically means
            // it prevents to be the new process with the old one suspended)
            // Rewind the stack and carry on
            match rewind::<M, _>(
                ctx,
                Some(memory_stack.freeze()),
                rewind_stack.freeze(),
                store_data,
                ForkResult {
                    pid: 0,
                    ret: Errno::Success,
                },
            ) {
                Errno::Success => OnCalledAction::InvokeAgain,
                err => {
                    warn!("failed - could not rewind the stack - errno={}", err);
                    OnCalledAction::Trap(Box::new(WasiError::Exit(err.into())))
                }
            }
        });
    }

    // Create the thread that will back this forked process
    let state = env.state.clone();
    let bin_factory = env.bin_factory.clone();

    // Perform the unwind action
    let snapshot = capture_store_snapshot(&mut ctx.as_store_mut());
    if engine_unwinds {
        return engine_unwind(ctx, move |ctx, stack| {
            fork_with_unwound_stack::<M>(ctx, stack, snapshot, child_env, child_handle)
        });
    }
    unwind::<M, _>(ctx, move |mut ctx, mut memory_stack, rewind_stack| {
        let tasks = ctx.data().tasks().clone();
        let span = debug_span!(
            "unwind",
            memory_stack_len = memory_stack.len(),
            rewind_stack_len = rewind_stack.len()
        );
        let _span_guard = span.enter();
        let memory_stack = memory_stack.freeze();
        let rewind_stack = rewind_stack.freeze();

        // Grab all the globals and serialize them
        let store_data = snapshot.serialize().unwrap();
        let store_data = Bytes::from(store_data);

        // Now we use the environment and memory references
        let runtime = child_env.runtime.clone();
        let tasks = child_env.tasks().clone();
        let child_memory_stack = memory_stack.clone();
        let child_rewind_stack = rewind_stack.clone();

        let env_inner = ctx.data().inner();
        let instance_handles = env_inner.static_module_instance_handles().unwrap();
        let module = instance_handles.module_clone();
        let memory = instance_handles.memory_clone();
        let spawn_type = SpawnType::AttachMemory(match memory.copy(&ctx.as_store_ref()) {
            Ok(shared) => shared,
            Err(e) => return OnCalledAction::Trap(Box::new(e)),
        });

        // Spawn a new process with this current execution environment
        let signaler = Box::new(child_env.process.clone());
        {
            let runtime = runtime.clone();
            let tasks = tasks.clone();
            let tasks_outer = tasks.clone();
            let store_data = store_data.clone();

            let run = move |mut props: TaskWasmRunProperties| {
                let ctx = props.ctx;
                let mut store = props.store;

                // Rewind the stack and carry on
                {
                    trace!("rewinding child");
                    let mut ctx = ctx.env.clone().into_mut(&mut store);
                    let (data, mut store) = ctx.data_and_store_mut();
                    match rewind::<M, _>(
                        ctx,
                        Some(child_memory_stack),
                        child_rewind_stack,
                        store_data.clone(),
                        ForkResult {
                            pid: 0,
                            ret: Errno::Success,
                        },
                    ) {
                        Errno::Success => OnCalledAction::InvokeAgain,
                        err => {
                            warn!(
                                "wasm rewind failed - could not rewind the stack - errno={}",
                                err
                            );
                            return;
                        }
                    };
                }

                // Invoke the start function
                run::<M>(ctx, store, child_handle, None);
            };

            tasks_outer
                .task_wasm(
                    TaskWasm::new(Box::new(run), child_env, module, false, false)
                        .with_globals(snapshot)
                        .with_memory(spawn_type),
                )
                .map_err(|err| {
                    warn!(
                        "failed to fork as the process could not be spawned - {}",
                        err
                    );
                    err
                })
                .ok();
        };

        // Rewind the stack and carry on
        match rewind::<M, _>(
            ctx,
            Some(memory_stack),
            rewind_stack,
            store_data,
            ForkResult {
                pid: child_pid.raw() as Pid,
                ret: Errno::Success,
            },
        ) {
            Errno::Success => OnCalledAction::InvokeAgain,
            err => {
                warn!("failed - could not rewind the stack - errno={}", err);
                OnCalledAction::Trap(Box::new(WasiError::Exit(err.into())))
            }
        }
    })
}

/// Forks the process when the engine has unwound the wasm stack to `stack`.
///
/// The child gets a copy of the memory and the same wasm stack. A static
/// module gets the globals of `globals` too. In a dynamically linked tree,
/// the linker builds the tree of the child and sets its globals. Both
/// processes then rewind into `proc_fork`.
fn fork_with_unwound_stack<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    stack: UnwindSnapshot,
    globals: StoreSnapshot,
    child_env: WasiEnv,
    child_handle: WasiThreadHandle,
) -> OnCalledAction {
    let child_pid = child_env.process.pid();
    let resume = |ctx: &mut FunctionEnvMut<'_, WasiEnv>, result: ForkResult| {
        let rewound = engine_rewind(ctx, &stack, result);
        if rewound == Errno::Success {
            return OnCalledAction::InvokeAgain;
        }
        warn!("failed - could not rewind the stack - errno={}", rewound);
        OnCalledAction::Trap(Box::new(WasiError::Exit(rewound.into())))
    };

    // The parent carries on without a child.
    let give_up = |ctx: &mut FunctionEnvMut<'_, WasiEnv>, ret: Errno| {
        ctx.data()
            .process
            .lock()
            .children
            .retain(|child| child.pid() != child_pid);
        resume(ctx, ForkResult { pid: 0, ret })
    };

    if stack.is_store_bound() {
        // A function reference or an extern reference on the wasm stack
        // points into the store of the parent. A child cannot use it.
        warn!("process forking not supported while the wasm stack holds a host reference");
        drop(child_handle);
        drop(child_env);
        return give_up(&mut ctx, Errno::Notsup);
    }

    let (module, linker) = {
        let env_inner = ctx.data().inner();
        let module = env_inner.main_module_instance_handles().module_clone();
        (module, env_inner.linker().cloned())
    };
    let (spawn_type, globals) = match linker {
        Some(linker) => match linker.prepare_for_fork(&mut ctx) {
            // The store of the child gets its globals from the linker. The
            // snapshot of the parent's store does not fit it: the parent
            // loaded its modules step by step, in another order.
            Ok(group) => (SpawnType::NewLinkerInstanceGroup(group), None),
            Err(err) => {
                warn!("failed to fork the module tree - {}", err);
                drop(child_handle);
                drop(child_env);
                let ret = match err {
                    LinkError::MemoryAllocationError(_) => Errno::Nomem,
                    _ => Errno::Again,
                };
                return give_up(&mut ctx, ret);
            }
        },
        None => {
            let memory = ctx.data().inner().main_module_instance_handles().memory_clone();
            let spawn_type = SpawnType::AttachMemory(match memory.copy(&ctx.as_store_ref()) {
                Ok(shared) => shared,
                Err(e) => return OnCalledAction::Trap(Box::new(e)),
            });
            (spawn_type, Some(globals))
        }
    };

    // Spawn a new process with this current execution environment
    let tasks = child_env.tasks().clone();
    let child_stack = stack.clone();
    let child_globals = globals.clone();
    let run = move |mut props: TaskWasmRunProperties| {
        let ctx = props.ctx;
        let mut store = props.store;

        // Rewind the stack and carry on
        {
            trace!("rewinding child");
            let mut ctx = ctx.env.clone().into_mut(&mut store);
            if let Some(child_globals) = child_globals.as_ref() {
                restore_store_snapshot(&mut ctx, child_globals);
            }
            let rewound = engine_rewind(
                &mut ctx,
                &child_stack,
                ForkResult {
                    pid: 0,
                    ret: Errno::Success,
                },
            );
            if rewound != Errno::Success {
                warn!(
                    "wasm rewind failed - could not rewind the stack - errno={}",
                    rewound
                );
                return;
            }
        }

        // Invoke the start function
        run::<M>(ctx, store, child_handle, None);
    };

    let mut task =
        TaskWasm::new(Box::new(run), child_env, module, false, false).with_memory(spawn_type);
    if let Some(globals) = globals {
        task = task.with_globals(globals);
    }
    tasks
        .task_wasm(task)
        .map_err(|err| {
            warn!(
                "failed to fork as the process could not be spawned - {}",
                err
            );
            err
        })
        .ok();

    // Rewind the stack and carry on
    resume(
        &mut ctx,
        ForkResult {
            pid: child_pid.raw() as Pid,
            ret: Errno::Success,
        },
    )
}

fn run<M: MemorySize>(
    ctx: WasiFunctionEnv,
    mut store: Store,
    child_handle: WasiThreadHandle,
    rewind_state: Option<(RewindState, RewindResultType)>,
) -> ExitCode {
    let env = ctx.data(&store);
    let tasks = env.tasks().clone();
    let pid = env.pid();
    let tid = env.tid();

    // If we need to rewind then do so
    if let Some((rewind_state, rewind_result)) = rewind_state {
        let mut ctx = ctx.env.clone().into_mut(&mut store);
        let res = rewind_ext::<M>(
            &mut ctx,
            Some(rewind_state.memory_stack),
            rewind_state.rewind_stack,
            rewind_state.store_data,
            rewind_result,
        );
        if res != Errno::Success {
            return res.into();
        }
    }

    let mut ret: ExitCode = Errno::Success.into();
    let (mut store, err) = if ctx.data(&store).thread.is_main() {
        trace!(%pid, %tid, "re-invoking main");
        let start = ctx
            .data(&store)
            .inner()
            .main_module_instance_handles()
            .start
            .clone()
            .unwrap();
        ContextSwitchingEnvironment::run_main_context(&ctx, store, start.into(), vec![])
    } else {
        trace!(%pid, %tid, "re-invoking thread_spawn");
        let start = ctx
            .data(&store)
            .inner()
            .main_module_instance_handles()
            .thread_spawn
            .clone()
            .unwrap();
        let params = vec![0i32.into(), 0i32.into()];
        ContextSwitchingEnvironment::run_main_context(&ctx, store, start.into(), params)
    };
    if let Err(err) = err {
        match err.downcast::<WasiError>() {
            Ok(WasiError::Exit(exit_code)) => {
                ret = exit_code;
            }
            Ok(WasiError::DeepSleep(deep)) => {
                trace!(%pid, %tid, "entered a deep sleep");

                // Create the respawn function
                let respawn = {
                    let tasks = tasks.clone();
                    let rewind_state = deep.rewind;
                    move |ctx, store, rewind_result| {
                        run::<M>(
                            ctx,
                            store,
                            child_handle,
                            Some((
                                rewind_state,
                                RewindResultType::RewindWithResult(rewind_result),
                            )),
                        );
                    }
                };

                /// Spawns the WASM process after a trigger
                unsafe {
                    tasks.resume_wasm_after_poller(Box::new(respawn), ctx, store, deep.trigger)
                };
                return Errno::Success.into();
            }
            _ => {}
        }
    }
    trace!(%pid, %tid, "child exited (code = {})", ret);

    // Clean up the environment and return the result
    ctx.on_exit((&mut store), Some(ret));

    // We drop the handle at the last moment which will close the thread
    drop(child_handle);
    ret
}
