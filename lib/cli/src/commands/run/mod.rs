#![allow(missing_docs, unused)]

mod capabilities;
mod package_source;
mod runtime;
mod target;
mod wasi;

use std::{
    borrow::Cow,
    collections::{BTreeMap, hash_map::DefaultHasher},
    fmt::{Binary, Display},
    fs::File,
    hash::{BuildHasherDefault, Hash, Hasher},
    io::{ErrorKind, LineWriter, Read, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    str::FromStr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Error, anyhow, bail};
use clap::{Parser, ValueEnum};
use colored::Colorize;
use futures::future::BoxFuture;
use indicatif::{MultiProgress, ProgressBar};
use once_cell::sync::Lazy;
use tempfile::NamedTempFile;
use url::Url;
#[cfg(feature = "sys")]
use wasmer::sys::NativeEngineExt;
use wasmer::{
    AsStoreMut, DeserializeError, Engine, Function, Imports, Instance, Module, RuntimeError, Store,
    Type, TypedFunction, Value, wat2wasm,
};

use wasmer_types::{Features, target::Target};

#[cfg(feature = "compiler")]
use wasmer_compiler::ArtifactBuild;
use wasmer_config::package::PackageSource;
use wasmer_package::utils::from_disk;
use wasmer_types::ModuleHash;

#[cfg(feature = "journal")]
use wasmer_wasix::journal::{LogFileJournal, SnapshotTrigger};
use wasmer_wasix::{
    Runtime, SpawnError, WasiError,
    bin_factory::{BinaryPackage, BinaryPackageCommand},
    journal::CompactingLogFileJournal,
    runners::{
        HOST_PANIC_TAG_VAR, MappedCommand, MappedDirectory, Runner,
        wasi::{RuntimeOrEngine, WasiRunner},
    },
    runtime::{
        InstantiationHook, InstantiationState, ModuleInput, OverriddenRuntime,
        module_cache::{CacheError, HashedModuleData},
        package_loader::PackageLoader,
        resolver::QueryError,
        task_manager::VirtualTaskManagerExt,
    },
};
use webc::Container;
use webc::metadata::Manifest;

use crate::{
    backend::RuntimeOptions,
    commands::run::{target::TargetOnDisk, wasi::Wasi},
    config::WasmerEnv,
    error::PrettyError,
    logging::Output,
};

use self::{
    package_source::CliPackageSource, runtime::MonitoringRuntime, target::ExecutableTarget,
};

const TICK: Duration = Duration::from_millis(250);

/// The unstable `wasmer run` subcommand.
#[derive(Debug, Parser)]
pub struct Run {
    #[clap(flatten)]
    env: WasmerEnv,
    #[clap(flatten)]
    rt: RuntimeOptions,
    #[clap(flatten)]
    wasi: crate::commands::run::Wasi,
    /// Set the default stack size (default is 1048576)
    #[clap(long = "stack-size")]
    stack_size: Option<usize>,
    /// The entrypoint module for webc packages.
    #[clap(short, long, aliases = &["command", "command-name"])]
    entrypoint: Option<String>,
    /// The function to invoke.
    #[clap(short, long)]
    invoke: Option<String>,
    /// Generate a coredump at this path if a WebAssembly trap occurs
    #[clap(name = "COREDUMP_PATH", long)]
    coredump_on_trap: Option<PathBuf>,
    /// Enable experimental N-API imports for modules that require them
    #[clap(long = "experimental-napi")]
    experimental_napi: bool,
    /// The file, URL, or package to run.
    #[clap(value_parser = CliPackageSource::infer)]
    input: CliPackageSource,
    /// Command-line arguments passed to the package
    args: Vec<String>,
}

impl Run {
    #[cfg(feature = "napi-v8")]
    fn module_needs_napi(module: &Module) -> bool {
        let (napi_version, napi_extension_version) = wasmer_napi::module_needs_napi(module);
        napi_version.is_some() || napi_extension_version.is_some()
    }

    /// Gives N-API to `module` and to every program that it starts.
    #[cfg(feature = "napi-v8")]
    fn maybe_wrap_runtime_with_napi(
        &self,
        module: &Module,
        runtime: Arc<dyn Runtime + Send + Sync>,
    ) -> Result<Arc<dyn Runtime + Send + Sync>, Error> {
        use anyhow::ensure;

        if !self.experimental_napi {
            ensure!(
                !Self::module_needs_napi(module),
                "This module imports N-API. Re-run with '--experimental-napi' to enable the experimental N-API runtime."
            );
            return Ok(runtime);
        }

        let hooks = NapiHook(wasmer_napi::NapiCtx::default().runtime_hooks());
        Ok(Arc::new(
            OverriddenRuntime::new(runtime).with_instantiation_hook(hooks),
        ))
    }

    #[cfg(not(feature = "napi-v8"))]
    fn maybe_wrap_runtime_with_napi(
        &self,
        _module: &Module,
        runtime: Arc<dyn Runtime + Send + Sync>,
    ) -> Result<Arc<dyn Runtime + Send + Sync>, Error> {
        Ok(runtime)
    }

    #[cfg(feature = "wasm-c-api")]
    fn module_uses_wasm_c_api(module: &Module) -> bool {
        wasmer_c_api_imports::module_wasm_c_api_version_used(module).is_some()
    }

    #[cfg(feature = "wasm-c-api")]
    fn maybe_wrap_runtime_with_wasm_c_api(
        &self,
        module: &Module,
        runtime: Arc<dyn Runtime + Send + Sync>,
    ) -> Result<Arc<dyn Runtime + Send + Sync>, Error> {
        maybe_wrap_runtime_with_wasm_c_api(module, runtime)
    }

    #[cfg(not(feature = "wasm-c-api"))]
    fn maybe_wrap_runtime_with_wasm_c_api(
        &self,
        _module: &Module,
        runtime: Arc<dyn Runtime + Send + Sync>,
    ) -> Result<Arc<dyn Runtime + Send + Sync>, Error> {
        Ok(runtime)
    }

    fn maybe_wrap_runtime_for_module(
        &self,
        module: &Module,
        runtime: Arc<dyn Runtime + Send + Sync>,
    ) -> Result<Arc<dyn Runtime + Send + Sync>, Error> {
        let runtime = self.maybe_wrap_runtime_with_napi(module, runtime)?;
        self.maybe_wrap_runtime_with_wasm_c_api(module, runtime)
    }

    #[cfg(any(feature = "napi-v8", feature = "wasm-c-api"))]
    fn resolve_wasi_command_module(
        &self,
        command_name: &str,
        pkg: &BinaryPackage,
        runtime: &Arc<dyn Runtime + Send + Sync>,
    ) -> Result<Module, Error> {
        let cmd = pkg.get_command(command_name).with_context(|| {
            format!("Unable to get metadata for the \"{command_name}\" command")
        })?;
        Ok(runtime.resolve_module_sync(ModuleInput::Command(Cow::Borrowed(cmd)), None, None)?)
    }

    pub fn execute(self, output: Output) -> ! {
        // One watch per run: the hook records into it, the exit code reads it.
        let watch = HostPanicWatch::default();
        watch_for_host_panics(watch.clone());
        let result = self.execute_inner(output, &watch);
        exit_with_wasi_exit_code(result, &watch);
    }

    #[tracing::instrument(level = "debug", name = "wasmer_run", skip_all)]
    fn execute_inner(mut self, output: Output, watch: &HostPanicWatch) -> Result<(), Error> {
        self.print_option_warnings();

        let pb = ProgressBar::new_spinner();
        pb.set_draw_target(output.draw_target());
        pb.enable_steady_tick(TICK);

        pb.set_message("Initializing the WebAssembly VM");

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        let handle = runtime.handle().clone();

        // Check for the preferred webc version.
        // Default to v3.
        let webc_version_var = std::env::var("WASMER_WEBC_VERSION");
        let preferred_webc_version = match webc_version_var.as_deref() {
            Ok("2") => webc::Version::V2,
            Ok("3") | Err(_) => webc::Version::V3,
            Ok(other) => {
                bail!("unknown webc version: '{other}'");
            }
        };

        let _guard = handle.enter();

        // Get the input file path
        let mut wasm_bytes: Option<Vec<u8>> = None;

        // Try to detect WebAssembly features before selecting a backend
        tracing::info!("Input source: {:?}", self.input);
        if let CliPackageSource::File(path) = &self.input {
            tracing::info!("Input file path: {}", path.display());

            // Try to read and detect any file that exists, regardless of extension
            let target = TargetOnDisk::from_file(path);
            if let Ok(target) = target {
                match target {
                    TargetOnDisk::WebAssemblyBinary => {
                        if let Ok(data) = std::fs::read(path) {
                            wasm_bytes = Some(data);
                        } else {
                            tracing::info!("Failed to read file: {}", path.display());
                        }
                    }
                    TargetOnDisk::Wat => match std::fs::read(path) {
                        Ok(data) => match wat2wasm(&data) {
                            Ok(wasm) => {
                                wasm_bytes = Some(wasm.to_vec());
                            }
                            Err(e) => {
                                tracing::info!(
                                    "Failed to convert WAT to Wasm for {}: {e}",
                                    path.display()
                                );
                            }
                        },
                        Err(e) => {
                            tracing::info!("Failed to read WAT file {}: {e}", path.display());
                        }
                    },
                    _ => {}
                }
            } else {
                tracing::info!(
                    "Failed to read file for feature detection: {}",
                    path.display()
                );
            }
        } else {
            tracing::info!("Input is not a file, skipping WebAssembly feature detection");
        }

        // Get engine with feature-based backend selection if possible
        let mut engine = match &wasm_bytes {
            Some(wasm_bytes) => {
                tracing::info!("Attempting to detect WebAssembly features from binary");

                self.rt.get_engine_for_module(
                    wasm_bytes,
                    &Target::default(),
                    Some(self.env.cache_dir()),
                )?
            }
            None => {
                // No WebAssembly file available for analysis, check if we have a webc package
                if let CliPackageSource::Package(pkg_source) = &self.input {
                    tracing::info!("Checking package for WebAssembly features: {}", pkg_source);
                    self.rt.get_engine(&Target::default())?
                } else {
                    tracing::info!("No feature detection possible, using default engine");
                    self.rt.get_engine(&Target::default())?
                }
            }
        };

        let engine_kind = engine.deterministic_id();
        tracing::info!("Executing on backend {engine_kind:?}");

        #[cfg(feature = "sys")]
        if engine.is_sys()
            && let Some(stack_size) = self.stack_size
        {
            wasmer_vm::set_stack_size(stack_size);
        }

        let engine = engine.clone();

        let runtime = self.wasi.prepare_runtime(
            engine,
            &self.env,
            &capabilities::get_capability_cache_path(&self.env, &self.input)?,
            runtime,
            preferred_webc_version,
            self.rt.compiler_debug_dir.is_some(),
        )?;

        // This is a slow operation, so let's temporarily wrap the runtime with
        // something that displays progress
        let monitoring_runtime = Arc::new(MonitoringRuntime::new(
            runtime,
            pb.clone(),
            output.is_quiet_or_no_tty(),
        ));
        let runtime: Arc<dyn Runtime + Send + Sync> = monitoring_runtime.runtime.clone();
        let monitoring_runtime: Arc<dyn Runtime + Send + Sync> = monitoring_runtime;

        let target = self.input.resolve_target(&monitoring_runtime, &pb)?;

        if let ExecutableTarget::Package(ref pkg) = target {
            self.wasi
                .volumes
                .extend(pkg.additional_host_mapped_directories.clone());
        }

        pb.finish_and_clear();

        if let ExecutableTarget::Package(pkg) = &target
            && pkg.webc_version == webc::Version::V2
        {
            crate::warning!(
                "WebC v2 is a deprecated format and support for it will be removed in a future release"
            );
        }

        // push the TTY state so we can restore it after the program finishes
        let tty = runtime.tty().map(|tty| tty.tty_get());

        let result = {
            match target {
                ExecutableTarget::WebAssembly {
                    module,
                    module_hash,
                    path,
                } => self.execute_wasm(&path, module, module_hash, runtime.clone()),
                ExecutableTarget::Package(pkg) => {
                    // Check if we should update the engine based on the WebC package features
                    if let Some(cmd) = pkg.get_entrypoint_command()
                        && let Some(features) = cmd.wasm_features()
                    {
                        // Get the right engine for these features
                        let backends = self.rt.get_available_backends()?;
                        let available_engines = backends
                            .iter()
                            .map(|b| b.to_string())
                            .collect::<Vec<_>>()
                            .join(", ");

                        let filtered_backends = RuntimeOptions::filter_backends_by_features(
                            backends.clone(),
                            &features,
                            &Target::default(),
                        );

                        if let Some(backend) = filtered_backends.first() {
                            let engine_id = backend.to_string();

                            // Get a new engine that's compatible with the required features
                            if let Ok(new_engine) = backend.get_engine(&Target::default(), &self.rt)
                            {
                                tracing::info!(
                                    "The command '{}' requires to run the Wasm module with the features {:?}. The backends available are {}. Choosing {}.",
                                    cmd.name(),
                                    features,
                                    available_engines,
                                    engine_id
                                );
                                // Create a new runtime with the updated engine
                                let capability_cache_path =
                                    capabilities::get_capability_cache_path(
                                        &self.env,
                                        &self.input,
                                    )?;
                                let new_runtime = self.wasi.prepare_runtime(
                                    new_engine,
                                    &self.env,
                                    &capability_cache_path,
                                    tokio::runtime::Builder::new_multi_thread()
                                        .enable_all()
                                        .build()?,
                                    preferred_webc_version,
                                    self.rt.compiler_debug_dir.is_some(),
                                )?;

                                let new_runtime = Arc::new(MonitoringRuntime::new(
                                    new_runtime,
                                    pb.clone(),
                                    output.is_quiet_or_no_tty(),
                                ));
                                // Keep the runtime until the run is over: its
                                // shutdown must not count as part of the run.
                                let result = self.execute_webc(&pkg, new_runtime.clone());
                                watch.finish_run();
                                drop(new_runtime);
                                return result;
                            }
                        }
                    }
                    self.execute_webc(&pkg, monitoring_runtime)
                }
            }
        };
        // The guest's exit code is decided. The runtime still lives (`runtime`
        // above) and shuts down when this function returns: a panic from then
        // on is printed but leaves the exit code alone.
        watch.finish_run();

        // restore the TTY state as the execution may have changed it
        if let Some(state) = tty
            && let Some(tty) = runtime.tty()
        {
            tty.tty_set(state);
        }

        if let Err(e) = &result {
            self.maybe_save_coredump(e);
        }

        result
    }

    #[tracing::instrument(skip_all)]
    fn execute_wasm(
        &self,
        path: &Path,
        module: Module,
        module_hash: ModuleHash,
        runtime: Arc<dyn Runtime + Send + Sync>,
    ) -> Result<(), Error> {
        if wasmer_wasix::is_wasi_module(&module) || wasmer_wasix::is_wasix_module(&module) {
            self.execute_wasi_module(path, module, module_hash, runtime)
        } else {
            self.execute_pure_wasm_module(&module)
        }
    }

    #[tracing::instrument(skip_all)]
    fn execute_webc(
        &self,
        pkg: &BinaryPackage,
        runtime: Arc<dyn Runtime + Send + Sync>,
    ) -> Result<(), Error> {
        let id = match self.entrypoint.as_deref() {
            Some(cmd) => cmd,
            None => pkg.infer_entrypoint()?,
        };
        let cmd = pkg
            .get_command(id)
            .with_context(|| format!("Unable to get metadata for the \"{id}\" command"))?;

        let uses = self.load_injected_packages(&runtime)?;

        if WasiRunner::can_run_command(cmd.metadata())? {
            self.run_wasi(id, pkg, uses, runtime)
        } else {
            bail!(
                "Unable to find a runner that supports \"{}\"",
                cmd.metadata().runner
            );
        }
    }

    #[tracing::instrument(level = "debug", skip_all)]
    fn load_injected_packages(
        &self,
        runtime: &Arc<dyn Runtime + Send + Sync>,
    ) -> Result<Vec<BinaryPackage>, Error> {
        let mut dependencies = Vec::new();

        for name in &self.wasi.uses {
            let specifier = name
                .parse::<PackageSource>()
                .with_context(|| format!("Unable to parse \"{name}\" as a package specifier"))?;
            let pkg = {
                let specifier = specifier.clone();
                let inner_runtime = runtime.clone();
                runtime
                    .task_manager()
                    .spawn_and_block_on(async move {
                        BinaryPackage::from_registry(&specifier, inner_runtime.as_ref()).await
                    })
                    .with_context(|| format!("Unable to load \"{name}\""))??
            };
            dependencies.push(pkg);
        }

        Ok(dependencies)
    }

    fn run_wasi(
        &self,
        command_name: &str,
        pkg: &BinaryPackage,
        uses: Vec<BinaryPackage>,
        runtime: Arc<dyn Runtime + Send + Sync>,
    ) -> Result<(), Error> {
        #[cfg(any(feature = "napi-v8", feature = "wasm-c-api"))]
        let runtime = {
            let module = self.resolve_wasi_command_module(command_name, pkg, &runtime)?;
            self.maybe_wrap_runtime_for_module(&module, runtime)?
        };

        // Assume webcs are always WASIX
        let mut runner = self.build_wasi_runner(&runtime, true)?;
        Runner::run_command(&mut runner, command_name, pkg, runtime)
    }

    #[tracing::instrument(skip_all)]
    fn execute_pure_wasm_module(&self, module: &Module) -> Result<(), Error> {
        /// The rest of the execution happens in the main thread, so we can create the
        /// store here.
        let mut store = self.rt.get_store()?;
        let imports = Imports::default();
        let instance = Instance::new(&mut store, module, &imports)
            .context("Unable to instantiate the WebAssembly module")?;

        let entry_function  = match &self.invoke {
            Some(entry) => {
                instance.exports
                    .get_function(entry)
                    .with_context(|| format!("The module doesn't export a function named \"{entry}\""))?
            },
            None => {
                instance.exports.get_function("_start")
                    .context("The module doesn't export a \"_start\" function. Either implement it or specify an entry function with --invoke")?
            }
        };

        let result = invoke_function(&instance, &mut store, entry_function, &self.args)?;

        match result {
            Ok(return_values) => {
                println!(
                    "{}",
                    return_values
                        .iter()
                        .map(|val| val.to_string())
                        .collect::<Vec<String>>()
                        .join(" ")
                );
                Ok(())
            }
            Err(err) => {
                bail!("{}", err.display(&mut store));
            }
        }
    }

    fn build_wasi_runner(
        &self,
        runtime: &Arc<dyn Runtime + Send + Sync>,
        is_wasix: bool,
    ) -> Result<WasiRunner, anyhow::Error> {
        let packages = self.load_injected_packages(runtime)?;

        let mut runner = WasiRunner::new();

        let (is_home_mapped, mapped_directories) = self.wasi.build_mapped_directories(is_wasix)?;

        runner
            .with_args(&self.args)
            .with_injected_packages(packages)
            .with_envs(self.wasi.resolved_env_vars()?)
            .with_mapped_host_commands(self.wasi.build_mapped_commands()?)
            .with_mapped_directories(mapped_directories)
            .with_mounted_directories(self.wasi.build_read_only_mounts()?)
            .with_home_mapped(is_home_mapped)
            .with_forward_host_env(self.wasi.forward_host_env)
            .with_capabilities(self.wasi.capabilities());
        if self.wasi.uid.is_some() || self.wasi.gid.is_some() {
            runner.with_identity(
                self.wasi.uid.unwrap_or(wasmer_wasix::DEFAULT_UID),
                self.wasi.gid.unwrap_or(wasmer_wasix::DEFAULT_GID),
            );
        }

        if let Some(cwd) = self.wasi.cwd.as_ref() {
            if !cwd.starts_with("/") {
                bail!("The argument to --cwd must be an absolute path");
            }
            runner.with_current_dir(cwd.clone());
        }

        if let Some(ref entry_function) = self.invoke {
            runner.with_entry_function(entry_function);
        }

        #[cfg(feature = "journal")]
        {
            for trigger in self.wasi.snapshot_on.iter().cloned() {
                runner.with_snapshot_trigger(trigger);
            }
            if self.wasi.snapshot_on.is_empty() && !self.wasi.writable_journals.is_empty() {
                runner.with_default_snapshot_triggers();
            }
            if let Some(period) = self.wasi.snapshot_interval {
                if self.wasi.writable_journals.is_empty() {
                    return Err(anyhow::format_err!(
                        "If you specify a snapshot interval then you must also specify a writable journal file"
                    ));
                }
                runner.with_snapshot_interval(Duration::from_millis(period));
            }
            if self.wasi.stop_after_snapshot {
                runner.with_stop_running_after_snapshot(true);
            }
            let (r, w) = self.wasi.build_journals()?;
            for journal in r {
                runner.with_read_only_journal(journal);
            }
            for journal in w {
                runner.with_writable_journal(journal);
            }
            runner.with_skip_stdio_during_bootstrap(self.wasi.skip_stdio_during_bootstrap);
        }

        Ok(runner)
    }

    #[tracing::instrument(skip_all)]
    fn execute_wasi_module(
        &self,
        wasm_path: &Path,
        module: Module,
        module_hash: ModuleHash,
        runtime: Arc<dyn Runtime + Send + Sync>,
    ) -> Result<(), Error> {
        let runtime = self.maybe_wrap_runtime_for_module(&module, runtime)?;
        let is_wasix = wasmer_wasix::is_wasix_module(&module);

        let mut runner = self.build_wasi_runner(&runtime, is_wasix)?;

        // A module inside a mapped directory runs under its guest path: that
        // is its argv[0] and the target of /proc/self/exe. Elsewhere it keeps
        // the host path as argv[0] and has no /proc/self/exe.
        let (_, mapped_directories) = self.wasi.build_mapped_directories(is_wasix)?;
        let guest_path = wasm_path.canonicalize().ok().and_then(|host| {
            wasmer_wasix::runners::guest_path_of_host_file(&mapped_directories, &host)
        });
        let program_name = match &guest_path {
            Some(guest_path) => {
                runner.with_exe_path(guest_path.clone());
                guest_path.clone()
            }
            None => wasm_path.display().to_string(),
        };
        runner.run_wasm(
            RuntimeOrEngine::Runtime(runtime),
            &program_name,
            module,
            module_hash,
        )
    }

    #[allow(unused_variables)]
    fn maybe_save_coredump(&self, e: &Error) {
        #[cfg(feature = "coredump")]
        if let Some(coredump) = &self.coredump_on_trap
            && let Err(e) = generate_coredump(e, self.input.to_string(), coredump)
        {
            tracing::warn!(
                error = &*e as &dyn std::error::Error,
                coredump_path=%coredump.display(),
                "Unable to generate a coredump",
            );
        }
    }

    fn print_option_warnings(&self) {
        if !self.wasi.mapped_dirs.is_empty() {
            eprintln!(
                "{}The `{}` option is deprecated and will be removed in the next major release. Please use `{}` instead.",
                "warning: ".yellow(),
                "--mapdir".yellow(),
                "--volume".green()
            );
        }
        if !self.wasi.pre_opened_directories.is_empty() {
            eprintln!(
                "{}The `{}` option is deprecated and will be removed in the next major release. Please use `{}` instead.",
                "warning: ".yellow(),
                "--dir".yellow(),
                "--volume".green()
            );
        }
    }
}

/// The N-API of `wasmer_napi`, for a module that asks for it.
#[cfg(feature = "napi-v8")]
#[derive(Debug)]
struct NapiHook(wasmer_napi::NapiRuntimeHooks);

#[cfg(feature = "napi-v8")]
impl InstantiationHook for NapiHook {
    fn additional_imports(
        &self,
        module: &Module,
        store: &mut wasmer::StoreMut,
    ) -> Result<(Imports, InstantiationState), Error> {
        InstantiationHook::additional_imports(&self.0, module, store)
    }

    fn prepare_imports(
        &self,
        module: &Module,
        store: &mut wasmer::StoreMut,
        imports: &mut Imports,
    ) -> Result<InstantiationState, Error> {
        InstantiationHook::prepare_imports(&self.0, module, store, imports)
    }

    fn configure_new_instance(
        &self,
        module: &Module,
        store: &mut wasmer::StoreMut,
        instance: &Instance,
        imported_memory: Option<&wasmer::Memory>,
        state: InstantiationState,
    ) -> Result<(), Error> {
        InstantiationHook::configure_new_instance(
            &self.0,
            module,
            store,
            instance,
            imported_memory,
            state,
        )
    }

    /// V8 keeps the bounds of the stack that it was entered on.
    fn needs_thread_stack(&self, module: &Module) -> bool {
        Run::module_needs_napi(module)
    }
}

#[cfg(feature = "wasm-c-api")]
fn maybe_wrap_runtime_with_wasm_c_api(
    module: &Module,
    runtime: Arc<dyn Runtime + Send + Sync>,
) -> Result<Arc<dyn Runtime + Send + Sync>, Error> {
    if !Run::module_uses_wasm_c_api(module) {
        return Ok(runtime);
    }

    let runtime_for_resolver = runtime.clone();
    let hooks =
        wasmer_c_api_imports::WasmCapiRuntimeHooks::new().with_resolve_module_sync(move |bytes| {
            runtime_for_resolver
                .resolve_module_sync(ModuleInput::Bytes(Cow::Owned(bytes)), None, None)
                .context("failed to resolve Wasm C API module")
        });
    Ok(Arc::new(
        OverriddenRuntime::new(runtime).with_instantiation_hook(hooks),
    ))
}

fn invoke_function(
    instance: &Instance,
    store: &mut Store,
    func: &Function,
    args: &[String],
) -> anyhow::Result<Result<Box<[Value]>, RuntimeError>> {
    let func_ty = func.ty(store);
    let required_arguments = func_ty.params().len();
    let provided_arguments = args.len();

    anyhow::ensure!(
        required_arguments == provided_arguments,
        "Function expected {required_arguments} arguments, but received {provided_arguments}"
    );

    if let Some(result_type) = func_ty.results().iter().find(|ty| ty.is_ref()) {
        bail!("Function result type {result_type} is not supported by --invoke");
    }

    let invoke_args = args
        .iter()
        .zip(func_ty.params().iter())
        .map(|(arg, param_type)| {
            parse_value(arg, *param_type)
                .with_context(|| format!("Unable to convert {arg:?} to {param_type:?}"))
        })
        .collect::<Result<Vec<_>, _>>()?;

    Ok(func.call(store, &invoke_args))
}

fn parse_value(s: &str, ty: wasmer_types::Type) -> Result<Value, Error> {
    let value = match ty {
        Type::I32 => Value::I32(s.parse()?),
        Type::I64 => Value::I64(s.parse()?),
        Type::F32 => Value::F32(s.parse()?),
        Type::F64 => Value::F64(s.parse()?),
        Type::V128 => Value::V128(s.parse()?),
        _ => bail!("There is no known conversion from {s:?} to {ty:?}"),
    };
    Ok(value)
}

#[cfg(feature = "coredump")]
fn generate_coredump(err: &Error, source_name: String, coredump_path: &Path) -> Result<(), Error> {
    let err: &wasmer::RuntimeError = match err.downcast_ref() {
        Some(e) => e,
        None => {
            log::warn!("no runtime error found to generate coredump with");
            return Ok(());
        }
    };

    let mut coredump_builder =
        wasm_coredump_builder::CoredumpBuilder::new().executable_name(&source_name);

    let mut thread_builder = wasm_coredump_builder::ThreadBuilder::new().thread_name("main");

    for frame in err.trace() {
        let coredump_frame = wasm_coredump_builder::FrameBuilder::new()
            .codeoffset(frame.func_offset() as u32)
            .funcidx(frame.func_index())
            .build();
        thread_builder.add_frame(coredump_frame);
    }

    coredump_builder.add_thread(thread_builder.build());

    let coredump = coredump_builder
        .serialize()
        .map_err(Error::msg)
        .context("Coredump serializing failed")?;

    std::fs::write(coredump_path, &coredump).with_context(|| {
        format!(
            "Unable to save the coredump to \"{}\"",
            coredump_path.display()
        )
    })?;

    Ok(())
}

/// The exit code of a run in which a host thread panicked, as of a process
/// that aborts (128 + SIGABRT).
const HOST_PANIC_EXIT_CODE: i32 = 134;

/// What the panic hook records for one run: whether a host thread panicked
/// while the run was going, and whether the run is over. A panic after the
/// run is over (the runtime shutting down) leaves the exit code alone.
#[derive(Debug, Clone, Default)]
struct HostPanicWatch {
    panicked: Arc<AtomicBool>,
    run_finished: Arc<AtomicBool>,
}

impl HostPanicWatch {
    /// Records a host panic, unless the run is over.
    fn record_panic(&self) {
        if !self.run_finished.load(Ordering::SeqCst) {
            self.panicked.store(true, Ordering::SeqCst);
        }
    }

    /// Marks the run as over: the guest's exit code is decided.
    fn finish_run(&self) {
        self.run_finished.store(true, Ordering::SeqCst);
    }

    /// Whether a host thread panicked before the run was over.
    fn host_panicked(&self) -> bool {
        self.panicked.load(Ordering::SeqCst)
    }
}

/// Records every panic of a host thread during the run into `watch`. The task
/// managers catch the panics of their worker threads (tokio, thread pools),
/// and a guest thread whose host side panicked used to finish with success:
/// the run then ended with exit code 0 after a host panic.
///
/// A runner may give the engine a tag in [`HOST_PANIC_TAG_VAR`]. The guest
/// shares the engine's stderr and can print any panic message of its own; it
/// cannot print this tag, which only the engine's environment holds: `wasmer
/// run` passes a guest only the variables named with `--env` and, with
/// `--forward-host-env`, the host's variables without this one.
fn watch_for_host_panics(watch: HostPanicWatch) {
    let tag = std::env::var(HOST_PANIC_TAG_VAR)
        .ok()
        .filter(|tag| !tag.trim().is_empty());
    install_host_panic_hook(watch, tag);
}

/// Chains a panic hook to the one installed before. The previous hook still
/// prints the panic; with a `tag` the line of [`host_panic_line`] follows, for
/// every panic, also one after the run is over. Only the exit code is limited
/// to the run ([`HostPanicWatch::record_panic`]).
fn install_host_panic_hook(watch: HostPanicWatch, tag: Option<String>) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        watch.record_panic();
        previous(info);
        if let Some(tag) = &tag {
            eprintln!("{}", host_panic_line(tag, &info.to_string()));
        }
    }));
}

