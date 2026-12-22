//! WebC container support for running WASI modules

use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Error};
use tracing::Instrument;
use virtual_fs::{ArcBoxFile, FileSystem, VirtualFile};
use wasmer::{Engine, Module};
use wasmer_types::ModuleHash;
use wasmer_wasix_types::types::{__WASI_STDERR_FILENO, __WASI_STDOUT_FILENO};
use webc::metadata::{Command, annotations::Wasi};

use crate::{
    Runtime, WasiEnv, WasiEnvBuilder, WasiError, WasiRuntimeError,
    bin_factory::BinaryPackage,
    capabilities::Capabilities,
    journal::{DynJournal, DynReadableJournal, SnapshotTrigger},
    runners::{MappedDirectory, MountedDirectory, wasi_common::CommonWasiOptions},
    runtime::task_manager::VirtualTaskManagerExt,
};

use super::wasi_common::{
    ExistingMountConflictBehavior, MAPPED_CURRENT_DIR_DEFAULT_PATH, MappedCommand,
};

#[derive(Debug, Default, Clone)]
pub struct WasiRunner {
    wasi: CommonWasiOptions,
    /// The guest path of the program (`/proc/self/exe`).
    exe_path: Option<String>,
    /// The user and group id the instance runs as.
    identity: Option<(u32, u32)>,
    stdin: Option<ArcBoxFile>,
    stdout: Option<ArcBoxFile>,
    stderr: Option<ArcBoxFile>,
}

pub enum PackageOrHash<'a> {
    Package(&'a BinaryPackage),
    Hash(ModuleHash),
}

pub enum RuntimeOrEngine {
    Runtime(Arc<dyn Runtime + Send + Sync>),
    Engine(Engine),
}

impl WasiRunner {
    /// Constructs a new `WasiRunner`.
    pub fn new() -> Self {
        WasiRunner::default()
    }

    /// Returns the current entry function for this `WasiRunner`
    pub fn entry_function(&self) -> Option<String> {
        self.wasi.entry_function.clone()
    }

    /// Builder method to set the name of the entry function for this `WasiRunner`
    pub fn with_entry_function<S>(&mut self, entry_function: S) -> &mut Self
    where
        S: Into<String>,
    {
        self.wasi.entry_function = Some(entry_function.into());
        self
    }

    /// Returns the current arguments for this `WasiRunner`
    pub fn get_args(&self) -> Vec<String> {
        self.wasi.args.clone()
    }

