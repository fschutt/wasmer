use virtual_mio::block_on;
use wasmer_wasix_types::wasi::ProcSpawnFdOpName;

use super::*;
use crate::{VIRTUAL_ROOT_FD, WasiFs, syscalls::*};

/// Spawns a new sub-process (posix-spawn style) with proper `WasmPtr<WasmPtr<u8>>` string lists.
///
/// Successor to `proc_spawn2`. `args` and `envs` are pointer arrays of null-terminated
/// strings with `args_len` / `envs_len` as element counts. A null `envs` pointer inherits
/// the current environment, and so does an empty list.
#[instrument(
    level = "trace",
    skip_all,
    fields(name = field::Empty, full_path = field::Empty, pid = field::Empty, tid = field::Empty, %args_len),
    ret)]
pub fn proc_spawn3<M: MemorySize>(
    ctx: FunctionEnvMut<'_, WasiEnv>,
    name: WasmPtr<u8, M>,
    name_len: M::Offset,
    args: WasmPtr<WasmPtr<u8, M>, M>,
    args_len: M::Offset,
    envs: WasmPtr<WasmPtr<u8, M>, M>,
    envs_len: M::Offset,
    fd_ops: WasmPtr<ProcSpawnFdOp<M>, M>,
    fd_ops_len: M::Offset,
    signal_actions: WasmPtr<SignalDisposition, M>,
    signal_actions_len: M::Offset,
    search_path: Bool,
    path: WasmPtr<u8, M>,
    path_len: M::Offset,
    ret: WasmPtr<Pid, M>,
) -> Result<Errno, WasiError> {
    proc_spawn_syscall(
        ctx,
        name,
        name_len,
        args,
        args_len,
        envs,
        envs_len,
        fd_ops,
        fd_ops_len,
        signal_actions,
        signal_actions_len,
        search_path,
        path,
        path_len,
        SpawnCall::Spawn3,
        ret,
    )
}

/// Which call it is, with what only that call can say.
pub(crate) enum SpawnCall {
    /// `proc_spawn3`: an empty list of variables means the ones of the caller.
    Spawn3,
    /// `proc_spawn4`: an empty list is an empty environment.
    Spawn4(Option<wasmer_wasix_types::wasi::ProcSpawnAttrs>),
}

/// `proc_spawn3` and `proc_spawn4`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn proc_spawn_syscall<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    name: WasmPtr<u8, M>,
    name_len: M::Offset,
    args: WasmPtr<WasmPtr<u8, M>, M>,
    args_len: M::Offset,
    envs: WasmPtr<WasmPtr<u8, M>, M>,
    envs_len: M::Offset,
    fd_ops: WasmPtr<ProcSpawnFdOp<M>, M>,
    fd_ops_len: M::Offset,
    signal_actions: WasmPtr<SignalDisposition, M>,
    signal_actions_len: M::Offset,
    search_path: Bool,
    path: WasmPtr<u8, M>,
    path_len: M::Offset,
    call: SpawnCall,
    ret: WasmPtr<Pid, M>,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;

    let memory = unsafe { ctx.data().memory_view(&ctx) };
    let mut name = unsafe { get_input_str_ok!(&memory, name, name_len) };
    Span::current().record("name", name.as_str());
    // argv and the environment are passed on as raw bytes: bytes that are not
    // valid UTF-8 are not an error, as on a native posix_spawn.
    let args = wasi_try_ok!(read_bytes_array(&memory, args, args_len));

    let envs = if !envs.is_null() {
        Some(wasi_try_ok!(read_bytes_array(&memory, envs, envs_len)))
    } else {
        None
    };
    let (envs, attrs) = match call {
        SpawnCall::Spawn3 => (empty_is_inherited(envs), None),
        SpawnCall::Spawn4(attrs) => (envs, attrs),
    };

    let signals = if !signal_actions.is_null() {
        let signal_actions = wasi_try_mem_ok!(signal_actions.slice(&memory, signal_actions_len));
        let mut vec = Vec::with_capacity(signal_actions.len() as usize);
        for s in wasi_try_mem_ok!(signal_actions.access()).iter() {
            vec.push(*s);
        }
        Some(vec)
    } else {
        None
    };

    let fd_ops = if !fd_ops.is_null() {
        let fd_ops = wasi_try_mem_ok!(fd_ops.slice(&memory, fd_ops_len));
        let mut vec = Vec::with_capacity(fd_ops.len() as usize);
        for s in wasi_try_mem_ok!(fd_ops.access()).iter() {
            vec.push(*s);
        }
        vec
    } else {
        vec![]
    };

    let path = if path.is_null() {
        None
    } else {
        Some(unsafe { get_input_str_ok!(&memory, path, path_len) })
    };

    proc_spawn3_impl(
        ctx,
        &mut name,
        args,
        envs,
        fd_ops,
        signals,
        search_path,
        path.as_deref(),
        attrs,
        ret,
    )
}

