#![allow(clippy::result_large_err)]
use std::{
    collections::HashMap,
    future::Future,
    ops::Deref,
    path::Path,
    pin::Pin,
    sync::{Arc, RwLock},
};

use anyhow::Context;
use shared_buffer::OwnedBuffer;
use virtual_fs::{AsyncReadExt, FileSystem, HostFileIdentity};
use wasmer::{FunctionEnvMut, Module};
use wasmer_package::utils::from_bytes;
use wasmer_types::ModuleHash;

mod binary_package;
mod exec;

pub use self::{
    binary_package::*,
    exec::{
        import_package_mounts, package_command_by_name, run_exec, spawn_exec, spawn_exec_module,
        spawn_exec_wasm, spawn_load_module,
    },
};
use crate::{
    Runtime, SpawnError, VIRTUAL_ROOT_FD, WasiEnv,
    fs::Kind,
    os::{
        command::{Commands, VirtualCommand},
        task::TaskJoinHandle,
    },
    runtime::module_cache::HashedModuleData,
};

#[derive(Debug, Clone)]
pub struct BinFactory {
    pub(crate) commands: Commands,
    runtime: Arc<dyn Runtime + Send + Sync + 'static>,
    pub(crate) local: Arc<RwLock<HashMap<String, Option<CommandBinaryPackage>>>>,
    known_executables: Arc<RwLock<KnownExecutables>>,
}

impl BinFactory {
    pub fn new(runtime: Arc<dyn Runtime + Send + Sync + 'static>) -> BinFactory {
        BinFactory {
            commands: Commands::new_with_builtins(runtime.clone()),
            runtime,
            local: Arc::new(RwLock::new(HashMap::new())),
            known_executables: Arc::new(RwLock::new(KnownExecutables::default())),
        }
    }

    pub fn runtime(&self) -> &(dyn Runtime + Send + Sync) {
        self.runtime.deref()
    }

    /// Register a builtin command.
    pub fn register_builtin_command<C>(&mut self, cmd: C)
    where
        C: VirtualCommand + Send + Sync + 'static,
    {
        self.commands.register_command(cmd);
    }

    /// Register a builtin command at a custom path.
    pub fn register_builtin_command_with_path<C, P>(&mut self, cmd: C, path: P)
    where
        C: VirtualCommand + Send + Sync + 'static,
        P: Into<String>,
    {
        self.commands.register_command_with_path(cmd, path.into());
    }

    /// Register a builtin command behind an [`Arc`] at a custom path.
    pub(crate) fn register_builtin_command_with_path_shared<P>(
        &mut self,
        cmd: Arc<dyn VirtualCommand + Send + Sync + 'static>,
        path: P,
    ) where
        P: Into<String>,
    {
        self.commands
            .register_command_with_path_shared(cmd, path.into());
    }

    /// Remove all registered builtin commands.
    pub fn clear_builtin_commands(&mut self) {
        self.commands.clear();
    }

    pub fn set_binary(&self, name: &str, binary: CommandBinaryPackage) {
        let mut cache = self.local.write().unwrap();
        cache.insert(name.to_string(), Some(binary));
    }

    #[allow(clippy::await_holding_lock)]
    pub async fn get_binary(
        &self,
        name: &str,
        fs: Option<&dyn FileSystem>,
    ) -> Option<CommandBinaryPackage> {
        self.get_executable(name, fs)
            .await
            .and_then(|executable| match executable {
                Executable::Wasm(_) | Executable::Module(_) | Executable::Script(_) => None,
                Executable::BinaryPackage(pkg) => Some(pkg),
            })
    }

