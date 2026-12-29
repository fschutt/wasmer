use std::collections::BTreeSet;

use anyhow::Result;
use clap::Parser;
use wasmer::{Extern, Store};
use wasmer_types::target::Target;
use wasmer_wasix::{WasiEnv, WasiVersion, generate_import_object_from_env};

use crate::backend::RuntimeOptions;

/// Print the functions that a guest can import from this program, one `module.name` for each line.
///
/// This is the form that `wasmer run --imports` takes: take the lines away that a guest shall not have, and hand the rest over.
#[derive(Debug, Parser)]
pub struct Imports {
    /// The functions of N-API too, which a guest gets with `wasmer run --experimental-napi`
    #[cfg(feature = "napi-v8")]
    #[clap(long = "experimental-napi")]
    experimental_napi: bool,

    #[clap(flatten)]
    rt: RuntimeOptions,
}

impl Imports {
    pub fn execute(&self) -> Result<()> {
        for function in self.functions()? {
            println!("{function}");
        }
        Ok(())
    }

    fn functions(&self) -> Result<BTreeSet<String>> {
        // the environment of a guest wants a place for its tasks
        let tasks = tokio::runtime::Runtime::new()?;
        let _entered = tasks.enter();
        let engine = self.rt.get_engine(&Target::default())?;
        let mut store = Store::new(engine.clone());
        let mut functions = BTreeSet::new();

        let guest = WasiEnv::builder("imports")
            .engine(engine)
            .finalize(&mut store)?;
        for version in [
            WasiVersion::Snapshot0,
            WasiVersion::Snapshot1,
            WasiVersion::Wasix32v1,
            WasiVersion::Wasix64v1,
        ] {
            let imports = generate_import_object_from_env(&mut store, &guest.env, version);
            functions.extend(names(&imports));
        }
        #[cfg(feature = "napi-v8")]
        if self.experimental_napi {
            functions.extend(names(&napi_imports(&mut store)?));
        }
        Ok(functions)
    }
}

fn names(imports: &wasmer::Imports) -> BTreeSet<String> {
    imports
        .iter()
        .filter(|(_, _, what)| matches!(what, Extern::Function(_)))
        .map(|(module, name, _)| format!("{module}.{name}"))
        .collect()
}

#[cfg(feature = "napi-v8")]
fn napi_imports(store: &mut Store) -> Result<wasmer::Imports> {
    use wasmer::AsStoreMut as _;

    // N-API gives its functions to a module that asks for one of them
    let asks = wasmer::wat2wasm(
        br#"(module
            (import "napi" "napi_get_undefined" (func))
            (import "napi_extension_wasmer_v0" "unofficial_napi_get_hash_seed" (func)))"#,
    )?;
    let module = wasmer::Module::new(store, asks)?;
    let hooks = wasmer_napi::NapiCtx::default().runtime_hooks();
    let (imports, _session) = hooks.additional_imports(&module, &mut store.as_store_mut())?;
    Ok(imports)
}

#[cfg(test)]
#[path = "imports_test.rs"]
mod tests;