/// The line that marks a host panic for a runner, on one line:
/// `wasmer host panic [<tag>]: panicked at <file>:<line>:<column>: <message>`.
fn host_panic_line(tag: &str, panic: &str) -> String {
    let panic = panic.split_whitespace().collect::<Vec<_>>().join(" ");
    format!("wasmer host panic [{tag}]: {panic}")
}

/// The exit code of the run: [`HOST_PANIC_EXIT_CODE`] when a host thread
/// panicked, whatever the guest returned, else `exit_code`.
fn run_exit_code(exit_code: i32, host_panicked: bool) -> i32 {
    if host_panicked {
        HOST_PANIC_EXIT_CODE
    } else {
        exit_code
    }
}

/// Exit the current process, using the WASI exit code if the error contains
/// one, or [`HOST_PANIC_EXIT_CODE`] if a host thread panicked during the run.
fn exit_with_wasi_exit_code(result: Result<(), Error>, watch: &HostPanicWatch) -> ! {
    let exit_code = match result {
        Ok(_) => 0,
        Err(error) => {
            match error.chain().find_map(get_exit_code) {
                Some(exit_code) => exit_code.raw(),
                None => {
                    eprintln!("{:?}", PrettyError::new(error));
                    // Something else happened
                    1
                }
            }
        }
    };
    let host_panicked = watch.host_panicked();
    if host_panicked {
        eprintln!(
            "error: a host thread of the runtime panicked during the run (see above); \
             the run failed with exit code {HOST_PANIC_EXIT_CODE}"
        );
    }
    let exit_code = run_exit_code(exit_code, host_panicked);

    std::io::stdout().flush().ok();
    std::io::stderr().flush().ok();

    std::process::exit(exit_code);
}