    /// `invoked_as` is the path the guest spelled, for a script that must be
    /// handed to its interpreter under that name rather than the path it
    /// resolved to. `None` selects the resolved path, which is what a PATH
    /// search produces on Unix.
    ///
    /// Every name here is looked up on the filesystem, builtin commands
    /// included. A caller reaches those through [`Self::try_built_in`] before
    /// it gets here, and only for the name it started with, so a shebang
    /// naming a builtin interpreter (`#!/bin/sh` where `sh` is registered
    /// rather than a file on disk) fails with
    /// [`SpawnError::BinaryNotFound`]. Running that interpreter needs the
    /// parent context `try_built_in` takes, which a spawn already under way
    /// does not hold.
    ///
    /// The program that asked for this one gets a number and no words. So a
    /// missing import is also written to the error output of the engine.
    pub fn spawn<'a>(
        &'a self,
        name: String,
        invoked_as: Option<String>,
        env: WasiEnv,
    ) -> Pin<Box<dyn Future<Output = Result<TaskJoinHandle, SpawnError>> + 'a>> {
        Box::pin(async move {
            let program = name.clone();
            let spawned = self.spawn_program(name, invoked_as, env).await;
            if let Err(SpawnError::ImportNotAllowed(why)) = &spawned {
                eprintln!("{program}: {why}");
            }
            spawned
        })
    }

    fn spawn_program<'a>(
        &'a self,
        name: String,
        invoked_as: Option<String>,
        env: WasiEnv,
    ) -> Pin<Box<dyn Future<Output = Result<TaskJoinHandle, SpawnError>> + 'a>> {
        Box::pin(async move {
            let mut name = name;
            let mut invoked_as = invoked_as;
            // Held back until the interpreter is known to resolve. On
            // `proc_exec4`'s non-vfork path this state is shared with a caller
            // that keeps running when the spawn fails, and a shebang rewrite
            // adds arguments that were never in its argv.
            let mut rewritten_args: Option<Vec<Vec<u8>>> = None;

            // A shebang is handled by the kernel on Unix. WASIX's binary factory
            // fills that role for virtual filesystems, so resolve scripts here
            // before trying to compile their bytes as WebAssembly. Each round
            // is a filesystem lookup: see this method's docs for why a builtin
            // interpreter is out of reach.
            for _ in 0..MAX_SHEBANG_DEPTH {
                let (resolved_name, executable, sample) = self
                    .get_executable_for_spawn(name.as_str(), &env)
                    .await?
                    .ok_or_else(|| SpawnError::BinaryNotFound {
                        binary: name.clone(),
                    })?;
                name = resolved_name;

                match executable {
                    Executable::Wasm(bytes) => {
                        let data = HashedModuleData::new(bytes.clone());
                        if let Some(sample) = sample {
                            self.known_executables.write().unwrap().remember(
                                sample.identity,
                                *data.hash(),
                                sample.taken_ns,
                            );
                        }
                        commit_script_args(&env, rewritten_args);
                        let exe = ExePathGuard::set(&env, &name);
                        let spawned =
                            spawn_exec_wasm(data, name.as_str(), env, &self.runtime).await;
                        return exe.keep_if_ok(spawned);
                    }
                    Executable::Module(module) => {
                        commit_script_args(&env, rewritten_args);
                        let exe = ExePathGuard::set(&env, &name);
                        return exe.keep_if_ok(spawn_exec_module(module, env, &self.runtime));
                    }
                    Executable::BinaryPackage(pkg) => {
                        let exe_path = {
                            // Resolve the command first: a package without this
                            // entrypoint is a failed spawn, not a rewrite.
                            let cmd = package_command_by_name(&pkg, name.as_str())?;
                            commit_script_args(&env, rewritten_args);
                            let itself = env.state.fs.exe_path().as_ref() == Some(&name);
                            env.prepare_spawn(cmd, itself);
                            self.name_for_itself(cmd, &name)
                        };

                        let exe = ExePathGuard::set(&env, &exe_path);
                        let spawned = spawn_exec(pkg, name.as_str(), env, &self.runtime).await;
                        return exe.keep_if_ok(spawned);
                    }
                    Executable::Script(script) => {
                        let script_path = invoked_as.unwrap_or_else(|| name.clone());
                        let args = match &rewritten_args {
                            Some(args) => args.clone(),
                            None => env.state.args.lock().unwrap().clone(),
                        };
                        let (interpreter, args) = script_command(&script_path, script, &args);
                        rewritten_args = Some(args);
                        name = interpreter;
                        // The next round resolves the interpreter, which the
                        // shebang line named directly.
                        invoked_as = Some(name.clone());
                    }
                }
            }

            Err(SpawnError::ShebangLoop)
        })
    }

    /// Where a program of the command at `path` finds itself (`/proc/self/exe`).
    /// A package may start a program under the name of another command, its
    /// `argv[0]`: `clang` runs a small driver as `clang-16`, and that is the
    /// command with the compiler that the driver starts.
    fn name_for_itself(&self, command: &BinaryPackageCommand, path: &str) -> String {
        let exec_name = match command.metadata().wasi() {
            Ok(Some(wasi)) => wasi.exec_name,
            _ => None,
        };
        exec_name
            .filter(|name| !name.contains('/'))
            .and_then(|name| {
                Path::new(path)
                    .with_file_name(name)
                    .to_str()
                    .map(String::from)
            })
            .filter(|other| matches!(self.local.read().unwrap().get(other), Some(Some(_))))
            .unwrap_or_else(|| path.to_string())
    }

    pub fn try_built_in(
        &self,
        name: String,
        parent_ctx: Option<&FunctionEnvMut<'_, WasiEnv>>,
        builder: &mut Option<WasiEnv>,
    ) -> Result<TaskJoinHandle, SpawnError> {
        // We check for built in commands
        if let Some(parent_ctx) = parent_ctx {
            if self.commands.exists(name.as_str()) {
                return self.commands.exec(parent_ctx, name.as_str(), builder);
            }
        } else if self.commands.exists(name.as_str()) {
            tracing::warn!("builtin command without a parent ctx - {}", name);
        }
        Err(SpawnError::BinaryNotFound { binary: name })
    }

    // TODO: remove allow once BinFactory is refactored
    // currently fine because a BinFactory is only used by a single process tree
    #[allow(clippy::await_holding_lock)]
    pub async fn get_executable(
        &self,
        name: &str,
        fs: Option<&dyn FileSystem>,
    ) -> Option<Executable> {
        let name = name.to_string();

        // Return early if the path is already cached
        {
            let cache = self.local.read().unwrap();
            if let Some(data) = cache.get(&name) {
                return data.clone().map(Executable::BinaryPackage);
            }
        }

        let mut cache = self.local.write().unwrap();

        // Check the cache again to avoid a race condition where the cache was populated inbetween the fast path and here
        if let Some(data) = cache.get(&name) {
            return data.clone().map(Executable::BinaryPackage);
        }

        // Check the filesystem for the file
        if name.starts_with('/')
            && let Some(fs) = fs
        {
            match load_executable_from_filesystem(fs, name.as_ref(), self.runtime(), None).await {
                Ok((executable, _)) => {
                    if let Executable::BinaryPackage(pkg) = &executable {
                        cache.insert(name, Some(pkg.clone()));
                    }

                    return Some(executable);
                }
                Err(e) => {
                    tracing::warn!(
                        path = name,
                        error = &*e,
                        "Unable to load the package from disk"
                    );
                }
            }
        }

        // Do not negatively cache filesystem lookups: package managers and
        // running guests can create executables after an earlier miss.
        None
    }

    async fn get_executable_for_spawn(
        &self,
        name: &str,
        env: &WasiEnv,
    ) -> Result<Option<(String, Executable, Option<FileSample>)>, SpawnError> {
        if name.contains('/') {
            let name = if name.starts_with('/') {
                name.to_string()
            } else {
                env.state.fs.relative_path_to_absolute(name.to_string())
            };
            let executable = self.get_executable_from_wasi_fs(&name, env).await?;
            return Ok(executable.map(|(executable, sample)| (name, executable, sample)));
        }

        for directory in executable_search_path(env) {
            let path = if directory.is_empty() {
                name.to_string()
            } else {
                format!("{}/{}", directory.trim_end_matches('/'), name)
            };
            let path = if path.starts_with('/') {
                path
            } else {
                env.state.fs.relative_path_to_absolute(path)
            };
            if let Some((executable, sample)) = self.get_executable_from_wasi_fs(&path, env).await?
            {
                return Ok(Some((path, executable, sample)));
            }
        }

        Ok(None)
    }

    async fn get_executable_from_wasi_fs(
        &self,
        path: &str,
        env: &WasiEnv,
    ) -> Result<Option<(Executable, Option<FileSample>)>, SpawnError> {
        if let Some(binary) = self.local.read().unwrap().get(path).cloned().flatten() {
            return Ok(Some((Executable::BinaryPackage(binary), None)));
        }

        let known = Some(&*self.known_executables);
        match load_executable_from_wasi_fs(env, Path::new(path), self.runtime(), known).await {
            Ok((executable, sample)) => {
                if let Executable::BinaryPackage(package) = &executable {
                    self.local
                        .write()
                        .unwrap()
                        .insert(path.to_string(), Some(package.clone()));
                }
                Ok(Some((executable, sample)))
            }
            // A script whose shebang cannot be used is not a missing file, and
            // continuing the PATH walk would report the wrong error.
            Err(error) if error.downcast_ref::<MalformedShebang>().is_some() => {
                Err(SpawnError::InvalidShebang {
                    path: path.to_string(),
                })
            }
            Err(error) => {
                tracing::debug!(path, error = &*error, "Unable to load executable");
                Ok(None)
            }
        }
    }
}

