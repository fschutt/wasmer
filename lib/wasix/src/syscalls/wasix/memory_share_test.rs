use std::sync::Arc;

use wasmer::{MemoryType, Store};

use super::super::futex_wait::shared_futex_table;
use super::*;

/// One wasm page: a multiple of every host page size.
const P: u64 = 65536;

fn shared_memory(store: &mut Store) -> Memory {
    Memory::new(store, MemoryType::new(4, Some(16), true)).unwrap()
}

#[cfg(unix)]
#[test]
fn a_fork_copy_shares_the_range_and_its_futex_table() {
    let mut store = Store::default();
    let memory = shared_memory(&mut store);
    memory.share_range(&mut store, P, 2 * P).unwrap();

    // What proc_fork does: copy the memory, attach it in the child's store.
    let mut child_store = Store::default();
    let child = memory
        .copy(&store)
        .unwrap()
        .try_attach(&mut child_store)
        .unwrap();

    memory.view(&store).write(P + 8, &[7]).unwrap();
    let mut byte = [0u8];
    child.view(&child_store).read(P + 8, &mut byte).unwrap();
    assert_eq!(byte[0], 7, "parent -> child");
    child.view(&child_store).write(2 * P + 3, &[9]).unwrap();
    memory.view(&store).read(2 * P + 3, &mut byte).unwrap();
    assert_eq!(byte[0], 9, "child -> parent");

    let (parent_table, parent_key) = shared_futex_table(&memory, &store, P + 64).unwrap();
    let (child_table, child_key) = shared_futex_table(&child, &child_store, P + 64).unwrap();
    assert!(Arc::ptr_eq(&parent_table, &child_table));
    assert_eq!((parent_key, child_key), (64, 64));
    assert!(
        shared_futex_table(&memory, &store, 64).is_none(),
        "a private word keeps the process table"
    );

    memory.unshare_range(&mut store, P, P).unwrap();
    assert!(shared_futex_table(&memory, &store, P + 64).is_none());
    let (rest, key) = shared_futex_table(&memory, &store, 2 * P).unwrap();
    assert!(Arc::ptr_eq(&rest, &child_table));
    assert_eq!(key, P);
}

#[cfg(unix)]
#[test]
fn bad_ranges_map_to_inval() {
    let mut store = Store::default();
    let memory = shared_memory(&mut store);
    let err = memory.share_range(&mut store, 1, P).unwrap_err();
    assert_eq!(memory_error_to_errno(err), Errno::Inval);
    let err = memory.share_range(&mut store, 0, 64 * P).unwrap_err();
    assert_eq!(memory_error_to_errno(err), Errno::Inval);
}

#[test]
fn error_mapping() {
    let notsup = MemoryError::UnsupportedOperation {
        message: String::new(),
    };
    assert_eq!(memory_error_to_errno(notsup), Errno::Notsup);
    assert_eq!(
        memory_error_to_errno(MemoryError::Region(String::new())),
        Errno::Nomem
    );
}
