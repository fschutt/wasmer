//! AF_UNIX sockets on names: a guest path, or an abstract name that starts
//! with a NUL byte. `__wasi_addr_port_t` holds only 16 bytes of a name, so
//! these calls carry it as a byte string of up to 107 bytes (`sun_path`).
//!
//! The listeners live in the engine's control plane, so every process of one
//! engine reaches them. A path name also gets a node in the guest file system
//! when it is bound (`EADDRINUSE` while the path exists; `unlink` removes it).

use std::path::Path;

use super::*;
use crate::{net::socket::UnixName, syscalls::*};
use virtual_net::unix::UNIX_PATH_MAX;

/// Reads a socket name. The registry knows a path by the absolute guest path;
/// abstract names stay as they are.
fn read_unix_name<M: MemorySize>(
    env: &WasiEnv,
    memory: &MemoryView,
    name: WasmPtr<u8, M>,
    name_len: M::Offset,
) -> Result<UnixName, Errno> {
    let len = from_offset::<M>(name_len)?;
    if len == 0 {
        return Err(Errno::Inval);
    }
    if len > UNIX_PATH_MAX {
        return Err(Errno::Nametoolong);
    }
    let bytes = name
        .slice(memory, name_len)
        .and_then(|s| s.read_to_vec())
        .map_err(mem_error_to_wasi)?;
    if bytes[0] == 0 {
        return Ok(UnixName {
            key: bytes.clone(),
            shown: bytes,
        });
    }
    // A path ends at its first NUL, as sun_path does.
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    let path = std::str::from_utf8(&bytes[..end]).map_err(|_| Errno::Inval)?;
    let abs = env.state().fs.relative_path_to_absolute(path.to_string());
    // Normalise ".", ".." and repeated slashes, so two spellings of one path meet.
    let mut parts: Vec<&str> = Vec::new();
    for part in abs.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    Ok(UnixName {
        key: format!("/{}", parts.join("/")).into_bytes(),
        shown: bytes[..end].to_vec(),
    })
}

fn is_abstract(name: &[u8]) -> bool {
    name.first() == Some(&0)
}

/// ### `sock_bind_path()`
/// Binds an AF_UNIX socket to a name (`bind(2)` with a `sockaddr_un`).
///
/// Inputs:
/// - `Fd sock`: an unbound AF_UNIX socket
/// - `const u8 *name`, `name_len`: a path, or an abstract name starting with NUL
///
/// Errors: `EADDRINUSE` if the path exists, `ENOENT`/`ENOTDIR` for a missing
/// parent, `EROFS`/`EACCES` where no node can be made, `ENAMETOOLONG` above 107
/// bytes, `EINVAL` if the socket is already bound.
#[instrument(level = "trace", skip_all, fields(%sock), ret)]
pub fn sock_bind_path<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    sock: WasiFd,
    name: WasmPtr<u8, M>,
    name_len: M::Offset,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;
    let env = ctx.data();
    let memory = unsafe { env.memory_view(&ctx) };
    let name = wasi_try_ok!(read_unix_name(env, &memory, name, name_len));

    // The socket must be an unbound AF_UNIX socket before anything is created.
    let names = wasi_try_ok!(__sock_actor(&mut ctx, sock, Rights::SOCK_BIND, |s, _| {
        s.unix_names().ok_or(Errno::Afnosupport)
    }));
    if names.local.is_some() {
        return Ok(Errno::Inval);
    }

    let mut claim = None;
    if is_abstract(&name.key) {
        let registry = ctx.data().control_plane.unix_sockets();
        claim = Some(wasi_try_ok!(
            registry
                .claim(&name.key)
                .map_err(crate::net::net_error_into_wasi_err)
        ));
    } else {
        let path = String::from_utf8_lossy(&name.key).into_owned();
        let env = ctx.data();
        let created = env
            .state()
            .fs
            .root_fs
            .new_open_options()
            .write(true)
            .create_new(true)
            .open(Path::new(&path));
        if let Err(err) = created {
            return Ok(match err {
                FsError::AlreadyExists => Errno::Addrinuse,
                err => crate::fs::fs_error_into_wasi_err(err),
            });
        }
    }

    wasi_try_ok!(__sock_actor(
        &mut ctx,
        sock,
        Rights::SOCK_BIND,
        move |s, _| s.unix_bind(name, claim)
    ));
    Ok(Errno::Success)
}