/// Points `/proc/self/exe` of a process being spawned at the program it
/// loads. A spawn that fails puts the previous path back: on `proc_exec4`'s
/// non-vfork path the caller shares this state and keeps running its own
/// program.
struct ExePathGuard {
    state: Arc<crate::state::WasiState>,
    previous: Option<String>,
}

impl ExePathGuard {
    fn set(env: &WasiEnv, path: &str) -> Self {
        let state = env.state.clone();
        let previous = state.fs.exe_path();
        state.fs.set_exe_path(path);
        Self { state, previous }
    }

    fn keep_if_ok<T, E>(self, result: Result<T, E>) -> Result<T, E> {
        if result.is_err() {
            self.state.fs.replace_exe_path(self.previous);
        }
        result
    }
}

fn executable_search_path(env: &WasiEnv) -> Vec<String> {
    env.state
        .envs
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find_map(|entry| {
            entry
                .strip_prefix(b"PATH=")
                .map(|path| String::from_utf8_lossy(path).into_owned())
        })
        .unwrap_or_else(|| "/usr/local/bin:/bin:/usr/bin".to_string())
        .split(':')
        .map(str::to_string)
        .collect()
}

pub enum Executable {
    Wasm(OwnedBuffer),
    /// The module of a host file that was spawned before and has not changed since. The file was not read.
    Module(Module),
    BinaryPackage(CommandBinaryPackage),
    Script(Shebang),
}

/// Executables a single spawn may walk through: five nested scripts and the
/// thing the last one names. Linux runs a chain of five and answers `ELOOP` at
/// six, whatever the last one names.
const MAX_SHEBANG_DEPTH: usize = 6;

/// Linux reads the shebang out of a buffer of `BINPRM_BUF_SIZE` bytes and
/// refuses to exec an interpreter path that the buffer truncated.
const MAX_SHEBANG_LINE: usize = 256;

#[derive(Debug)]
pub struct Shebang {
    interpreter: String,
    argument: Option<String>,
}

/// A file that starts with `#!` is a script and nothing else: Linux commits to
/// the script handler on those two bytes and never falls back to another
/// format. A line this runtime cannot use is therefore ENOEXEC, not something
/// to hand to the Wasm compiler.
#[derive(Debug, thiserror::Error)]
#[error("the shebang line cannot be used")]
struct MalformedShebang;

enum ShebangLine {
    Absent,
    Malformed,
    Parsed(Shebang),
}

fn parse_shebang(bytes: &[u8]) -> ShebangLine {
    if !bytes.starts_with(b"#!") {
        return ShebangLine::Absent;
    }

    let window = &bytes[..bytes.len().min(MAX_SHEBANG_LINE)];
    let line = match window.iter().position(|byte| *byte == b'\n') {
        Some(end) => &window[..end],
        // Without a newline the line ends where the file does, so anything
        // reaching the end of the window is truncated.
        None if bytes.len() < MAX_SHEBANG_LINE => window,
        None => return ShebangLine::Malformed,
    };

    // WASIX resolves paths as UTF-8 strings. Linux takes them as bytes, so a
    // path this runtime cannot represent is reported rather than ignored.
    let Ok(line) = std::str::from_utf8(&line[2..]) else {
        return ShebangLine::Malformed;
    };
    // Linux knows blanks and tabs here. A `\r` belongs to the name or to the
    // argument: a script with the line ends of Windows does not start there.
    let blank = [' ', '\t'];
    let line = line.trim_matches(blank);

    let (interpreter, argument) = line
        .split_once(blank)
        .map(|(interpreter, argument)| {
            (interpreter, Some(argument.trim_matches(blank).to_string()))
        })
        .unwrap_or((line, None));

    if interpreter.is_empty() {
        return ShebangLine::Malformed;
    }

    ShebangLine::Parsed(Shebang {
        interpreter: interpreter.to_string(),
        argument: argument.filter(|argument| !argument.is_empty()),
    })
}

/// Applies the argv a shebang rewrote, once the executable it named has been
/// found. Nothing before this point may disturb the caller's argv.
fn commit_script_args(env: &WasiEnv, args: Option<Vec<Vec<u8>>>) {
    if let Some(args) = args {
        *env.state.args.lock().unwrap() = args;
    }
}

fn script_command(
    script_name: &str,
    script: Shebang,
    original_args: &[Vec<u8>],
) -> (String, Vec<Vec<u8>>) {
    let user_args = original_args.iter().skip(1).cloned();

    // As on Unix, whatever follows the interpreter on the shebang line is a
    // single argument. `/usr/bin/env` needs no special case: it resolves like
    // any other interpreter, and the `env` shipped by `wasmer/coreutils` does
    // its own `-S` splitting.
    // The caller's own arguments are bytes and pass through unchanged.
    let args = std::iter::once(script.interpreter.clone().into_bytes())
        .chain(script.argument.map(String::into_bytes))
        .chain(std::iter::once(script_name.as_bytes().to_vec()))
        .chain(user_args)
        .collect();

    (script.interpreter, args)
}