pub(crate) fn proc_spawn3_impl<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    name: &mut String,
    args: Vec<Vec<u8>>,
    envs: Option<Vec<Vec<u8>>>,
    fd_ops: Vec<ProcSpawnFdOp<M>>,
    signals: Option<Vec<SignalDisposition>>,
    search_path: Bool,
    path: Option<&str>,
    attrs: Option<wasmer_wasix_types::wasi::ProcSpawnAttrs>,
    ret: WasmPtr<Pid, M>,
) -> Result<Errno, WasiError> {
    if let Some(attrs) = &attrs {
        wasi_try_ok!(check_spawn_attrs(ctx.data(), attrs));
    }
    let memory = unsafe { ctx.data().memory_view(&ctx) };

    // A script is handed to its interpreter under the path the caller spelled.
    // A PATH search is the exception: there the resolved path is what Unix
    // passes on, so leave this unset and let the lookup supply it.
    let searches_path = search_path == Bool::True && !name.contains('/');
    let invoked_as = (!searches_path).then(|| name.clone());

    // Convert relative paths into absolute paths
    if search_path == Bool::True && !name.contains('/') {
        let path = if let Some(path) = path {
            path.split(':').collect::<Vec<_>>()
        } else {
            vec!["/usr/local/bin", "/bin", "/usr/bin"]
        };
        let (_, state, inodes) =
            unsafe { ctx.data().get_memory_and_wasi_state_and_inodes(&ctx, 0) };
        match find_executable_in_path(&state.fs, inodes, path.iter().map(AsRef::as_ref), name) {
            FindExecutableResult::Found(p) => *name = p,
            FindExecutableResult::AccessError => return Ok(Errno::Access),
            // Nothing by that name on PATH is ENOENT. ENOEXEC means the file
            // was found but is not an executable format, which is what the
            // spawn failure below reports. proc_exec4 already gets this right.
            FindExecutableResult::NotFound => return Ok(Errno::Noent),
        }
    } else if name.starts_with("./") {
        *name = ctx.data().state.fs.relative_path_to_absolute(name.clone());
    }

    // A caller that turned the PATH search off named a file, so resolve it
    // against the current directory. Left relative, a name without a slash
    // reaches the binary factory looking exactly like something to search the
    // PATH for, and `script` would run `/bin/script`.
    if search_path == Bool::False && !name.starts_with('/') {
        *name = ctx.data().state.fs.relative_path_to_absolute(name.clone());
    }

    Span::current().record("full_path", name.as_str());

    // Fork the environment which will copy all the open file handlers
    // and associate a new context but otherwise shares things like the
    // file system interface. The handle to the forked process is stored
    // in the parent process context
    let (child_env, child_handle) = match ctx.data().fork() {
        Ok(p) => p,
        Err(err) => {
            debug!("could not fork process: {err}");
            // TODO: evaluate the appropriate error code, document it in the spec.
            return Ok(Errno::Perm);
        }
    };

    {
        let mut inner = ctx.data().process.lock();
        inner.children.push(child_env.process.clone());
    }

    let pid = child_env.pid();
    Span::current()
        .record("pid", pid.raw())
        .record("tid", child_env.tid().raw());

    if let Some(attrs) = &attrs {
        apply_spawn_attrs(&child_env, attrs);
    }
    let started = ret
        .write(&memory, pid.raw())
        .map_err(mem_error_to_wasi)
        .and_then(|()| {
            start_child(
                &ctx,
                child_env,
                name.clone(),
                invoked_as,
                args,
                envs,
                signals,
                &fd_ops,
            )
        });

    match started {
        Ok(()) => {
            ctx.data_mut().owned_handles.push(child_handle);
            trace!(child_pid = %pid, "spawned sub-process");
            Ok(Errno::Success)
        }
        Err(errno) => {
            // A child that never ran is none: a wait must not find it.
            let mut inner = ctx.data().process.lock();
            inner.children.retain(|child| child.pid() != pid);
            debug!(child_pid = %pid, "could not start the process (err={errno})");
            Ok(errno)
        }
    }
}

