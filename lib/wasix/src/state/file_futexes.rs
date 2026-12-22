//! The waiters of futex words in files that are mapped shared.
//!
//! A word of a shared mapping has its waiters in a table of the object it
//! lies in, so that a fork child and its parent wake each other. Programs
//! that open a file apart (`shm_open`, `sem_open`) have an object each; this
//! gives the objects of one file one table. One per control plane: programs
//! of another run are not found here.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use super::WasiFutexState;

/// The device and inode of a file on the host. An object keeps its file
/// open, so no other file gets the number while the table is in use.
type FileId = (u64, u64);

#[derive(Debug, Default)]
pub(crate) struct FileFutexes {
    tables: Mutex<HashMap<FileId, Weak<Mutex<WasiFutexState>>>>,
}

impl FileFutexes {
    /// The table of the file `id`: the one its other objects have, or a new
    /// one.
    pub fn table(&self, id: FileId) -> Arc<Mutex<WasiFutexState>> {
        let mut tables = self.tables.lock().unwrap();
        if let Some(table) = tables.get(&id).and_then(Weak::upgrade) {
            return table;
        }
        // The files nobody maps any more go when a new one comes.
        tables.retain(|_, table| table.strong_count() > 0);
        let table = Arc::default();
        tables.insert(id, Arc::downgrade(&table));
        table
    }
}

#[cfg(test)]
#[path = "file_futexes_test.rs"]
mod tests;