/// Also returns the sample of the host file that was read, if it is one.
///
/// If `known` holds this file under the same identity, the file is not read and the module comes
/// from the module cache.
async fn load_executable_from_filesystem(
    fs: &dyn FileSystem,
    path: &Path,
    rt: &(dyn Runtime + Send + Sync),
    known: Option<&RwLock<KnownExecutables>>,
) -> Result<(Executable, Option<FileSample>), anyhow::Error> {
    let mut f = fs
        .new_open_options()
        .read(true)
        .open(path)
        .context("Unable to open the file")?;

    // Fast path if the file is fully available in memory. This prevents a
    // redundant copy and keeps executable classification in one place.
    if let Some(buf) = f.as_owned_buffer() {
        return Ok((load_executable_from_buffer(buf, rt).await?, None));
    }

    // The time is taken first, then the identity, both before the file is read. A change after
    // that leaves an identity that no later spawn matches. `remember` needs this time. The time
    // after the read and the hash is wrong for it: a file written just before the identity was
    // taken could look settled by then.
    let taken_ns = unix_now_ns();
    let sample = f
        .host_identity()
        .map(|identity| FileSample { identity, taken_ns });
    if let (Some(sample), Some(known)) = (&sample, known)
        && let Some(module) = known_module(known, &sample.identity, rt).await
    {
        return Ok((Executable::Module(module), Some(*sample)));
    }

    // Only a file that `remember` is going to keep needs the barrier, and it comes before the read.
    // A sample of a file that changed a moment ago is returned as it is. `remember` drops it.
    // A program that holds a writable shared mapping of the file can change the bytes without a
    // change of the identity, as long as the page that it writes to is dirty. After the barrier a
    // write has to fault again, and a fault moves the modification time. A file on a file system
    // that cannot promise this loses its sample, and it is read again at each spawn.
    let sample = sample.filter(|sample| !sample.is_settled() || f.settle_host_file());

    let mut data = Vec::with_capacity(f.size() as usize);
    f.read_to_end(&mut data).await.context("Read failed")?;
    let executable = load_executable_from_buffer(OwnedBuffer::from_bytes(data), rt).await?;
    Ok((executable, sample))
}

async fn load_executable_from_wasi_fs(
    env: &WasiEnv,
    path: &Path,
    rt: &(dyn Runtime + Send + Sync),
    known: Option<&RwLock<KnownExecutables>>,
) -> Result<(Executable, Option<FileSample>), anyhow::Error> {
    // Resolving through the inode tree follows symlinks and reaches a file that
    // only exists in memory, but it sees only what a preopen covers. Without a
    // matching one the virtual root has nothing to offer, so fall back to
    // opening the root filesystem, which is where executables were found
    // before. That fallback does not follow symlinks.
    let inode = match env.state.fs.get_inode_at_path(
        &env.state.inodes,
        VIRTUAL_ROOT_FD,
        path.to_string_lossy().as_ref(),
        true,
    ) {
        Ok(inode) => inode,
        Err(error) => {
            tracing::debug!(
                %error,
                path = path.to_string_lossy().as_ref(),
                "Unable to resolve executable through the preopens",
            );
            return load_executable_from_filesystem(env.fs_root(), path, rt, known).await;
        }
    };

    let (buffer, backing_path) = {
        let kind = inode.read();
        match &*kind {
            Kind::File { handle, path, .. } => {
                let buffer = handle
                    .as_ref()
                    .and_then(|handle| handle.read().unwrap().as_owned_buffer());
                (buffer, path.clone())
            }
            _ => anyhow::bail!("Executable is not a regular file"),
        }
    };

    if let Some(buffer) = buffer {
        Ok((load_executable_from_buffer(buffer, rt).await?, None))
    } else {
        load_executable_from_filesystem(&env.state.fs.root_fs, &backing_path, rt, known).await
    }
}

async fn load_executable_from_buffer(
    buffer: OwnedBuffer,
    rt: &(dyn Runtime + Send + Sync),
) -> Result<Executable, anyhow::Error> {
    if wasmer_package::utils::is_container(buffer.as_slice()) {
        let bytes = buffer.clone().into_bytes();
        if let Ok(container) = from_bytes(bytes) {
            let package = BinaryPackage::from_webc(&container, rt)
                .await
                .context("Unable to load the package")?;
            return Ok(Executable::BinaryPackage(package.into()));
        }
    }

    match parse_shebang(buffer.as_slice()) {
        ShebangLine::Parsed(script) => Ok(Executable::Script(script)),
        ShebangLine::Malformed => Err(MalformedShebang.into()),
        ShebangLine::Absent => Ok(Executable::Wasm(buffer)),
    }
}

/// The identity of a host file and the time before it was taken, which is also before the file was
/// read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileSample {
    identity: HostFileIdentity,
    /// Nanoseconds since the Unix epoch.
    taken_ns: i128,
}

impl FileSample {
    /// Whether the file had not changed for the settling time when the identity was taken.
    fn is_settled(&self) -> bool {
        KnownExecutables::is_settled(&self.identity, self.taken_ns)
    }
}

/// The hash of the bytes of each host executable at its last spawn, with the identity of the file
/// they were read from.
///
/// A file that is spawned again with the same identity holds the same bytes. Its module is then
/// asked of the module cache by the remembered hash, and the file is neither read nor hashed again.
#[derive(Debug, Default)]
struct KnownExecutables {
    by_file: HashMap<(u64, u64), (HostFileIdentity, ModuleHash)>,
}

impl KnownExecutables {
    /// A file that changed less than this long before its identity was taken is not remembered. The
    /// clock of a file system ticks in steps, and a second change within the same step would leave
    /// the identity as it was. Once the identity was taken that long after the last change, no
    /// later change can share its step.
    const SETTLE_NS: i128 = 2_000_000_000;

    /// Bounds the memory of an embedder that runs for a long time.
    const MAX_FILES: usize = 1024;

    fn is_settled(identity: &HostFileIdentity, taken_ns: i128) -> bool {
        taken_ns - identity.modified_ns.max(identity.changed_ns) > Self::SETTLE_NS
    }

    fn lookup(&self, identity: &HostFileIdentity) -> Option<ModuleHash> {
        let (known, hash) = self.by_file.get(&(identity.device, identity.inode))?;
        (known == identity).then_some(*hash)
    }

    /// `taken_ns` is the time before the identity was taken, not the time of this call: the file is
    /// read and hashed in between, and that can take longer than the settling time.
    fn remember(&mut self, identity: HostFileIdentity, hash: ModuleHash, taken_ns: i128) {
        if !Self::is_settled(&identity, taken_ns) {
            return;
        }
        let key = (identity.device, identity.inode);
        if self.by_file.len() >= Self::MAX_FILES && !self.by_file.contains_key(&key) {
            self.by_file.clear();
        }
        self.by_file.insert(key, (identity, hash));
    }

    fn forget(&mut self, identity: &HostFileIdentity) {
        self.by_file.remove(&(identity.device, identity.inode));
    }
}