fn get_exit_code(
    error: &(dyn std::error::Error + 'static),
) -> Option<wasmer_wasix::types::wasi::ExitCode> {
    if let Some(WasiError::Exit(exit_code)) = error.downcast_ref() {
        return Some(*exit_code);
    }
    if let Some(error) = error.downcast_ref::<wasmer_wasix::WasiRuntimeError>() {
        return error.as_exit_code();
    }

    None
}

#[cfg(test)]
mod exit_code_tests {
    use super::{
        HOST_PANIC_EXIT_CODE, HostPanicWatch, host_panic_line, install_host_panic_hook,
        run_exit_code,
    };

    /// A panic on a host thread during the run reaches the exit code through
    /// the chained hook and the run's own watch, and the run fails with 134.
    /// A panic after the run is over (the runtime shutting down) leaves the
    /// guest's exit code alone. Other tests may panic in parallel while the
    /// hooks are installed: they can only set a watch of a run not yet over,
    /// so each assertion reads only its own watch.
    #[test]
    fn a_host_thread_panic_fails_only_the_run_it_happens_in() {
        let saved = std::panic::take_hook();

        let run = HostPanicWatch::default();
        install_host_panic_hook(run.clone(), None);
        let joined =
            std::thread::spawn(|| -> u8 { panic!("injected host panic in the run") }).join();
        assert!(joined.is_err());
        run.finish_run();
        assert!(run.host_panicked());
        assert_eq!(run_exit_code(0, run.host_panicked()), HOST_PANIC_EXIT_CODE);

        let over = HostPanicWatch::default();
        over.finish_run();
        install_host_panic_hook(over.clone(), None);
        let joined =
            std::thread::spawn(|| -> u8 { panic!("injected host panic after the run") }).join();
        assert!(joined.is_err());
        assert!(!over.host_panicked());
        assert_eq!(run_exit_code(3, over.host_panicked()), 3);

        drop(std::panic::take_hook());
        std::panic::set_hook(saved);
    }

    /// The tagged line is one line, starts with the tag and keeps the
    /// panic's location and message.
    #[test]
    fn a_host_panic_line_carries_the_tag_on_one_line() {
        let line = host_panic_line(
            "3f9a",
            "panicked at lib/wasix/src/syscalls/mod.rs:1517:22:\nfailed to deserialize",
        );
        assert_eq!(
            line,
            "wasmer host panic [3f9a]: panicked at lib/wasix/src/syscalls/mod.rs:1517:22: failed to deserialize"
        );
    }

    /// A host panic fails the run whatever the guest returned; without one
    /// the guest's exit code stands.
    #[test]
    fn a_host_panic_fails_the_run_whatever_the_guest_returned() {
        assert_eq!(run_exit_code(0, false), 0);
        assert_eq!(run_exit_code(3, false), 3);
        assert_eq!(run_exit_code(0, true), HOST_PANIC_EXIT_CODE);
        assert_eq!(run_exit_code(3, true), HOST_PANIC_EXIT_CODE);
    }
}

#[cfg(all(test, feature = "wasm-c-api"))]
mod tests {
    use std::sync::Arc;

    use super::*;
    use wasmer_wasix::{
        PluggableRuntime, WasiError, runtime::task_manager::tokio::TokioTaskManager,
    };

    fn wasm_c_api_guest() -> Vec<u8> {
        wat2wasm(
            br#"(module
                (import "wasi_snapshot_preview1" "proc_exit" (func $proc_exit (param i32)))
                (import "wasm_c_api_v0" "wasm_engine_new" (func $wasm_engine_new (result i32)))
                (import "wasm_c_api_v0" "wasm_store_new" (func $wasm_store_new (param i32) (result i32)))
                (import "wasm_c_api_v0" "wasm_module_validate" (func $wasm_module_validate (param i32 i32) (result i32)))
                (import "wasm_c_api_v0" "wasm_module_new" (func $wasm_module_new (param i32 i32) (result i32)))

                (memory (export "memory") 1)
                (data (i32.const 16) "\08\00\00\00\20\00\00\00")
                (data (i32.const 32) "\00asm\01\00\00\00")

                (func (export "_start")
                    (local $engine i32)
                    (local $store i32)
                    (local $module i32)

                    (local.set $engine (call $wasm_engine_new))
                    (if (i32.eqz (local.get $engine))
                        (then (call $proc_exit (i32.const 10))))

                    (local.set $store (call $wasm_store_new (local.get $engine)))
                    (if (i32.eqz (local.get $store))
                        (then (call $proc_exit (i32.const 11))))

                    (if (i32.eqz (call $wasm_module_validate (local.get $store) (i32.const 16)))
                        (then (call $proc_exit (i32.const 12))))

                    (local.set $module (call $wasm_module_new (local.get $store) (i32.const 16)))
                    (if (i32.eqz (local.get $module))
                        (then (call $proc_exit (i32.const 13))))
                )
            )"#,
        )
        .expect("guest wat parses")
        .into_owned()
    }

    #[test]
    fn cli_wasm_c_api_runtime_wrapper_runs_wasix_guest() {
        let wasm = wasm_c_api_guest();
        let store = Store::default();
        let module = Module::new(&store, &wasm).expect("guest module compiles");
        assert!(Run::module_uses_wasm_c_api(&module));

        let tokio_runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio runtime starts");
        let _guard = tokio_runtime.enter();
        let mut base_runtime = PluggableRuntime::new(Arc::new(TokioTaskManager::new(
            tokio_runtime.handle().clone(),
        )));
        base_runtime.set_engine(store.engine().clone());

        let runtime = maybe_wrap_runtime_with_wasm_c_api(&module, Arc::new(base_runtime))
            .expect("runtime wrapper is installed");
        let mut import_store = runtime.new_store();
        let mut import_store_mut = import_store.as_store_mut();
        let (imports, _state) = runtime
            .additional_imports(&module, &mut import_store_mut)
            .expect("wasm c api imports are created");
        assert!(imports.exists("wasm_c_api_v0", "wasm_engine_new"));

        let result = WasiRunner::new().run_wasm(
            RuntimeOrEngine::Runtime(runtime),
            "wasm-c-api-cli-smoke",
            module,
            ModuleHash::new(&wasm),
        );

        match result {
            Ok(()) => {}
            Err(err) => {
                if let Some(WasiError::Exit(code)) = err.downcast_ref::<WasiError>() {
                    panic!("guest exited with status {code}");
                }
                panic!("guest failed: {err:?}");
            }
        }
    }
}
