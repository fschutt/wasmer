use wasmer_wasix_types::wasi::Credentials;

use super::*;
use crate::syscalls::*;

/// An id argument of `proc_credentials_set` that keeps the current id.
pub const ID_UNCHANGED: u32 = u32::MAX;

/// ### `proc_credentials_set()`
/// Changes the real, effective and saved user and group ids of the process,
/// as `setresgid` followed by `setresuid` do on Linux. `0xFFFFFFFF` keeps an
/// id. A process whose effective uid is 0 may set any id; any other may only
/// set each id to one of its current real, effective or saved ids. Both
/// checks use the ids from before the call, so root drops to a user in one
/// call, and nothing changes when a check fails (`EPERM`).
///
/// The ids are the process's own: children made after the call inherit
/// them, and files the process creates afterwards belong to the new
/// effective ids.
#[instrument(
    level = "trace",
    skip_all,
    fields(ruid, euid, suid, rgid, egid, sgid),
    ret
)]
pub fn proc_credentials_set(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    ruid: u32,
    euid: u32,
    suid: u32,
    rgid: u32,
    egid: u32,
    sgid: u32,
) -> Result<Errno, WasiError> {
    WasiEnv::do_pending_operations(&mut ctx)?;

    let state = ctx.data().state();
    let mut creds = state.credentials.lock().unwrap();
    match credentials_after_set(*creds, [ruid, euid, suid], [rgid, egid, sgid]) {
        Ok(new) => {
            *creds = new;
            Ok(Errno::Success)
        }
        Err(err) => Ok(err),
    }
}

/// The credentials after `setresgid(gids)` and `setresuid(uids)` from
/// `cur`, or `EPERM`.
pub(crate) fn credentials_after_set(
    cur: Credentials,
    uids: [u32; 3],
    gids: [u32; 3],
) -> Result<Credentials, Errno> {
    let privileged = cur.euid == 0;
    let allowed =
        |id: u32, current: [u32; 3]| id == ID_UNCHANGED || privileged || current.contains(&id);
    let cur_uids = [cur.uid, cur.euid, cur.suid];
    let cur_gids = [cur.gid, cur.egid, cur.sgid];
    if !gids.iter().all(|&id| allowed(id, cur_gids))
        || !uids.iter().all(|&id| allowed(id, cur_uids))
    {
        return Err(Errno::Perm);
    }
    let pick = |id: u32, old: u32| if id == ID_UNCHANGED { old } else { id };
    Ok(Credentials {
        uid: pick(uids[0], cur.uid),
        euid: pick(uids[1], cur.euid),
        suid: pick(uids[2], cur.suid),
        gid: pick(gids[0], cur.gid),
        egid: pick(gids[1], cur.egid),
        sgid: pick(gids[2], cur.sgid),
    })
}

#[cfg(test)]
mod tests {
    use super::{ID_UNCHANGED as KEEP, credentials_after_set};
    use crate::state::credentials_for;
    use wasmer_wasix_types::wasi::Errno;

    #[test]
    fn root_drops_to_a_user_in_one_call_and_cannot_come_back() {
        let root = credentials_for(0, 0);
        let user = credentials_after_set(root, [1234; 3], [4321; 3]).unwrap();
        assert_eq!(user, credentials_for(1234, 4321));
        assert_eq!(
            credentials_after_set(user, [0, KEEP, KEEP], [KEEP; 3]),
            Err(Errno::Perm)
        );
        assert_eq!(
            credentials_after_set(user, [KEEP; 3], [0, KEEP, KEEP]),
            Err(Errno::Perm)
        );
    }

    #[test]
    fn a_user_moves_between_its_own_ids_only() {
        // seteuid(1000) after a root drop that kept the saved id 0.
        let mut creds = credentials_for(1000, 1000);
        creds.suid = 0;
        let back = credentials_after_set(creds, [KEEP, 0, KEEP], [KEEP; 3]).unwrap();
        assert_eq!((back.uid, back.euid, back.suid), (1000, 0, 0));

        let user = credentials_for(1000, 1000);
        assert_eq!(credentials_after_set(user, [KEEP; 3], [KEEP; 3]), Ok(user));
        assert_eq!(credentials_after_set(user, [1000; 3], [1000; 3]), Ok(user));
        // One refused id leaves every id as it was.
        assert_eq!(
            credentials_after_set(user, [1000, 1000, 7], [KEEP; 3]),
            Err(Errno::Perm)
        );
    }
}