    /// Builder method to provide CLI args to the runner
    pub fn with_args<A, S>(&mut self, args: A) -> &mut Self
    where
        A: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.wasi.args = args.into_iter().map(|s| s.into()).collect();
        self
    }

    /// Builder method to provide environment variables to the runner.
    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.wasi.env.insert(key.into(), value.into());
        self
    }

    pub fn with_envs<I, K, V>(&mut self, envs: I) -> &mut Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        for (key, value) in envs {
            self.wasi.env.insert(key.into(), value.into());
        }
        self
    }

    pub fn with_forward_host_env(&mut self, forward: bool) -> &mut Self {
        self.wasi.forward_host_env = forward;
        self
    }

    pub fn with_mapped_directories<I, D>(&mut self, dirs: I) -> &mut Self
    where
        I: IntoIterator<Item = D>,
        D: Into<MappedDirectory>,
    {
        self.with_mounted_directories(dirs.into_iter().map(Into::into).map(MountedDirectory::from))
    }

    pub fn with_home_mapped(&mut self, is_home_mapped: bool) -> &mut Self {
        self.wasi.is_home_mapped = is_home_mapped;
        self
    }

    pub fn with_mounted_directories<I, D>(&mut self, dirs: I) -> &mut Self
    where
        I: IntoIterator<Item = D>,
        D: Into<MountedDirectory>,
    {
        self.wasi.mounts.extend(dirs.into_iter().map(Into::into));
        self
    }

    /// Mount a [`FileSystem`] instance at a particular location.
    pub fn with_mount(&mut self, dest: String, fs: Arc<dyn FileSystem + Send + Sync>) -> &mut Self {
        self.wasi.mounts.push(MountedDirectory { guest: dest, fs });
        self
    }

    pub fn with_existing_mount_conflict_behavior(
        &mut self,
        behavior: ExistingMountConflictBehavior,
    ) -> &mut Self {
        self.wasi.existing_mount_conflict_behavior = behavior;
        self
    }

    /// Override the directory the WASIX instance will start in.
    /// Runs the instance as `uid`:`gid` (default 1000:1000); see
    /// [`WasiEnvBuilder::set_identity`].
    pub fn with_identity(&mut self, uid: u32, gid: u32) -> &mut Self {
        self.identity = Some((uid, gid));
        self
    }

    pub fn with_current_dir(&mut self, dir: impl Into<PathBuf>) -> &mut Self {
        self.wasi.current_dir = Some(dir.into());
        self
    }

    /// The guest path of the program, which `/proc/self/exe` links to. For a
    /// package command, [`Runner::run_command`] uses `/bin/<command>` when
    /// none is set; a module run with [`Self::run_wasm`] has none by default.
    pub fn with_exe_path(&mut self, path: impl Into<String>) -> &mut Self {
        self.exe_path = Some(path.into());
        self
    }

    /// Add a package that should be available to the instance at runtime.
    pub fn with_injected_package(&mut self, pkg: BinaryPackage) -> &mut Self {
        self.wasi.injected_packages.push(pkg);
        self
    }

    /// Add packages that should be available to the instance at runtime.
    pub fn with_injected_packages(
        &mut self,
        packages: impl IntoIterator<Item = BinaryPackage>,
    ) -> &mut Self {
        self.wasi.injected_packages.extend(packages);
        self
    }

    pub fn with_mapped_host_command(
        &mut self,
        alias: impl Into<String>,
        target: impl Into<String>,
    ) -> &mut Self {
        self.wasi.mapped_host_commands.push(MappedCommand {
            alias: alias.into(),
            target: target.into(),
        });
        self
    }

    pub fn with_mapped_host_commands(
        &mut self,
        commands: impl IntoIterator<Item = MappedCommand>,
    ) -> &mut Self {
        self.wasi.mapped_host_commands.extend(commands);
        self
    }

    pub fn capabilities_mut(&mut self) -> &mut Capabilities {
        &mut self.wasi.capabilities
    }

    pub fn with_capabilities(&mut self, capabilities: Capabilities) -> &mut Self {
        self.wasi.capabilities = capabilities;
        self
    }

    #[cfg(feature = "journal")]
    pub fn with_snapshot_trigger(&mut self, on: SnapshotTrigger) -> &mut Self {
        self.wasi.snapshot_on.push(on);
        self
    }

    #[cfg(feature = "journal")]
    pub fn with_default_snapshot_triggers(&mut self) -> &mut Self {
        for on in crate::journal::DEFAULT_SNAPSHOT_TRIGGERS {
            if !self.has_snapshot_trigger(on) {
                self.with_snapshot_trigger(on);
            }
        }
        self
    }

    #[cfg(feature = "journal")]
    pub fn has_snapshot_trigger(&self, on: SnapshotTrigger) -> bool {
        self.wasi.snapshot_on.contains(&on)
    }

    #[cfg(feature = "journal")]
    pub fn with_snapshot_interval(&mut self, period: std::time::Duration) -> &mut Self {
        if !self.has_snapshot_trigger(SnapshotTrigger::PeriodicInterval) {
            self.with_snapshot_trigger(SnapshotTrigger::PeriodicInterval);
        }
        self.wasi.snapshot_interval.replace(period);
        self
    }

    #[cfg(feature = "journal")]
    pub fn with_stop_running_after_snapshot(&mut self, stop_running: bool) -> &mut Self {
        self.wasi.stop_running_after_snapshot = stop_running;
        self
    }

    #[cfg(feature = "journal")]
    pub fn with_read_only_journal(&mut self, journal: Arc<DynReadableJournal>) -> &mut Self {
        self.wasi.read_only_journals.push(journal);
        self
    }

    #[cfg(feature = "journal")]
    pub fn with_writable_journal(&mut self, journal: Arc<DynJournal>) -> &mut Self {
        self.wasi.writable_journals.push(journal);
        self
    }

    pub fn with_skip_stdio_during_bootstrap(&mut self, skip: bool) -> &mut Self {
        self.wasi.skip_stdio_during_bootstrap = skip;
        self
    }

    pub fn with_stdin(&mut self, stdin: Box<dyn VirtualFile + Send + Sync>) -> &mut Self {
        self.stdin = Some(ArcBoxFile::new(stdin));
        self
    }

    pub fn with_stdout(&mut self, stdout: Box<dyn VirtualFile + Send + Sync>) -> &mut Self {
        self.stdout = Some(ArcBoxFile::new(stdout));
        self
    }

    pub fn with_stderr(&mut self, stderr: Box<dyn VirtualFile + Send + Sync>) -> &mut Self {
        self.stderr = Some(ArcBoxFile::new(stderr));
        self
    }

    fn ensure_tokio_runtime() -> Option<tokio::runtime::Runtime> {
        #[cfg(feature = "sys-thread")]
        {
            if tokio::runtime::Handle::try_current().is_ok() {
                return None;
            }

            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect(
                    "Failed to build a multi-threaded tokio runtime. This is necessary \
                for WASIX to work. You can provide a tokio runtime by building one \
                yourself and entering it before using WasiRunner.",
                );
            Some(rt)
        }

        #[cfg(not(feature = "sys-thread"))]
        {
            None
        }
    }

    pub fn with_asynchronous_threading(
        &mut self,
        enable_asynchronous_threading: bool,
    ) -> &mut Self {
        self.wasi
            .capabilities
            .threading
            .enable_asynchronous_threading = enable_asynchronous_threading;
        self
    }

    #[tracing::instrument(level = "debug", skip_all)]
    pub fn prepare_webc_env(
        &self,
        program_name: &str,
        wasi: &Wasi,
        pkg_or_hash: PackageOrHash,
        runtime_or_engine: RuntimeOrEngine,
        root_fs: Option<crate::fs::WasiFsRoot>,
    ) -> Result<WasiEnvBuilder, anyhow::Error> {
        let mut builder = WasiEnvBuilder::new(program_name);
        if let Some(exe_path) = &self.exe_path {
            builder.set_exe_path(exe_path.clone());
        }
        if let Some((uid, gid)) = self.identity {
            builder.set_identity(uid, gid);
        }

        match runtime_or_engine {
            RuntimeOrEngine::Runtime(runtime) => {
                builder.set_runtime(runtime);
            }
            RuntimeOrEngine::Engine(engine) => {
                builder.set_engine(engine);
            }
        }

        let container_mounts = match pkg_or_hash {
            PackageOrHash::Package(pkg) => {
                builder.add_webc(pkg.clone());
                builder.set_module_hash(pkg.hash());
                builder.include_packages(pkg.package_ids.clone());

                pkg.package_mounts.as_deref()
            }
            PackageOrHash::Hash(hash) => {
                builder.set_module_hash(hash);
                None
            }
        };

        if self.wasi.is_home_mapped {
            builder.set_current_dir(MAPPED_CURRENT_DIR_DEFAULT_PATH);
        }

        if let Some(current_dir) = &self.wasi.current_dir {
            builder.set_current_dir(current_dir.clone());
        }

        if let Some(cwd) = &wasi.cwd {
            builder.set_current_dir(cwd);
        }

        self.wasi
            .prepare_webc_env(&mut builder, container_mounts, wasi, root_fs)?;

        if let Some(stdin) = &self.stdin {
            builder.set_stdin(Box::new(stdin.clone()));
        }
        if let Some(stdout) = &self.stdout {
            builder.set_stdout(Box::new(stdout.clone()));
        }
        if let Some(stderr) = &self.stderr {
            builder.set_stderr(Box::new(stderr.clone()));
        }

        Ok(builder)
    }

    pub fn run_wasm(
        &self,
        runtime_or_engine: RuntimeOrEngine,
        program_name: &str,
        module: Module,
        module_hash: ModuleHash,
    ) -> Result<(), Error> {
        // Just keep the runtime and enter guard alive until we're done running the module
        let tokio_runtime = Self::ensure_tokio_runtime();
        let _guard = tokio_runtime.as_ref().map(|rt| rt.enter());

        let runner = self.clone();

        let wasi = webc::metadata::annotations::Wasi::new(program_name);

        let mut builder = runner.prepare_webc_env(
            program_name,
            &wasi,
            PackageOrHash::Hash(module_hash),
            runtime_or_engine,
            None,
        )?;

        #[cfg(feature = "ctrlc")]
        {
            builder = builder.attach_ctrl_c();
        }

        #[cfg(feature = "journal")]
        {
            for journal in runner.wasi.read_only_journals.iter().cloned() {
                builder.add_read_only_journal(journal);
            }
            for journal in runner.wasi.writable_journals.iter().cloned() {
                builder.add_writable_journal(journal);
            }

            if !runner.wasi.snapshot_on.is_empty() {
                for trigger in runner.wasi.snapshot_on.iter().cloned() {
                    builder.add_snapshot_trigger(trigger);
                }
            } else if !runner.wasi.writable_journals.is_empty() {
                for on in crate::journal::DEFAULT_SNAPSHOT_TRIGGERS {
                    builder.add_snapshot_trigger(on);
                }
            }

            if let Some(period) = runner.wasi.snapshot_interval {
                if runner.wasi.writable_journals.is_empty() {
                    return Err(anyhow::format_err!(
                        "If you specify a snapshot interval then you must also specify a writable journal file"
                    ));
                }
                builder.with_snapshot_interval(period);
            }

            builder.with_stop_running_after_snapshot(runner.wasi.stop_running_after_snapshot);
            builder.with_skip_stdio_during_bootstrap(runner.wasi.skip_stdio_during_bootstrap);
        }

        let env = builder.build()?;
        let runtime = env.runtime.clone();
        let tasks = runtime.task_manager().clone();

        let output = Output::of(&env);
        let mut task_handle =
            crate::bin_factory::spawn_exec_module(module, env, &runtime).context("Spawn failed")?;

        #[cfg(feature = "ctrlc")]
        task_handle.install_ctrlc_handler();
        let task_handle = async move {
            let result = task_handle.wait_finished().await;
            output.ended(&runtime).await;
            result
        }
        .in_current_span();

        let result = tasks.spawn_and_block_on(task_handle)?;
        let exit_code = result
            .map_err(|err| {
                // We do our best to recover the error
                let msg = err.to_string();
                let weak = Arc::downgrade(&err);
                Arc::into_inner(err).unwrap_or_else(|| {
                    weak.upgrade()
                        .map(|err| wasi_runtime_error_to_owned(&err))
                        .unwrap_or_else(|| {
                            WasiRuntimeError::Anyhow(Arc::new(anyhow::format_err!("{msg}")))
                        })
                })
            })
            .context("Unable to wait for the process to exit")?;

        if exit_code.raw() == 0 {
            Ok(())
        } else {
            Err(WasiRuntimeError::Wasi(crate::WasiError::Exit(exit_code)).into())
        }
    }

    /// argv[0] and the `/proc/self/exe` target of a package command: its file
    /// `/bin/<command>`, unless the package names an argv[0] (`exec_name`) or
    /// the runner was given an exe path.
    fn command_program_paths(&self, command_name: &str, wasi: &Wasi) -> (String, String) {
        let bin_path = format!("/bin/{command_name}");
        let argv0 = wasi.exec_name.clone().unwrap_or_else(|| bin_path.clone());
        let exe_path = self.exe_path.clone().unwrap_or(bin_path);
        (argv0, exe_path)
    }

    pub fn run_command(
        &mut self,
        command_name: &str,
        pkg: &BinaryPackage,
        runtime_or_engine: RuntimeOrEngine,
    ) -> Result<(), Error> {
        // Just keep the runtime and enter guard alive until we're done running the module
        let tokio_runtime = Self::ensure_tokio_runtime();
        let _guard = tokio_runtime.as_ref().map(|rt| rt.enter());

        let cmd = pkg
            .get_command(command_name)
            .with_context(|| format!("The package doesn't contain a \"{command_name}\" command"))?;

        let wasi = cmd
            .metadata()
            .annotation("wasi")?
            .unwrap_or_else(|| Wasi::new(command_name));

        let (exec_name, exe_path) = self.command_program_paths(command_name, &wasi);
        let exec_name = exec_name.as_str();

        #[allow(unused_mut)]
        let mut builder = self
            .prepare_webc_env(
                exec_name,
                &wasi,
                PackageOrHash::Package(pkg),
                runtime_or_engine,
                None,
            )
            .context("Unable to prepare the WASI environment")?;
        builder.set_exe_path(exe_path);

        #[cfg(feature = "journal")]
        {
            for journal in self.wasi.read_only_journals.iter().cloned() {
                builder.add_read_only_journal(journal);
            }
            for journal in self.wasi.writable_journals.iter().cloned() {
                builder.add_writable_journal(journal);
            }

            if !self.wasi.snapshot_on.is_empty() {
                for trigger in self.wasi.snapshot_on.iter().cloned() {
                    builder.add_snapshot_trigger(trigger);
                }
            } else if !self.wasi.writable_journals.is_empty() {
                for on in crate::journal::DEFAULT_SNAPSHOT_TRIGGERS {
                    builder.add_snapshot_trigger(on);
                }
            }

            if let Some(period) = self.wasi.snapshot_interval {
                if self.wasi.writable_journals.is_empty() {
                    return Err(anyhow::format_err!(
                        "If you specify a snapshot interval then you must also specify a journal file"
                    ));
                }
                builder.with_snapshot_interval(period);
            }

            builder.with_stop_running_after_snapshot(self.wasi.stop_running_after_snapshot);
        }

        let env = builder.build()?;
        let output = Output::of(&env);
        let runtime = env.runtime.clone();
        let command_name = command_name.to_string();
        let tasks = runtime.task_manager().clone();
        let pkg = pkg.clone();

        // Wrapping the call to `spawn_and_block_on` in a call to `spawn_await` could help to prevent deadlocks
        // because then blocking in here won't block the tokio runtime
        //
        // See run_wasm above for a possible fix
        let exit_code = tasks.spawn_and_block_on(
            async move {
                let mut task_handle =
                    crate::bin_factory::spawn_exec(pkg.into(), &command_name, env, &runtime)
                        .await
                        .context("Spawn failed")?;

                #[cfg(feature = "ctrlc")]
                task_handle.install_ctrlc_handler();

                let result = task_handle.wait_finished().await;
                output.ended(&runtime).await;
                result
                    .map_err(|err| {
                        // We do our best to recover the error
                        let msg = err.to_string();
                        let weak = Arc::downgrade(&err);
                        Arc::into_inner(err).unwrap_or_else(|| {
                            weak.upgrade()
                                .map(|err| wasi_runtime_error_to_owned(&err))
                                .unwrap_or_else(|| {
                                    WasiRuntimeError::Anyhow(Arc::new(anyhow::format_err!("{msg}")))
                                })
                        })
                    })
                    .context("Unable to wait for the process to exit")
            }
            .in_current_span(),
        )??;

        if exit_code.raw() == 0 {
            Ok(())
        } else {
            Err(WasiRuntimeError::Wasi(crate::WasiError::Exit(exit_code)).into())
        }
    }
}