/// ### `sock_connect_path()`
/// Connects an AF_UNIX stream socket to the listener on a name (`connect(2)`).
///
/// Errors: `ENOENT` if a path name does not exist, `ECONNREFUSED` if nothing
/// listens on the name, `EISCONN` if the socket is already connected.
#[instrument(level = "trace", skip_all, fields(%sock), ret)]
pub fn sock_connect_path<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    sock: WasiFd,
    name: WasmPtr<u8, M>,
    name_len: M::Offset,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;
    let env = ctx.data();
    let memory = unsafe { env.memory_view(&ctx) };
    let name = wasi_try_ok!(read_unix_name(env, &memory, name, name_len));

    if !is_abstract(&name.key) {
        let path = String::from_utf8_lossy(&name.key).into_owned();
        if let Err(err) = env.state().fs.root_fs.metadata(Path::new(&path)) {
            return Ok(crate::fs::fs_error_into_wasi_err(err));
        }
    }

    let registry = env.control_plane.unix_sockets().clone();
    wasi_try_ok!(__sock_upgrade(
        &mut ctx,
        sock,
        Rights::SOCK_CONNECT,
        move |socket, _| async move { socket.unix_connect(&registry, &name.key) }
    ));
    Ok(Errno::Success)
}

fn write_unix_name<M: MemorySize>(
    memory: &MemoryView,
    name: Option<Vec<u8>>,
    buf: WasmPtr<u8, M>,
    buf_len: M::Offset,
    ret_len: WasmPtr<M::Offset, M>,
) -> Result<(), Errno> {
    let name = name.unwrap_or_default();
    if name.len() > from_offset::<M>(buf_len)? {
        return Err(Errno::Overflow);
    }
    let len = to_offset::<M>(name.len())?;
    buf.slice(memory, len)
        .and_then(|s| s.write_slice(&name))
        .map_err(mem_error_to_wasi)?;
    ret_len.write(memory, len).map_err(mem_error_to_wasi)?;
    Ok(())
}

/// ### `sock_addr_local_path()`
/// The name an AF_UNIX socket is bound to (`getsockname(2)`). `*ret_len` is 0
/// for an unnamed socket. `EOVERFLOW` if `buf_len` is too small.
#[instrument(level = "trace", skip_all, fields(%sock), ret)]
pub fn sock_addr_local_path<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    sock: WasiFd,
    buf: WasmPtr<u8, M>,
    buf_len: M::Offset,
    ret_len: WasmPtr<M::Offset, M>,
) -> Errno {
    let names = wasi_try!(__sock_actor(&mut ctx, sock, Rights::empty(), |s, _| {
        s.unix_names().ok_or(Errno::Afnosupport)
    }));
    let memory = unsafe { ctx.data().memory_view(&ctx) };
    let name = names.local.map(|name| name.shown);
    wasi_try!(write_unix_name(&memory, name, buf, buf_len, ret_len));
    Errno::Success
}

/// ### `sock_addr_peer_path()`
/// The name of the peer of a connected AF_UNIX socket (`getpeername(2)`).
/// `*ret_len` is 0 for an unnamed peer; `ENOTCONN` if the socket is not connected.
#[instrument(level = "trace", skip_all, fields(%sock), ret)]
pub fn sock_addr_peer_path<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    sock: WasiFd,
    buf: WasmPtr<u8, M>,
    buf_len: M::Offset,
    ret_len: WasmPtr<M::Offset, M>,
) -> Errno {
    let (names, connected) = wasi_try!(__sock_actor(&mut ctx, sock, Rights::empty(), |s, _| {
        let names = s.unix_names().ok_or(Errno::Afnosupport)?;
        Ok((names, s.is_connected_stream()))
    }));
    if !connected {
        return Errno::Notconn;
    }
    let memory = unsafe { ctx.data().memory_view(&ctx) };
    wasi_try!(write_unix_name(&memory, names.peer, buf, buf_len, ret_len));
    Errno::Success
}