/// The module of a file that was spawned before and has not changed since, if the module cache
/// still holds it.
async fn known_module(
    known: &RwLock<KnownExecutables>,
    identity: &HostFileIdentity,
    rt: &(dyn Runtime + Send + Sync),
) -> Option<Module> {
    let hash = known.read().unwrap().lookup(identity)?;
    match rt.module_cache().load(hash, &rt.engine()).await {
        Ok(module) => Some(module),
        Err(_) => {
            known.write().unwrap().forget(identity);
            None
        }
    }
}

fn unix_now_ns() -> i128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos() as i128)
}

#[cfg(test)]
mod tests {
    use std::{path::Path, sync::Arc};

    use virtual_fs::{AsyncWriteExt, FileSystem, HostFileIdentity};
    use wasmer::Engine;
    use wasmer_types::ModuleHash;
    use wasmer_wasix_types::wasi::Errno;

    use super::{
        Executable, KnownExecutables, MAX_SHEBANG_LINE, Shebang, ShebangLine,
        load_executable_from_wasi_fs, parse_shebang, script_command,
    };
    use crate::{SpawnError, VIRTUAL_ROOT_FD, WasiEnvBuilder};

    fn expect_parsed(line: ShebangLine) -> Shebang {
        match line {
            ShebangLine::Parsed(script) => script,
            ShebangLine::Absent => panic!("expected a shebang"),
            ShebangLine::Malformed => panic!("expected a usable shebang"),
        }
    }

    #[test]
    fn parses_env_shebang() {
        let script = expect_parsed(parse_shebang(
            b"#!/usr/bin/env node\nconsole.log('hello')\n",
        ));
        assert_eq!(script.interpreter, "/usr/bin/env");
        assert_eq!(script.argument.as_deref(), Some("node"));
    }

    #[test]
    fn a_carriage_return_belongs_to_the_shebang() {
        let script = expect_parsed(parse_shebang(b"#!/bin/bash -e\r\necho hello\r\n"));
        assert_eq!(script.interpreter, "/bin/bash");
        assert_eq!(script.argument.as_deref(), Some("-e\r"));
        let script = expect_parsed(parse_shebang(b"#!/bin/bash\r\necho hello\r\n"));
        assert_eq!(script.interpreter, "/bin/bash\r");
    }

    #[test]
    fn ignores_regular_files() {
        assert!(matches!(
            parse_shebang(b"console.log('hello')\n"),
            ShebangLine::Absent
        ));
    }

    #[test]
    fn a_line_longer_than_the_kernel_buffer_is_rejected() {
        // Linux fits the whole line, `#!` and newline included, in
        // BINPRM_BUF_SIZE and refuses to exec a path the buffer truncated.
        let fits = format!("#!/{}\n", "y".repeat(MAX_SHEBANG_LINE - 4));
        assert_eq!(fits.len(), MAX_SHEBANG_LINE);
        assert!(matches!(
            parse_shebang(fits.as_bytes()),
            ShebangLine::Parsed(_)
        ));

        let one_too_long = format!("#!/{}\n", "y".repeat(MAX_SHEBANG_LINE - 3));
        assert_eq!(one_too_long.len(), MAX_SHEBANG_LINE + 1);
        assert!(matches!(
            parse_shebang(one_too_long.as_bytes()),
            ShebangLine::Malformed
        ));
    }

    #[test]
    fn a_short_line_needs_no_newline() {
        let Shebang {
            interpreter,
            argument,
        } = expect_parsed(parse_shebang(b"#!/bin/echo hi"));
        assert_eq!(interpreter, "/bin/echo");
        assert_eq!(argument.as_deref(), Some("hi"));
    }

    #[test]
    fn a_non_utf8_interpreter_is_rejected_rather_than_compiled() {
        // Linux runs this: paths there are bytes. WASIX resolves paths as
        // UTF-8, so the honest answer is ENOEXEC, never a Wasm compile error.
        assert!(matches!(
            parse_shebang(b"#!/usr/bin/int\xff\xfebad\n"),
            ShebangLine::Malformed
        ));
    }

    #[test]
    fn an_empty_interpreter_is_rejected() {
        assert!(matches!(parse_shebang(b"#!\n"), ShebangLine::Malformed));
        assert!(matches!(parse_shebang(b"#!   \n"), ShebangLine::Malformed));
    }

    #[test]
    fn script_keeps_the_path_the_caller_spelled() {
        // execv("./tool", ...) on Linux hands the interpreter "./tool", not the
        // path the kernel resolved it to.
        let script = expect_parsed(parse_shebang(b"#!/bin/interp\n"));
        let original = vec![b"./tool".to_vec(), b"arg".to_vec()];
        let (interpreter, args) = script_command("./tool", script, &original);

        assert_eq!(interpreter, "/bin/interp");
        assert_eq!(as_strs(&args), ["/bin/interp", "./tool", "arg"]);
    }

    #[test]
    fn env_shebang_execs_env_itself() {
        let script = expect_parsed(parse_shebang(b"#!/usr/bin/env node\n"));
        let original = vec![b"next".to_vec(), b"dev".to_vec()];
        let (interpreter, args) = script_command("/workspace/.bin/next", script, &original);

        assert_eq!(interpreter, "/usr/bin/env");
        assert_eq!(
            as_strs(&args),
            ["/usr/bin/env", "node", "/workspace/.bin/next", "dev"]
        );
    }

    #[test]
    fn env_split_string_stays_one_argument() {
        let script = expect_parsed(parse_shebang(b"#!/usr/bin/env -S node --no-warnings\n"));
        let original = vec![b"tool".to_vec(), b"input.js".to_vec()];
        let (interpreter, args) = script_command("/workspace/tool", script, &original);

        assert_eq!(interpreter, "/usr/bin/env");
        assert_eq!(
            as_strs(&args),
            [
                "/usr/bin/env",
                "-S node --no-warnings",
                "/workspace/tool",
                "input.js"
            ]
        );
    }

    #[test]
    fn direct_shebang_inserts_optional_argument_before_script() {
        let script = expect_parsed(parse_shebang(b"#!/bin/bash -e\n"));
        let original = vec![b"script".to_vec(), b"hello".to_vec()];
        let (interpreter, args) = script_command("/workspace/script", script, &original);

        assert_eq!(interpreter, "/bin/bash");
        assert_eq!(
            as_strs(&args),
            ["/bin/bash", "-e", "/workspace/script", "hello"]
        );
    }