impl crate::runners::Runner for WasiRunner {
    fn can_run_command(command: &Command) -> Result<bool, Error> {
        Ok(command
            .runner
            .starts_with(webc::metadata::annotations::WASI_RUNNER_URI))
    }

    #[tracing::instrument(skip_all)]
    fn run_command(
        &mut self,
        command_name: &str,
        pkg: &BinaryPackage,
        runtime: Arc<dyn Runtime + Send + Sync>,
    ) -> Result<(), Error> {
        self.run_command(command_name, pkg, RuntimeOrEngine::Runtime(runtime))
    }
}

/// The standard output and error of a run.
struct Output(Vec<crate::fs::InodeGuard>);

impl Output {
    /// How long a run goes on for the output of programs that its first program has
    /// left behind. The runner of GitHub waits as long at the end of a step.
    const LONGEST: Duration = Duration::from_secs(10);

    fn of(env: &WasiEnv) -> Output {
        let stream = |fd| env.state.fs.get_fd(fd).ok().map(|entry| entry.inode);
        Output(
            [__WASI_STDOUT_FILENO, __WASI_STDERR_FILENO]
                .into_iter()
                .filter_map(stream)
                .collect(),
        )
    }

    /// Waits until no program has the output open any more: `make 2> >(tee log)` is
    /// done when `tee` is, and not before it wrote. On a terminal nobody waits for a
    /// program in the background, as with every shell.
    async fn ended(&self, runtime: &Arc<dyn Runtime + Send + Sync>) {
        if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
            return;
        }
        let pause = Duration::from_millis(5);
        let mut waited = Duration::ZERO;
        while waited < Self::LONGEST && self.0.iter().any(|stream| stream.handle_count() > 0) {
            runtime.task_manager().sleep_now(pause).await;
            waited += pause;
        }
    }
}

