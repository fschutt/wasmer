//! Process groups and sessions, with Linux's rules: `setsid`, `setpgid`, and
//! the processes a signal to a pid, a group or everybody reaches.
//!
//! No controlling terminal: a session has no tty, so there is no SIGHUP when
//! its leader exits and no job control.

use wasmer_wasix_types::wasi::{Credentials, Errno};

use super::{control_plane::WasiControlPlane, process::WasiProcess};
use crate::WasiProcessId;

/// The pid of the instance's first process, which a signal to every process
/// (-1) leaves out, as Linux leaves out init.
pub const FIRST_PID: u32 = 1;

/// `setsid` for `caller`: a new session and group, both its own pid. EPERM
/// when a group with that id exists already (the caller leads one, or still
/// has members of a group it led).
pub fn set_session(plane: &WasiControlPlane, caller: &WasiProcess) -> Result<WasiProcessId, Errno> {
    let pid = caller.pid();
    if caller.group_and_session().0 == pid || !plane.group_members(pid).is_empty() {
        return Err(Errno::Perm);
    }
    let mut inner = caller.lock();
    inner.pgid = pid;
    inner.sid = pid;
    Ok(pid)
}

/// `setpgid(pid, pgid)` for `caller`; 0 means the caller for `pid` and the
/// target's own pid for `pgid`.
pub fn set_process_group(
    plane: &WasiControlPlane,
    caller: &WasiProcess,
    pid: u32,
    pgid: u32,
) -> Result<(), Errno> {
    if (pgid as i32) < 0 {
        return Err(Errno::Inval);
    }
    let me = caller.pid();
    let target_pid = if pid == 0 {
        me
    } else {
        WasiProcessId::from(pid)
    };
    let pgid = if pgid == 0 {
        target_pid
    } else {
        WasiProcessId::from(pgid)
    };
    let target = if target_pid == me {
        caller.clone()
    } else {
        let child = caller
            .lock()
            .children
            .iter()
            .find(|c| c.pid() == target_pid)
            .cloned();
        child.ok_or(Errno::Srch)?
    };
    let (_, my_sid) = caller.group_and_session();
    let (_, target_sid) = target.group_and_session();
    if target_pid != me {
        if target_sid != my_sid {
            return Err(Errno::Perm);
        }
        if target.lock().has_execd {
            return Err(Errno::Access);
        }
    }
    if target_sid == target_pid {
        // A session leader stays the leader of its group.
        return Err(Errno::Perm);
    }
    if pgid != target_pid
        && !plane
            .group_members(pgid)
            .iter()
            .any(|p| p.group_and_session().1 == my_sid)
    {
        return Err(Errno::Perm);
    }
    target.lock().pgid = pgid;
    Ok(())
}

/// Whether a process with `sender` credentials may signal one with
/// `target`'s, as Linux's kill(2): root, or the sender's real or effective
/// uid is the target's real or saved uid.
pub fn may_signal(sender: &Credentials, target: Option<&Credentials>) -> bool {
    let Some(target) = target else {
        return true;
    };
    sender.euid == 0
        || [sender.uid, sender.euid]
            .iter()
            .any(|id| *id == target.uid || *id == target.suid)
}