    #[test]
    fn script_passes_non_utf8_arguments_through() {
        // Linux hands argv bytes to the interpreter unchanged.
        let script = expect_parsed(parse_shebang(b"#!/bin/bash\n"));
        let original = vec![b"script".to_vec(), vec![0x61, 0x80, 0x62]];
        let (_, args) = script_command("/workspace/script", script, &original);

        assert_eq!(
            args,
            vec![
                b"/bin/bash".to_vec(),
                b"/workspace/script".to_vec(),
                vec![0x61, 0x80, 0x62],
            ]
        );
    }

    fn as_strs(args: &[Vec<u8>]) -> Vec<&str> {
        args.iter()
            .map(|arg| std::str::from_utf8(arg).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn loads_shebang_through_relative_symlink() {
        let mut builder = WasiEnvBuilder::new("test").engine(Engine::default());
        builder.preopen_vfs_dirs(["/".to_string()]).unwrap();
        let env = builder.build().unwrap();
        let fs = &env.state.fs.root_fs;
        fs.create_dir(Path::new("/pkg")).unwrap();

        let mut target = fs
            .new_open_options()
            .create(true)
            .write(true)
            .open(Path::new("/pkg/next"))
            .unwrap();
        target
            .write_all(b"#!/usr/bin/env node\nconsole.log('hello')\n")
            .await
            .unwrap();
        fs.create_symlink(Path::new("../pkg/next"), Path::new("/bin/next"))
            .unwrap();

        let (executable, _) =
            load_executable_from_wasi_fs(&env, Path::new("/bin/next"), env.runtime(), None)
                .await
                .unwrap();
        assert!(matches!(executable, Executable::Script(_)));
    }

    #[tokio::test]
    async fn loads_an_executable_outside_every_preopen() {
        // An embedder that preopens only its own directory still gets to exec
        // what it wrote elsewhere; the inode tree offers nothing there, since
        // the root holds preopens alone.
        let backing = virtual_fs::mem_fs::FileSystem::default();
        backing.create_dir(Path::new("/app")).unwrap();
        backing.create_dir(Path::new("/bin")).unwrap();

        let mut builder = WasiEnvBuilder::new("test")
            .engine(Engine::default())
            .fs(Arc::new(backing) as Arc<dyn FileSystem + Send + Sync>);
        builder.preopen_vfs_dirs(["/app".to_string()]).unwrap();
        let env = builder.build().unwrap();
        let fs = &env.state.fs.root_fs;

        let mut target = fs
            .new_open_options()
            .create(true)
            .write(true)
            .open(Path::new("/bin/tool"))
            .unwrap();
        target.write_all(b"#!/bin/sh\necho hello\n").await.unwrap();

        assert!(
            env.state
                .fs
                .get_inode_at_path(&env.state.inodes, VIRTUAL_ROOT_FD, "/bin/tool", true)
                .is_err(),
            "the preopens should not cover this path, or the test proves nothing"
        );

        let (executable, _) =
            load_executable_from_wasi_fs(&env, Path::new("/bin/tool"), env.runtime(), None)
                .await
                .unwrap();
        assert!(matches!(executable, Executable::Script(_)));
    }

    #[tokio::test]
    async fn a_failed_script_spawn_leaves_the_caller_argv_alone() {
        // `proc_exec4` shares this state with a caller that keeps running when
        // the spawn fails, so a shebang naming a missing interpreter must not
        // leave the caller holding arguments it never had.
        let backing = virtual_fs::mem_fs::FileSystem::default();
        backing.create_dir(Path::new("/bin")).unwrap();

        let mut builder = WasiEnvBuilder::new("tool")
            .args(["one", "two"])
            .engine(Engine::default())
            .fs(Arc::new(backing) as Arc<dyn FileSystem + Send + Sync>);
        builder.preopen_vfs_dirs(["/".to_string()]).unwrap();
        let env = builder.build().unwrap();

        let mut script = env
            .state
            .fs
            .root_fs
            .new_open_options()
            .create(true)
            .write(true)
            .open(Path::new("/bin/tool"))
            .unwrap();
        script
            .write_all(b"#!/bin/definitely-not-here\n")
            .await
            .unwrap();

        let before = env.state.args.lock().unwrap().clone();
        let result = env
            .bin_factory
            .clone()
            .spawn("/bin/tool".to_string(), None, env.clone())
            .await;

        assert!(result.is_err(), "the interpreter does not exist");
        assert_eq!(*env.state.args.lock().unwrap(), before);
    }

    #[tokio::test]
    async fn a_shebang_cycle_reports_a_loop() {
        // Linux answers ELOOP for a cycle and for a chain too deep to walk,
        // rather than the EINVAL a bad ABI would get.
        let backing = virtual_fs::mem_fs::FileSystem::default();
        backing.create_dir(Path::new("/bin")).unwrap();

        let mut builder = WasiEnvBuilder::new("tool")
            .engine(Engine::default())
            .fs(Arc::new(backing) as Arc<dyn FileSystem + Send + Sync>);
        builder.preopen_vfs_dirs(["/".to_string()]).unwrap();
        let env = builder.build().unwrap();

        for (name, target) in [("a", "/bin/b"), ("b", "/bin/a")] {
            let mut file = env
                .state
                .fs
                .root_fs
                .new_open_options()
                .create(true)
                .write(true)
                .open(Path::new(&format!("/bin/{name}")))
                .unwrap();
            file.write_all(format!("#!{target}\n").as_bytes())
                .await
                .unwrap();
        }

        let result = env
            .bin_factory
            .clone()
            .spawn("/bin/a".to_string(), None, env.clone())
            .await;

        assert!(matches!(result, Err(SpawnError::ShebangLoop)));
        assert_eq!(
            crate::syscalls::conv_spawn_err_to_errno(&SpawnError::ShebangLoop),
            Errno::Loop
        );
    }

    #[tokio::test]
    async fn a_symlink_outside_every_preopen_is_not_followed() {
        // Documents today's boundary rather than endorsing it: the fallback
        // opens the root filesystem, which stops at the link itself. Widen this
        // test if that ever changes.
        let backing = virtual_fs::mem_fs::FileSystem::default();
        backing.create_dir(Path::new("/app")).unwrap();
        backing.create_dir(Path::new("/bin")).unwrap();
        backing.create_dir(Path::new("/pkg")).unwrap();

        let mut builder = WasiEnvBuilder::new("test")
            .engine(Engine::default())
            .fs(Arc::new(backing) as Arc<dyn FileSystem + Send + Sync>);
        builder.preopen_vfs_dirs(["/app".to_string()]).unwrap();
        let env = builder.build().unwrap();
        let fs = &env.state.fs.root_fs;

        let mut target = fs
            .new_open_options()
            .create(true)
            .write(true)
            .open(Path::new("/pkg/tool"))
            .unwrap();
        target.write_all(b"#!/bin/sh\necho hello\n").await.unwrap();
        fs.create_symlink(Path::new("../pkg/tool"), Path::new("/bin/tool"))
            .unwrap();

        assert!(
            load_executable_from_wasi_fs(&env, Path::new("/bin/tool"), env.runtime(), None)
                .await
                .is_err()
        );

        // The file the link points at is reachable directly, so only the
        // symlink hop is what fails.
        let (executable, _) =
            load_executable_from_wasi_fs(&env, Path::new("/pkg/tool"), env.runtime(), None)
                .await
                .unwrap();
        assert!(matches!(executable, Executable::Script(_)));
    }

    const SECOND: i128 = 1_000_000_000;

    fn identity(inode: u64, modified_ns: i128) -> HostFileIdentity {
        HostFileIdentity {
            device: 1,
            inode,
            len: 10,
            modified_ns,
            changed_ns: modified_ns,
        }
    }

    #[test]
    fn a_file_that_was_spawned_before_is_known() {
        let file = identity(7, 0);
        let hash = ModuleHash::new(b"module");
        let mut known = KnownExecutables::default();

        assert_eq!(known.lookup(&file), None);
        known.remember(file, hash, 10 * SECOND);
        assert_eq!(known.lookup(&file), Some(hash));
        assert_eq!(known.lookup(&identity(8, 0)), None, "another file");
    }

    #[test]
    fn a_file_with_another_identity_is_not_known() {
        let file = identity(7, 0);
        let mut known = KnownExecutables::default();
        known.remember(file, ModuleHash::new(b"module"), 10 * SECOND);

        for changed in [
            HostFileIdentity { len: 11, ..file },
            HostFileIdentity {
                modified_ns: 1,
                ..file
            },
            HostFileIdentity {
                changed_ns: 1,
                ..file
            },
            HostFileIdentity { device: 2, ..file },
        ] {
            assert_eq!(known.lookup(&changed), None, "{changed:?}");
        }
    }

    #[test]
    fn a_file_that_changed_two_seconds_ago_or_less_is_not_remembered() {
        let hash = ModuleHash::new(b"module");
        let modified = identity(7, 0);
        let changed = HostFileIdentity {
            changed_ns: 9 * SECOND,
            ..modified
        };
        let future = identity(7, 20 * SECOND);

        for (file, now_ns, remembered) in [
            (modified, SECOND, false),
            (modified, 2 * SECOND, false),
            (modified, 2 * SECOND + 1, true),
            (modified, 3 * SECOND, true),
            (changed, 10 * SECOND, false),
            (changed, 12 * SECOND, true),
            (future, 10 * SECOND, false),
        ] {
            let mut known = KnownExecutables::default();
            known.remember(file, hash, now_ns);
            assert_eq!(
                known.lookup(&file).is_some(),
                remembered,
                "{file:?} at {now_ns}"
            );
        }
    }

    #[test]
    fn a_forgotten_file_is_not_known() {
        let file = identity(7, 0);
        let mut known = KnownExecutables::default();
        known.remember(file, ModuleHash::new(b"module"), 10 * SECOND);

        known.forget(&file);

        assert_eq!(known.lookup(&file), None);
    }

    #[test]
    fn the_files_that_are_remembered_are_bounded() {
        let hash = ModuleHash::new(b"module");
        let mut known = KnownExecutables::default();

        for inode in 0..2 * KnownExecutables::MAX_FILES as u64 {
            known.remember(identity(inode, 0), hash, 10 * SECOND);
            assert!(known.by_file.len() <= KnownExecutables::MAX_FILES);
        }
        assert!(
            known
                .lookup(&identity(2 * KnownExecutables::MAX_FILES as u64 - 1, 0))
                .is_some()
        );
    }

    #[cfg(all(unix, feature = "host-fs"))]
    mod host {
        use std::{
            path::Path,
            sync::{Arc, RwLock},
            time::Duration,
        };

        use tempfile::TempDir;
        use virtual_fs::{FileSystem, HostFileIdentity};
        use wasmer::{Engine, Module};
        use wasmer_types::ModuleHash;

        use super::SECOND;
        use crate::{
            WasiEnv, WasiEnvBuilder,
            bin_factory::{
                Executable, KnownExecutables, load_executable_from_wasi_fs, unix_now_ns,
            },
        };

        /// A WebAssembly module without contents, and the same length with another byte.
        const EMPTY_MODULE: &[u8] = b"\0asm\x01\0\0\0\0\x03\x01a\x01";
        const OTHER_MODULE: &[u8] = b"\0asm\x01\0\0\0\0\x03\x01a\x02";

        fn env_on(dir: &Path) -> WasiEnv {
            let host = virtual_fs::host_fs::FileSystem::new(tokio::runtime::Handle::current(), dir)
                .unwrap();
            let mut builder = WasiEnvBuilder::new("test")
                .engine(Engine::default())
                .fs(Arc::new(host) as Arc<dyn FileSystem + Send + Sync>);
            builder.preopen_vfs_dirs(["/".to_string()]).unwrap();
            builder.build().unwrap()
        }

        fn identity_of(env: &WasiEnv, path: &str) -> HostFileIdentity {
            env.fs_root()
                .new_open_options()
                .read(true)
                .open(Path::new(path))
                .unwrap()
                .host_identity()
                .expect("a host file has an identity")
        }

        fn tick() {
            std::thread::sleep(Duration::from_millis(50));
        }

        #[tokio::test]
        async fn a_file_that_was_spawned_before_comes_from_the_module_cache() {
            let temp = TempDir::new().unwrap();
            std::fs::write(temp.path().join("tool.wasm"), EMPTY_MODULE).unwrap();
            let env = env_on(temp.path());
            let engine = env.runtime().engine();
            let module = Module::new(&engine, EMPTY_MODULE).unwrap();
            let hash = ModuleHash::new(EMPTY_MODULE);
            env.runtime()
                .module_cache()
                .save(hash, &engine, &module)
                .await
                .unwrap();
            let file = identity_of(&env, "/tool.wasm");
            let known = RwLock::new(KnownExecutables::default());
            let path = Path::new("/tool.wasm");

            let (executable, _) =
                load_executable_from_wasi_fs(&env, path, env.runtime(), Some(&known))
                    .await
                    .unwrap();
            assert!(matches!(executable, Executable::Wasm(_)), "not seen yet");

            known
                .write()
                .unwrap()
                .remember(file, hash, file.changed_ns + 10 * SECOND);
            let (executable, found) =
                load_executable_from_wasi_fs(&env, path, env.runtime(), Some(&known))
                    .await
                    .unwrap();
            assert!(matches!(executable, Executable::Module(_)), "seen before");
            assert_eq!(found.map(|sample| sample.identity), Some(file));

            // In place, with the same length: the times are another.
            tick();
            std::fs::write(temp.path().join("tool.wasm"), OTHER_MODULE).unwrap();
            let (executable, _) =
                load_executable_from_wasi_fs(&env, path, env.runtime(), Some(&known))
                    .await
                    .unwrap();
            assert!(
                matches!(executable, Executable::Wasm(_)),
                "written in place"
            );

            // Renamed over.
            known
                .write()
                .unwrap()
                .remember(identity_of(&env, "/tool.wasm"), hash, i128::MAX);
            std::fs::write(temp.path().join("new.wasm"), EMPTY_MODULE).unwrap();
            std::fs::rename(temp.path().join("new.wasm"), temp.path().join("tool.wasm")).unwrap();
            let (executable, _) =
                load_executable_from_wasi_fs(&env, path, env.runtime(), Some(&known))
                    .await
                    .unwrap();
            assert!(matches!(executable, Executable::Wasm(_)), "renamed over");

            // Removed and created again.
            known
                .write()
                .unwrap()
                .remember(identity_of(&env, "/tool.wasm"), hash, i128::MAX);
            tick();
            std::fs::remove_file(temp.path().join("tool.wasm")).unwrap();
            std::fs::write(temp.path().join("tool.wasm"), EMPTY_MODULE).unwrap();
            let (executable, _) =
                load_executable_from_wasi_fs(&env, path, env.runtime(), Some(&known))
                    .await
                    .unwrap();
            assert!(matches!(executable, Executable::Wasm(_)), "created again");
        }

        #[tokio::test]
        async fn a_known_file_that_the_module_cache_lost_is_read_again() {
            let temp = TempDir::new().unwrap();
            std::fs::write(temp.path().join("tool.wasm"), EMPTY_MODULE).unwrap();
            let env = env_on(temp.path());
            let file = identity_of(&env, "/tool.wasm");
            let known = RwLock::new(KnownExecutables::default());
            known.write().unwrap().remember(
                file,
                ModuleHash::new(EMPTY_MODULE),
                file.changed_ns + 10 * SECOND,
            );

            let (executable, found) = load_executable_from_wasi_fs(
                &env,
                Path::new("/tool.wasm"),
                env.runtime(),
                Some(&known),
            )
            .await
            .unwrap();

            assert!(matches!(executable, Executable::Wasm(_)));
            assert_eq!(found.map(|sample| sample.identity), Some(file));
            assert_eq!(known.read().unwrap().lookup(&file), None, "forgotten");
        }

        #[tokio::test]
        async fn a_spawn_remembers_a_file_that_has_not_changed_for_two_seconds() {
            let temp = TempDir::new().unwrap();
            std::fs::write(temp.path().join("tool.wasm"), EMPTY_MODULE).unwrap();
            let env = env_on(temp.path());
            let known = &env.bin_factory.known_executables;

            // The module has no start function, so the spawn itself may fail.
            let _ = env
                .bin_factory
                .clone()
                .spawn("/tool.wasm".into(), None, env.clone())
                .await;
            assert!(
                known.read().unwrap().by_file.is_empty(),
                "written a moment ago"
            );

            tokio::time::sleep(Duration::from_millis(2100)).await;
            let _ = env
                .bin_factory
                .clone()
                .spawn("/tool.wasm".into(), None, env.clone())
                .await;
            // A file system that does not write pages back on request keeps no sample.
            let settles = env
                .fs_root()
                .new_open_options()
                .read(true)
                .open(Path::new("/tool.wasm"))
                .unwrap()
                .settle_host_file();
            assert_eq!(
                known.read().unwrap().by_file.len(),
                usize::from(settles),
                "unchanged for 2.1 s"
            );
        }

        #[tokio::test]
        async fn the_time_of_a_sample_is_from_before_the_file_is_read() {
            let temp = TempDir::new().unwrap();
            std::fs::write(temp.path().join("tool.wasm"), EMPTY_MODULE).unwrap();
            let env = env_on(temp.path());
            let known = RwLock::new(KnownExecutables::default());
            let before = unix_now_ns();

            let (_, sample) = load_executable_from_wasi_fs(
                &env,
                Path::new("/tool.wasm"),
                env.runtime(),
                Some(&known),
            )
            .await
            .unwrap();
            let sample = sample.expect("a host file has a sample");
            let after = unix_now_ns();
            assert!((before..=after).contains(&sample.taken_ns));
            assert_eq!(sample.identity, identity_of(&env, "/tool.wasm"));

            // The file was written a moment before the sample. Say the read and the hash took
            // two seconds. The time of the sample decides, not the time of the call.
            tokio::time::sleep(Duration::from_millis(2100)).await;
            let hash = ModuleHash::new(EMPTY_MODULE);
            let mut late = KnownExecutables::default();
            late.remember(sample.identity, hash, unix_now_ns());
            assert!(
                late.lookup(&sample.identity).is_some(),
                "the time of the call is later than the settling time"
            );
            let mut known = KnownExecutables::default();
            known.remember(sample.identity, hash, sample.taken_ns);
            assert_eq!(
                known.lookup(&sample.identity),
                None,
                "the file had changed less than two seconds before the sample"
            );
        }

        #[tokio::test]
        async fn a_path_that_is_not_a_regular_file_is_not_remembered() {
            let temp = TempDir::new().unwrap();
            std::fs::create_dir(temp.path().join("dir")).unwrap();
            let env = env_on(temp.path());

            let spawned = env
                .bin_factory
                .clone()
                .spawn("/dir".into(), None, env.clone())
                .await;

            assert!(spawned.is_err());
            assert!(
                env.bin_factory
                    .known_executables
                    .read()
                    .unwrap()
                    .by_file
                    .is_empty()
            );
        }
    }
}
