//! A memory that maps a file which then shrinks: the engine's accesses to
//! the pages past the new end fail with an error instead of a host SIGBUS.

use std::os::fd::OwnedFd;

use crate::{
    Memory, Memory32, MemoryAccessError, MemoryObject, MemoryType, ObjectSharing, Store, WasmPtr,
};

const PAGE: u64 = 65536;

#[test]
fn accesses_past_the_end_of_a_truncated_file_fail() {
    let mut store = Store::default();
    let memory = Memory::new(&mut store, MemoryType::new(4, None, false)).unwrap();
    let mut file = tempfile::tempfile().unwrap();
    std::io::Write::write_all(&mut file, &vec![0x5a; 2 * PAGE as usize]).unwrap();
    let object = MemoryObject::from_fd(OwnedFd::from(file.try_clone().unwrap()), true).unwrap();
    assert!(object.may_shrink());
    memory
        .map_object(
            &mut store,
            PAGE,
            2 * PAGE,
            &object,
            0,
            ObjectSharing::Shared,
        )
        .unwrap();

    let view = memory.view(&store);
    let mut b = [0u8; 4];
    view.read(2 * PAGE + 4, &mut b).unwrap();
    assert_eq!(b, [0x5a; 4]);

    file.set_len(PAGE).unwrap();
    let view = memory.view(&store);
    let oob = |r: Result<(), MemoryAccessError>| matches!(r, Err(MemoryAccessError::Fault));
    assert!(oob(view.read(2 * PAGE + 4, &mut b)));
    assert!(oob(view.write(2 * PAGE + 8, &[1])));
    let p = WasmPtr::<u32, Memory32>::new((2 * PAGE) as u32);
    assert!(matches!(
        p.deref(&view).read(),
        Err(MemoryAccessError::Fault)
    ));
    assert!(oob(p.deref(&view).write(7)));
    let s = WasmPtr::<u8, Memory32>::new((2 * PAGE) as u32)
        .slice(&view, 16)
        .unwrap();
    assert!(s.access().is_err());
    assert!(s.read_to_vec().is_err());

    // The page the file still reaches, and the memory's own pages, work.
    view.read(PAGE + 4, &mut b).unwrap();
    assert_eq!(b, [0x5a; 4]);
    view.write(8, &[9, 9]).unwrap();
    let mut a = WasmPtr::<u8, Memory32>::new(PAGE as u32)
        .slice(&view, 4)
        .unwrap()
        .access()
        .unwrap();
    a.as_mut()[0] = 1;
    drop(a);
    view.read(PAGE, &mut b).unwrap();
    assert_eq!(b, [1, 0x5a, 0x5a, 0x5a]);
}

/// A file of the engine never shrinks, and still its pages fault where it is
/// mapped without the right to write.
#[test]
fn a_write_into_a_read_only_object_fails() {
    let mut store = Store::default();
    let memory = Memory::new(&mut store, MemoryType::new(2, None, false)).unwrap();
    let mut file = tempfile::tempfile().unwrap();
    std::io::Write::write_all(&mut file, &vec![0x5a; PAGE as usize]).unwrap();
    let object = MemoryObject::from_fd(OwnedFd::from(file), false).unwrap();
    object.set_may_shrink(false);
    memory
        .map_object(
            &mut store,
            PAGE,
            PAGE,
            &object,
            0,
            ObjectSharing::Shared,
        )
        .unwrap();
    let view = memory.view(&store);
    assert!(matches!(
        view.write(PAGE, &[1]),
        Err(MemoryAccessError::Fault)
    ));
    let p = WasmPtr::<u8, Memory32>::new(PAGE as u32);
    let mut slice = p.slice(&view, 4).unwrap().access().unwrap();
    slice.as_mut()[0] = 1;
    assert!(matches!(slice.commit(1), Err(MemoryAccessError::Fault)));
    let mut b = [0u8; 1];
    view.read(PAGE, &mut b).unwrap();
    assert_eq!(b, [0x5a]);

    // On a page that takes it: what the access was ended with, and no more.
    let p = WasmPtr::<u8, Memory32>::new(0);
    let mut slice = p.slice(&view, 4).unwrap().access().unwrap();
    slice.as_mut().fill(1);
    view.write(0, &[9; 4]).unwrap();
    slice.commit(2).unwrap();
    let mut b = [0u8; 4];
    view.read(0, &mut b).unwrap();
    assert_eq!(b, [1, 1, 9, 9]);
}

#[test]
fn a_memory_without_file_mappings_is_not_guarded() {
    let mut store = Store::default();
    let memory = Memory::new(&mut store, MemoryType::new(1, None, false)).unwrap();
    let object = MemoryObject::new(PAGE).unwrap();
    memory
        .map_object(&mut store, 0, PAGE, &object, 0, ObjectSharing::Shared)
        .unwrap();
    let view = memory.view(&store);
    assert!(!view.buffer().is_owned());
}

/// A program that can map files is guarded before it does: an access that
/// already waits when the mapping comes ends with an error too.
#[test]
fn an_access_that_waits_while_a_file_is_mapped_is_guarded() {
    let mut store = Store::default();
    let memory = Memory::new(&mut store, MemoryType::new(2, None, true)).unwrap();
    memory.expect_faults(&store);
    // What another thread does meanwhile, with a store of its own.
    let mut other = Store::default();
    let same = memory.share_in_store(&store, &mut other).unwrap();

    let view = memory.view(&store);
    assert!(view.buffer().is_owned());
    let p = WasmPtr::<u8, Memory32>::new(PAGE as u32);
    let mut waiting = p.slice(&view, 4).unwrap().output().unwrap();

    let object = MemoryObject::from_fd(OwnedFd::from(tempfile::tempfile().unwrap()), false).unwrap();
    same.map_object(&mut other, PAGE, PAGE, &object, 0, ObjectSharing::Shared)
        .unwrap();

    waiting.as_mut().fill(1);
    assert!(matches!(waiting.commit(4), Err(MemoryAccessError::Fault)));
}

#[test]
fn an_output_writes_only_what_was_committed() {
    let mut store = Store::default();
    let memory = Memory::new(&mut store, MemoryType::new(1, None, false)).unwrap();
    memory.expect_faults(&store);
    let view = memory.view(&store);
    view.write(0, &[9; 4]).unwrap();
    let p = WasmPtr::<u8, Memory32>::new(0);
    let mut dropped = p.slice(&view, 4).unwrap().output().unwrap();
    dropped.as_mut().fill(1);
    drop(dropped);
    let mut done = p.slice(&view, 4).unwrap().output().unwrap();
    done.as_mut().fill(2);
    done.commit(2).unwrap();
    let mut b = [0u8; 4];
    view.read(0, &mut b).unwrap();
    assert_eq!(b, [2, 2, 9, 9]);
    assert!(p.slice(&view, 65537).unwrap().output().is_err());
}
