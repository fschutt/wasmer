//! What a guest set on files of the host and the host does not hold.
//!
//! - **Its owner.** An engine without privileges cannot chown.
//! - **A mode that keeps the owner from reading.** The engine changes a mode through an open file, and a file that its
//!   owner may not read can no longer be opened. So the host keeps that right. Example: after `chmod 000 key` the host has
//!   0400 and the note says 000. The guest sees 000, cannot open the file to read it, and can give the right back.
//!
//! A note lives as long as the engine or until the last name of its file goes. Its key is the device and the inode, so it
//! follows the file through a rename and a hard link.

use std::{collections::HashMap, fs, io, sync::RwLock};

use crate::{Metadata, Owner};

/// The owner may read.
#[cfg(unix)]
pub(crate) const OWNER_READS: u32 = 0o400;
/// The bits of a mode that a guest can set: rwx three times, and the sticky bit.
#[cfg(unix)]
const SETTABLE: u32 = 0o1777;

type Key = (u64, u64);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Note {
    owner: Option<(u32, u32)>,
    /// A mode without [`OWNER_READS`].
    mode: Option<u32>,
}

#[derive(Debug, Default)]
pub(crate) struct Notes(RwLock<HashMap<Key, Note>>);

impl Notes {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.read().unwrap().is_empty()
    }

    fn of(&self, host: &fs::Metadata) -> Note {
        let note = key_of(host).and_then(|key| self.0.read().unwrap().get(&key).copied());
        let mut note = note.unwrap_or_default();
        // somebody outside of the engine has changed the mode since
        note.mode = note.mode.filter(|mode| is_kept_for(host, *mode));
        note
    }

    #[cfg(unix)]
    fn change(&self, key: Key, change: impl FnOnce(&mut Note)) {
        let mut notes = self.0.write().unwrap();
        let note = notes.entry(key).or_default();
        change(note);
        if *note == Note::default() {
            notes.remove(&key);
        }
    }

    /// Notes the owner of the file. `false`: the host has no number for the file, so there is no note.
    #[cfg(unix)]
    pub(crate) fn set_owner(&self, host: &fs::Metadata, uid: u32, gid: u32) -> bool {
        let key = key_of(host);
        if let Some(key) = key {
            self.change(key, |note| note.owner = Some((uid, gid)));
        }
        key.is_some()
    }

    /// Gives an open file the mode, with [`OWNER_READS`] on the host in any case.
    #[cfg(unix)]
    pub(crate) fn set_mode(&self, file: &fs::File, mode: u32) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let mode = mode & SETTABLE;
        file.set_permissions(fs::Permissions::from_mode(mode | OWNER_READS))?;
        let is_kept = mode & OWNER_READS == 0;
        // most programs never take that right away: then no file needs a look
        if (is_kept || !self.is_empty())
            && let Some(key) = key_of(&file.metadata()?)
        {
            self.change(key, |note| note.mode = is_kept.then_some(mode));
        }
        Ok(())
    }

    /// `md`, made from `host`, as the guest set it.
    pub(crate) fn shown(&self, host: &fs::Metadata, mut md: Metadata) -> Metadata {
        let note = self.of(host);
        if let Some((uid, gid)) = note.owner {
            md.owner = Some(Owner::Guest { uid, gid });
        }
        md.mode = note.mode.or(md.mode);
        md
    }

    /// Whether the guest left the owner the right to read, as far as the notes say. The host is asked by the open itself.
    pub(crate) fn may_read(&self, host: &fs::Metadata) -> bool {
        self.of(host).mode.is_none()
    }

    /// Forgets the file once its last name goes: the next file can have its inode.
    pub(crate) fn forget_with_last_name(&self, host: &fs::Metadata) {
        if names_of(host) <= 1
            && let Some(key) = key_of(host)
        {
            self.0.write().unwrap().remove(&key);
        }
    }
}

/// The host's (device, inode) of a file, where the host has them.
#[cfg(unix)]
fn key_of(host: &fs::Metadata) -> Option<Key> {
    use std::os::unix::fs::MetadataExt;
    Some((host.dev(), host.ino()))
}

#[cfg(not(unix))]
fn key_of(_host: &fs::Metadata) -> Option<Key> {
    None
}

/// Whether the host has the mode that [`Notes::set_mode`] made of `mode`.
#[cfg(unix)]
fn is_kept_for(host: &fs::Metadata, mode: u32) -> bool {
    use std::os::unix::fs::PermissionsExt;
    host.permissions().mode() & SETTABLE == mode | OWNER_READS
}

#[cfg(not(unix))]
fn is_kept_for(_host: &fs::Metadata, _mode: u32) -> bool {
    false
}

/// How many names (hard links) a file has.
#[cfg(unix)]
pub(crate) fn names_of(host: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    host.nlink()
}

#[cfg(not(unix))]
pub(crate) fn names_of(_host: &fs::Metadata) -> u64 {
    1
}

#[cfg(all(test, unix))]
#[path = "host_notes_test.rs"]
mod tests;
