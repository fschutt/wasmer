//! Making an instance of a module: programs, threads and libraries of a guest all get their functions of the host here.

use wasmer::{AsStoreMut, FunctionEnv, Imports, Instance, InstantiationError, Memory, Module};

use super::linker::LinkError;
use crate::{
    WasiEnv,
    allowed_imports::{ImportNotAllowed, functions_of_the_program},
    os::task::thread::WasiThreadError,
};

/// Why there is no instance.
pub(crate) enum InstantiateError {
    ImportNotAllowed(ImportNotAllowed),
    PrepareImports(anyhow::Error),
    Create(InstantiationError),
    Configure(anyhow::Error),
}

impl From<InstantiateError> for LinkError {
    fn from(error: InstantiateError) -> Self {
        match error {
            InstantiateError::ImportNotAllowed(why) => LinkError::ImportNotAllowed(why),
            InstantiateError::PrepareImports(why) | InstantiateError::Configure(why) => {
                LinkError::RuntimeHookError(why)
            }
            InstantiateError::Create(why) => LinkError::InstantiationError(why),
        }
    }
}

impl From<InstantiateError> for WasiThreadError {
    fn from(error: InstantiateError) -> Self {
        match error {
            InstantiateError::ImportNotAllowed(why) => WasiThreadError::ImportNotAllowed(why),
            InstantiateError::PrepareImports(why) => {
                WasiThreadError::ImportPreparationFailed(why.into())
            }
            InstantiateError::Create(why) => WasiThreadError::InstanceCreateFailed(Box::new(why)),
            InstantiateError::Configure(why) => {
                WasiThreadError::InstanceConfigurationFailed(why.into())
            }
        }
    }
}

/// The memory that a module gets as `env.memory`.
pub(crate) fn imported_memory(imports: &Imports) -> Option<Memory> {
    match imports.get_export("env", "memory") {
        Some(wasmer::Extern::Memory(memory)) => Some(memory),
        _ => None,
    }
}

/// Lets the runtime add its functions to `imports`, compares what `module` wants with the list of the guest
/// ([`crate::capabilities::Capabilities::imports`]), and makes the instance.
///
/// `memory` is the memory that the module works on. Without one it is the memory in `imports`.
#[allow(clippy::result_large_err)]
pub(crate) fn instantiate(
    env: &FunctionEnv<WasiEnv>,
    store: &mut impl AsStoreMut,
    module: &Module,
    imports: &mut Imports,
    memory: Option<&Memory>,
) -> Result<Instance, InstantiateError> {
    let mut store = store.as_store_mut();
    let (runtime, allowed) = {
        let env = env.as_ref(&store);
        (env.runtime.clone(), env.capabilities.imports.clone())
    };

    let allowed = allowed.map(|allowed| (allowed, functions_of_the_program(module, imports)));
    let state = runtime
        .prepare_imports(module, &mut store, imports)
        .map_err(InstantiateError::PrepareImports)?;
    if let Some((allowed, linked)) = allowed {
        allowed
            .check(module, &linked, imports)
            .map_err(InstantiateError::ImportNotAllowed)?;
    }

    let instance = Instance::new(&mut store, module, imports).map_err(InstantiateError::Create)?;

    let memory = memory.cloned().or_else(|| imported_memory(imports));
    runtime
        .configure_new_instance(module, &mut store, &instance, memory.as_ref(), state)
        .map_err(InstantiateError::Configure)?;

    Ok(instance)
}