/// The processes kill(`pid`) from `caller` addresses: one process (> 0; a
/// zombie counts until it is waited for, as on Linux), the
/// caller's group (0), every process but the caller and the first one (-1),
/// or group -`pid` (< -1). ESRCH when it addresses none.
pub fn signal_targets(
    plane: &WasiControlPlane,
    caller: &WasiProcess,
    pid: i32,
) -> Result<Vec<WasiProcess>, Errno> {
    let targets = match pid {
        p if p > 0 => {
            let pid = WasiProcessId::from(p as u32);
            match plane.get_process(pid) {
                Some(process) if plane.process_exists(pid) => vec![process],
                _ => vec![],
            }
        }
        0 => plane.group_members(caller.group_and_session().0),
        -1 => plane
            .live_processes()
            .into_iter()
            .filter(|p| p.pid() != caller.pid() && p.pid().raw() != FIRST_PID)
            .collect(),
        p => plane.group_members(WasiProcessId::from(p.unsigned_abs())),
    };
    if targets.is_empty() {
        Err(Errno::Srch)
    } else {
        Ok(targets)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::credentials_for;
    use wasmer_types::ModuleHash;

    fn plane_with(n: usize) -> (WasiControlPlane, Vec<WasiProcess>) {
        let plane = WasiControlPlane::default();
        let procs = (0..n)
            .map(|_| plane.new_process(ModuleHash::random()).unwrap())
            .collect();
        (plane, procs)
    }

    /// `child` becomes a child of `parent`, in its group and session.
    fn adopt(parent: &WasiProcess, child: &WasiProcess) {
        let (pgid, sid) = parent.group_and_session();
        let mut inner = child.lock();
        inner.pgid = pgid;
        inner.sid = sid;
        drop(inner);
        parent.lock().children.push(child.clone());
    }

    #[test]
    fn setsid_makes_a_new_session_unless_the_caller_leads_a_group() {
        let (plane, p) = plane_with(2);
        adopt(&p[0], &p[1]);
        // The first process leads its group: EPERM, as on Linux.
        assert_eq!(set_session(&plane, &p[0]), Err(Errno::Perm));
        // A forked child is no leader: it gets its own session and group.
        assert_eq!(set_session(&plane, &p[1]), Ok(p[1].pid()));
        assert_eq!(p[1].group_and_session(), (p[1].pid(), p[1].pid()));
        // And now leads one.
        assert_eq!(set_session(&plane, &p[1]), Err(Errno::Perm));
    }

    #[test]
    fn setpgid_follows_linux() {
        let (plane, p) = plane_with(5);
        let (leader, a, b, other, d) = (&p[0], &p[1], &p[2], &p[3], &p[4]);
        adopt(leader, a);
        adopt(leader, b);
        adopt(leader, d);
        // A child moves into a new group of its own, then a sibling joins it.
        assert_eq!(set_process_group(&plane, leader, a.pid().raw(), 0), Ok(()));
        assert_eq!(a.group_and_session().0, a.pid());
        assert_eq!(
            set_process_group(&plane, leader, b.pid().raw(), a.pid().raw()),
            Ok(())
        );
        assert_eq!(b.group_and_session().0, a.pid());
        // Not a child: ESRCH. A negative group: EINVAL. A group nobody has: EPERM.
        assert_eq!(
            set_process_group(&plane, leader, other.pid().raw(), 0),
            Err(Errno::Srch)
        );
        assert_eq!(
            set_process_group(&plane, leader, 0, u32::MAX),
            Err(Errno::Inval)
        );
        assert_eq!(set_process_group(&plane, a, 0, 999), Err(Errno::Perm));
        // The session leader cannot leave its group.
        assert_eq!(
            set_process_group(&plane, leader, 0, a.pid().raw()),
            Err(Errno::Perm)
        );
        // A child that has exec'd: EACCES.
        b.lock().has_execd = true;
        assert_eq!(
            set_process_group(&plane, leader, b.pid().raw(), 0),
            Err(Errno::Access)
        );
        // A group leader cannot start a session; a child in another session
        // cannot be moved by its parent.
        assert_eq!(set_session(&plane, a), Err(Errno::Perm));
        assert_eq!(set_session(&plane, d), Ok(d.pid()));
        assert_eq!(
            set_process_group(&plane, leader, d.pid().raw(), 0),
            Err(Errno::Perm)
        );
    }

    #[test]
    fn a_signal_reaches_a_pid_a_group_or_everybody_but_init_and_the_caller() {
        let (plane, p) = plane_with(4);
        let (init, a, b, c) = (&p[0], &p[1], &p[2], &p[3]);
        for child in [a, b, c] {
            adopt(init, child);
        }
        set_session(&plane, a).unwrap();
        adopt(a, b);
        let pids = |v: Vec<WasiProcess>| v.iter().map(|p| p.pid().raw()).collect::<Vec<_>>();
        let raw = |p: &WasiProcess| p.pid().raw();

        assert_eq!(
            pids(signal_targets(&plane, init, raw(c) as i32).unwrap()),
            [raw(c)]
        );
        assert_eq!(
            pids(signal_targets(&plane, init, -(raw(a) as i32)).unwrap()),
            [raw(a), raw(b)]
        );
        assert_eq!(
            pids(signal_targets(&plane, b, 0).unwrap()),
            [raw(a), raw(b)]
        );
        assert_eq!(
            pids(signal_targets(&plane, b, -1).unwrap()),
            [raw(a), raw(c)]
        );
        assert_eq!(signal_targets(&plane, init, -999).err(), Some(Errno::Srch));
        assert_eq!(signal_targets(&plane, init, 999).err(), Some(Errno::Srch));
    }

    #[test]
    fn only_root_or_a_matching_uid_may_signal() {
        let root = credentials_for(0, 0);
        let user = credentials_for(1234, 1234);
        let mut dropped = credentials_for(1234, 1234);
        dropped.suid = 0;
        assert!(may_signal(&root, Some(&user)));
        assert!(may_signal(&user, Some(&user)));
        assert!(may_signal(&user, Some(&dropped)));
        assert!(!may_signal(&user, Some(&root)));
        assert!(may_signal(&user, None));
    }
}