/// Gives the child its arguments, environment, signals and descriptors, and starts it.
#[allow(clippy::too_many_arguments)]
fn start_child<M: MemorySize>(
    ctx: &FunctionEnvMut<'_, WasiEnv>,
    mut child_env: WasiEnv,
    name: String,
    invoked_as: Option<String>,
    args: Vec<Vec<u8>>,
    envs: Option<Vec<Vec<u8>>>,
    signals: Option<Vec<SignalDisposition>>,
    fd_ops: &[ProcSpawnFdOp<M>],
) -> Result<(), Errno> {
    let memory = unsafe { ctx.data().memory_view(ctx) };
    let child_finished = child_env.process.finished.clone();
    let tasks = child_env.tasks().clone();

    _prepare_wasi(&mut child_env, Some(args), envs, signals);
    for fd_op in fd_ops {
        apply_fd_op(&mut child_env, &memory, fd_op)?;
    }

    // Create the process and drop the context
    let bin_factory = Box::new(child_env.bin_factory.clone());
    let mut builder = Some(child_env);
    match bin_factory.try_built_in(name.clone(), Some(ctx), &mut builder) {
        Ok(task) => {
            propagate_virtual_task_completion(&tasks, task, child_finished).map_err(Errno::from)
        }
        Err(err) => {
            if !err.is_not_found() {
                error!("builtin failed - {}", err);
            }

            let env = builder.take().unwrap();

            // Spawn a new process with this current execution environment
            block_on(bin_factory.spawn(name, invoked_as, env))
                .map(|_| ())
                .map_err(|err| conv_spawn_err_to_errno(&err))
        }
    }
}