fn wasi_runtime_error_to_owned(err: &WasiRuntimeError) -> WasiRuntimeError {
    match err {
        WasiRuntimeError::Init(a) => WasiRuntimeError::Init(a.clone()),
        WasiRuntimeError::Export(a) => WasiRuntimeError::Export(a.clone()),
        WasiRuntimeError::Instantiation(a) => WasiRuntimeError::Instantiation(a.clone()),
        WasiRuntimeError::Wasi(WasiError::Exit(a)) => WasiRuntimeError::Wasi(WasiError::Exit(*a)),
        WasiRuntimeError::Wasi(WasiError::ThreadExit) => {
            WasiRuntimeError::Wasi(WasiError::ThreadExit)
        }
        WasiRuntimeError::Wasi(WasiError::UnknownWasiVersion) => {
            WasiRuntimeError::Wasi(WasiError::UnknownWasiVersion)
        }
        WasiRuntimeError::Wasi(WasiError::DeepSleep(_)) => {
            WasiRuntimeError::Anyhow(Arc::new(anyhow::format_err!("deep-sleep")))
        }
        WasiRuntimeError::Wasi(WasiError::DlSymbolResolutionFailed(symbol)) => {
            WasiRuntimeError::Wasi(WasiError::DlSymbolResolutionFailed(symbol.clone()))
        }
        WasiRuntimeError::ControlPlane(a) => WasiRuntimeError::ControlPlane(a.clone()),
        WasiRuntimeError::Runtime(a) => WasiRuntimeError::Runtime(a.clone()),
        WasiRuntimeError::Thread(a) => WasiRuntimeError::Thread(a.clone()),
        WasiRuntimeError::Anyhow(a) => WasiRuntimeError::Anyhow(a.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_runs_as_its_file_in_bin() {
        let mut runner = WasiRunner::new();
        let plain = Wasi::new("python");
        assert_eq!(
            runner.command_program_paths("python", &plain),
            ("/bin/python".to_string(), "/bin/python".to_string())
        );

        // A package that names its argv[0] keeps it; the link stays the file.
        let mut named = Wasi::new("python");
        named.exec_name = Some("python3".to_string());
        assert_eq!(
            runner.command_program_paths("python", &named),
            ("python3".to_string(), "/bin/python".to_string())
        );

        runner.with_exe_path("/opt/python/bin/python3");
        assert_eq!(
            runner.command_program_paths("python", &plain).1,
            "/opt/python/bin/python3"
        );
    }

    #[test]
    fn send_and_sync() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}

        assert_send::<WasiRunner>();
        assert_sync::<WasiRunner>();
    }

    #[cfg(all(feature = "host-fs", feature = "sys"))]
    #[tokio::test]
    async fn test_volume_mount_without_webcs() {
        use std::sync::Arc;

        let tokrt = tokio::runtime::Handle::current();

        let hostdir = virtual_fs::host_fs::FileSystem::new(tokrt.clone(), "/").unwrap();
        let hostdir_dyn: Arc<dyn virtual_fs::FileSystem + Send + Sync> = Arc::new(hostdir);

        let mut envb = crate::runners::wasi::WasiRunner::new();
        envb.with_mount("/host".to_string(), hostdir_dyn);

        let annotations = webc::metadata::annotations::Wasi::new("test");

        let tm = Arc::new(crate::runtime::task_manager::tokio::TokioTaskManager::new(
            tokrt.clone(),
        ));
        let rt = crate::PluggableRuntime::new(tm);

        let envb = envb
            .prepare_webc_env(
                "test",
                &annotations,
                PackageOrHash::Hash(ModuleHash::random()),
                RuntimeOrEngine::Runtime(Arc::new(rt)),
                None,
            )
            .unwrap();

        let init = envb.build_init().unwrap();

        let fs = &init.state.fs.root_fs;

        fs.read_dir(std::path::Path::new("/host")).unwrap();
    }

    #[cfg(all(feature = "host-fs", feature = "sys"))]
    #[tokio::test]
    async fn test_volume_mount_with_webcs() {
        use std::sync::Arc;

        use wasmer_package::utils::from_bytes;

        let tokrt = tokio::runtime::Handle::current();

        let hostdir = virtual_fs::host_fs::FileSystem::new(tokrt.clone(), "/").unwrap();
        let hostdir_dyn: Arc<dyn virtual_fs::FileSystem + Send + Sync> = Arc::new(hostdir);

        let mut envb = crate::runners::wasi::WasiRunner::new();
        envb.with_mount("/host".to_string(), hostdir_dyn);

        let annotations = webc::metadata::annotations::Wasi::new("test");

        let tm = Arc::new(crate::runtime::task_manager::tokio::TokioTaskManager::new(
            tokrt.clone(),
        ));
        let mut rt = crate::PluggableRuntime::new(tm);
        rt.set_package_loader(crate::runtime::package_loader::BuiltinPackageLoader::new());

        let webc_path = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap())
            .join("../../wasmer-test-files/integration/webc/wasmer-tests--volume-static-webserver@0.1.0.webc");
        let webc_data = std::fs::read(webc_path).unwrap();
        let container = from_bytes(webc_data).unwrap();

        let binpkg = crate::bin_factory::BinaryPackage::from_webc(&container, &rt)
            .await
            .unwrap();

        let mut envb = envb
            .prepare_webc_env(
                "test",
                &annotations,
                PackageOrHash::Package(&binpkg),
                RuntimeOrEngine::Runtime(Arc::new(rt)),
                None,
            )
            .unwrap();

        envb = envb.preopen_dir("/host").unwrap();

        let init = envb.build_init().unwrap();

        let fs = &init.state.fs.root_fs;

        fs.read_dir(std::path::Path::new("/host")).unwrap();
        fs.read_dir(std::path::Path::new("/settings")).unwrap();
    }
}
