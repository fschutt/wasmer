//! Unwinding and rewinding the wasm stack with the engine's unwind support.
//!
//! A compiler that knows a syscall as an unwind import adds code to the
//! module. That code saves the frames of the wasm stack in the store when
//! the syscall starts an unwind, and takes them back during a rewind. See
//! [`wasmer::StoreObjects::unwind_start`].
//!
//! Unlike the asyncify path in [`unwind`] and [`rewind_ext`], nothing is
//! written to linear memory and no global changes. So there is no memory
//! stack to save, and the module needs no asyncify exports.

use wasmer::{UnwindError, UnwindImport, UnwindPhase, UnwindSnapshot, module_unwinds_through};

use super::*;

/// The import namespaces a module can take a WASIX syscall from.
const WASIX_NAMESPACES: [&str; 2] = ["wasix_32v1", "wasix_64v1"];

/// The namespace from which a dynamically linked module imports the
/// functions of the other modules of its tree.
const DYNAMIC_LINKING_NAMESPACE: &str = "env";

/// The custom section that marks a dynamically linked module.
const DYNAMIC_LINKING_SECTION: &str = "dylink.0";

/// The imports through which the engine's unwind support unwinds the wasm
/// stack.
///
/// A compiler that gets this list through its `unwind_imports` option
/// compiles the modules that import one of these syscalls so that the
/// syscall works without asyncify. Today that is `proc_fork` with a copy of
/// the memory.
///
/// A module of a dynamically linked tree is compiled that way too. Each
/// function it imports from `env` comes from another module of the tree, and
/// the call may lead to `proc_fork`.
pub fn engine_unwind_imports() -> Vec<UnwindImport> {
    let mut imports: Vec<UnwindImport> = WASIX_NAMESPACES
        .iter()
        .map(|namespace| UnwindImport::new(*namespace, "proc_fork"))
        .collect();
    imports.push(UnwindImport::namespace_in_modules_with(
        DYNAMIC_LINKING_NAMESPACE,
        DYNAMIC_LINKING_SECTION,
    ));
    imports
}

/// Whether `module` was compiled so that the engine can unwind the wasm
/// stack from the syscall `name`.
pub(crate) fn engine_unwinds_through(module: &Module, name: &str) -> bool {
    let info = module.info();
    WASIX_NAMESPACES
        .iter()
        .any(|namespace| module_unwinds_through(info, namespace, name))
}

/// Starts an unwind of the wasm stack by the engine.
///
/// `callback` runs when the stack has unwound to the host. It gets the saved
/// stack. To carry on, it calls [`engine_rewind`] and returns
/// [`OnCalledAction::InvokeAgain`].
#[must_use = "you must return the result immediately so the stack can unwind"]
pub(crate) fn engine_unwind<F>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    callback: F,
) -> Result<Errno, WasiError>
where
    F: FnOnce(FunctionEnvMut<'_, WasiEnv>, UnwindSnapshot) -> OnCalledAction
        + Send
        + Sync
        + 'static,
{
    if let Err(err) = ctx.as_store_mut().objects_mut().unwind_start() {
        warn!("failed to unwind the stack - {err}");
        return Err(WasiError::Exit(Errno::Noexec.into()));
    }

    let func = ctx.as_ref();
    ctx.data_mut().set_on_called(move |mut store| {
        if store.objects_mut().unwind_phase() != UnwindPhase::Unwinding {
            // The call trapped while the stack unwound. Its error says why.
            return Ok(OnCalledAction::Finish);
        }
        let snapshot = store.objects_mut().unwind_finish()?;
        trace!(
            frames = snapshot.frames().len(),
            size = snapshot.frames_size(),
            "the engine unwound the wasm stack"
        );
        let ctx = func.into_mut(&mut store);
        Ok(callback(ctx, snapshot))
    });

    // The syscall returns now, and the stack unwinds behind it.
    Ok(Errno::Success)
}

/// Starts a rewind of `snapshot` in the store of `ctx`.
///
/// `result` is what [`engine_handle_rewind`] hands to the syscall that the
/// stack rewinds to.
#[must_use = "the stack only rewinds when the function is called again"]
pub(crate) fn engine_rewind<T>(
    ctx: &mut FunctionEnvMut<'_, WasiEnv>,
    snapshot: &UnwindSnapshot,
    result: T,
) -> Errno
where
    T: serde::Serialize,
{
    let rewind_result = bincode::serde::encode_to_vec(&result, config::legacy())
        .unwrap()
        .into();
    if let Err(err) = ctx.as_store_mut().objects_mut().rewind_start(snapshot) {
        warn!("failed to rewind the stack - {err}");
        return match err {
            UnwindError::StoreBound
            | UnwindError::ExceptionsPresent
            | UnwindError::TagMismatch { .. }
            | UnwindError::Unsupported => Errno::Notsup,
            _ => Errno::Unknown,
        };
    }
    ctx.data_mut().thread.set_rewind(RewindResult {
        memory_stack: None,
        rewind_result: RewindResultType::RewindWithResult(rewind_result),
    });
    Errno::Success
}

/// Ends a rewind by the engine that reached the calling syscall.
///
/// Returns the result that [`engine_rewind`] left, or `None` when the stack
/// is not rewinding. A syscall that can start an unwind calls this before
/// anything else: until the rewind has ended, no other wasm code may run.
pub(crate) fn engine_handle_rewind<T>(
    ctx: &mut FunctionEnvMut<'_, WasiEnv>,
) -> Result<Option<T>, WasiError>
where
    T: serde::de::DeserializeOwned,
{
    {
        let mut store = ctx.as_store_mut();
        let objects = store.objects_mut();
        if objects.unwind_phase() != UnwindPhase::Rewinding {
            return Ok(None);
        }
        if let Err(err) = objects.rewind_finish() {
            warn!("failed to end the rewind of the stack - {err}");
            objects.unwind_reset();
            return Err(WasiError::Exit(Errno::Unknown.into()));
        }
    }

    let rewind_result = ctx
        .data_mut()
        .thread
        .take_rewind()
        .map(|rewind| rewind.rewind_result);
    let Some(RewindResultType::RewindWithResult(rewind_result)) = rewind_result else {
        warn!("the stack was rewound without a result for the syscall");
        return Err(WasiError::Exit(Errno::Unknown.into()));
    };
    let (result, _) = bincode::serde::decode_from_slice(&rewind_result, config::legacy())
        .expect("failed to deserialize the rewind result");
    Ok(Some(result))
}

// Cranelift is a dev-dependency on these targets only.
#[cfg(all(test, not(target_arch = "wasm32"), not(target_os = "windows")))]
#[path = "engine_unwind_test.rs"]
mod tests;