pub(crate) fn apply_fd_op<M: MemorySize>(
    env: &mut WasiEnv,
    memory: &MemoryView,
    op: &ProcSpawnFdOp<M>,
) -> Result<(), Errno> {
    match op.cmd {
        ProcSpawnFdOpName::Close => {
            // the folders of the program stay (`close_fd_locked`)
            env.state.fs.close_fd(op.fd)
        }
        ProcSpawnFdOpName::Dup2 => {
            let flush_target = env.state.fs.dup2_for_spawn(op.src_fd, op.fd)?;
            if let Some(file) = flush_target {
                block_on(WasiFs::flush_file_best_effort(file));
            }
            Ok(())
        }
        ProcSpawnFdOpName::Open => {
            let mut name = unsafe {
                WasmPtr::<u8, M>::new(op.name)
                    .read_utf8_string(memory, op.name_len)
                    .map_err(mem_error_to_wasi)?
            };
            name = env.state.fs.relative_path_to_absolute(name.to_owned());
            // The child may already use this descriptor, for example as stdin.
            // Close it so the file can be opened in its place.
            let _ = env.state.fs.close_fd(op.fd);
            // A parent that names no rights (cargo 0.99 for /dev/null) means a file
            // to read: a descriptor without any right would be of no use.
            let rights = if op.fs_rights_base.is_empty() {
                Rights::FD_READ
            } else {
                op.fs_rights_base
            };
            match path_open_internal(
                env,
                VIRTUAL_ROOT_FD,
                op.dirflags,
                &name,
                op.oflags,
                rights,
                op.fs_rights_inheriting,
                op.fdflags,
                op.fdflagsext,
                Some(op.fd),
            ) {
                Err(e) => {
                    tracing::warn!("Failed to open file for posix_spawn: {:?}", e);
                    Err(Errno::Io)
                }
                Ok(Err(e)) => Err(e),
                Ok(Ok(_)) => Ok(()),
            }
        }
        ProcSpawnFdOpName::Chdir => {
            let mut path = unsafe {
                WasmPtr::<u8, M>::new(op.name)
                    .read_utf8_string(memory, op.name_len)
                    .map_err(mem_error_to_wasi)?
            };
            path = env.state.fs.relative_path_to_absolute(path.to_owned());
            chdir_internal(env, &path)
        }
        ProcSpawnFdOpName::Fchdir => fd_chdir_internal(env, op.fd).map(|_| ()),
        _ => Err(Errno::Inval),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WasiEnvBuilder;
    use wasmer::{Memory, Memory32, Memory64, MemoryType, Store};

    fn dup2_op<M: MemorySize>(source: WasiFd, target: WasiFd) -> ProcSpawnFdOp<M> {
        ProcSpawnFdOp {
            cmd: ProcSpawnFdOpName::Dup2,
            fd: target,
            src_fd: source,
            name: Default::default(),
            name_len: Default::default(),
            dirflags: 0,
            oflags: Oflags::empty(),
            fs_rights_base: Rights::empty(),
            fs_rights_inheriting: Rights::empty(),
            fdflags: Fdflags::empty(),
            fdflagsext: Fdflagsext::empty(),
        }
    }

    /// cargo 0.99 opens /dev/null as the input of rustc and names no rights.
    #[tokio::test]
    async fn a_file_opened_without_rights_can_be_read() {
        let mut store = Store::default();
        let memory = Memory::new(&mut store, MemoryType::new(1, None, false)).unwrap();
        let view = memory.view(&store);
        let mut env = WasiEnvBuilder::new("test")
            .engine(wasmer::Engine::default())
            .preopen_dir("/")
            .unwrap()
            .build()
            .unwrap();
        let name = b"/dev/null";
        view.write(0, name).unwrap();
        let op = ProcSpawnFdOp::<Memory32> {
            cmd: ProcSpawnFdOpName::Open,
            name: 0,
            name_len: name.len() as u32,
            ..dup2_op(0, 0)
        };
        assert_eq!(apply_fd_op(&mut env, &view, &op), Ok(()));
        let rights = env.state.fs.get_fd(0).unwrap().inner.rights;
        assert!(rights.contains(Rights::FD_READ) && !rights.contains(Rights::FD_WRITE));
    }

    #[tokio::test]
    async fn spawn_dup2_identity_clears_cloexec() {
        check_spawn_dup2_identity::<Memory32>();
        check_spawn_dup2_identity::<Memory64>();
    }

    fn check_spawn_dup2_identity<M: MemorySize>() {
        let mut store = Store::default();
        let memory = Memory::new(&mut store, MemoryType::new(1, None, false)).unwrap();
        let view = memory.view(&store);
        let mut env = WasiEnvBuilder::new("test")
            .engine(store.engine().clone())
            .build()
            .unwrap();
        env.state
            .fs
            .fd_map
            .write()
            .unwrap()
            .get_mut(0)
            .unwrap()
            .fd_flags = Fdflagsext::CLOEXEC;

        assert_eq!(
            apply_fd_op(&mut env, &view, &dup2_op::<M>(99, 99)),
            Err(Errno::Badf)
        );
        apply_fd_op(&mut env, &view, &dup2_op::<M>(0, 0)).unwrap();

        assert!(
            !env.state
                .fs
                .get_fd(0)
                .unwrap()
                .inner
                .fd_flags
                .contains(Fdflagsext::CLOEXEC)
        );
    }
}
