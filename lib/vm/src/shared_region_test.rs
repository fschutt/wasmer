use std::sync::{Arc, Mutex};

use wasmer_types::{MemoryError, MemoryStyle, MemoryType, Pages};

use crate::mmap::copy_gaps;
use crate::{LinearMemory, VMOwnedMemory, VMSharedMemory};

/// One wasm page: a multiple of every host page size (4, 16 and 64 KiB).
const P: usize = 65536;

fn shared_memory(min: u32, max: u32, style: MemoryStyle) -> VMSharedMemory {
    VMSharedMemory::new(&MemoryType::new(min, Some(max), true), &style).unwrap()
}

fn base(m: &dyn LinearMemory) -> *mut u8 {
    unsafe { m.vmmemory().as_ref().base }
}

fn put(m: &dyn LinearMemory, offset: usize, value: u8) {
    unsafe { base(m).add(offset).write_volatile(value) }
}

fn get(m: &dyn LinearMemory, offset: usize) -> u8 {
    unsafe { base(m).add(offset).read_volatile() }
}

fn is_invalid(r: Result<(), MemoryError>) -> bool {
    matches!(r, Err(MemoryError::InvalidMemory { .. }))
}

#[test]
fn a_copy_without_shared_ranges_is_private() {
    let m = shared_memory(4, 16, MemoryStyle::Static);
    let c = m.copy().unwrap();
    put(&c, P + 9, 42);
    put(&m, P + 10, 43);
    assert_eq!(get(&m, P + 9), 0);
    assert_eq!(get(&c, P + 10), 0);
}

#[test]
fn a_shared_range_stays_shared_with_a_copy() {
    let mut m = shared_memory(4, 16, MemoryStyle::Static);
    put(&m, P + 5, 7);
    put(&m, 3, 9);
    m.share_range(P as u64, P as u64).unwrap();
    assert_eq!(get(&m, P + 5), 7, "share_range keeps the bytes");

    let c = m.copy().unwrap();
    assert_eq!(get(&c, P + 5), 7);
    assert_eq!(get(&c, 3), 9, "the private pages are copied");

    put(&c, P + 9, 42);
    assert_eq!(get(&m, P + 9), 42, "copy -> original");
    put(&m, P + 10, 43);
    assert_eq!(get(&c, P + 10), 43, "original -> copy");

    put(&c, 4, 1);
    assert_eq!(get(&m, 4), 0, "the rest of the memory stays private");
}

#[test]
fn an_owned_memory_shares_with_its_copy_too() {
    let mut m =
        VMOwnedMemory::new(&MemoryType::new(2, Some(4), false), &MemoryStyle::Static).unwrap();
    m.share_range(0, P as u64).unwrap();
    let c = m.copy().unwrap();
    put(&c, 17, 5);
    assert_eq!(get(&m, 17), 5);
}

#[test]
fn a_copy_of_a_copy_shares_the_same_pages() {
    let mut m = shared_memory(2, 4, MemoryStyle::Static);
    m.share_range(P as u64, P as u64).unwrap();
    let c = m.copy().unwrap();
    let cc = c.copy().unwrap();
    put(&cc, P + 1, 11);
    assert_eq!(get(&m, P + 1), 11);
    assert_eq!(get(&c, P + 1), 11);
}

#[test]
fn unshare_cuts_the_middle_and_keeps_the_rest() {
    let mut m = shared_memory(4, 16, MemoryStyle::Static);
    m.share_range(P as u64, 3 * P as u64).unwrap();
    put(&m, 2 * P + 1, 6);
    let c = m.copy().unwrap();

    m.unshare_range(2 * P as u64, P as u64).unwrap();
    assert_eq!(
        get(&m, 2 * P + 1),
        0,
        "an unshared range is fresh zero pages"
    );
    assert!(m.shared_region_at(2 * P as u64).is_none());
    let (head, head_off) = m.shared_region_at(P as u64).unwrap();
    let (tail, tail_off) = m.shared_region_at(3 * P as u64).unwrap();
    assert!(Arc::ptr_eq(&head, &tail));
    assert_eq!((head_off, tail_off), (0, 2 * P as u64));

    put(&m, P + 1, 1);
    put(&m, 3 * P + 1, 3);
    put(&m, 2 * P + 2, 2);
    assert_eq!(get(&c, P + 1), 1, "the head is still shared");
    assert_eq!(get(&c, 3 * P + 1), 3, "the tail is still shared");
    assert_eq!(get(&c, 2 * P + 2), 0, "the middle is private now");
    assert_eq!(get(&c, 2 * P + 1), 6, "the copy keeps its own mapping");
}

#[test]
fn unshare_of_a_range_that_is_not_shared_is_a_no_op() {
    let mut m = shared_memory(4, 16, MemoryStyle::Static);
    put(&m, 5, 1);
    m.unshare_range(0, 2 * P as u64).unwrap();
    assert_eq!(get(&m, 5), 1);
}

#[test]
fn share_range_rejects_bad_ranges() {
    let mut m = shared_memory(4, 16, MemoryStyle::Static);
    assert!(
        is_invalid(m.share_range(P as u64 + 1, P as u64)),
        "unaligned start"
    );
    assert!(is_invalid(m.share_range(P as u64, 1)), "unaligned length");
    assert!(is_invalid(m.share_range(0, 0)), "empty");
    assert!(
        is_invalid(m.share_range(3 * P as u64, 2 * P as u64)),
        "beyond the size"
    );
    assert!(
        is_invalid(m.share_range(u64::MAX - 0xffff, P as u64)),
        "overflow"
    );
    m.share_range(P as u64, P as u64).unwrap();
    assert!(is_invalid(m.share_range(0, 2 * P as u64)), "overlap");
    assert!(
        is_invalid(m.unshare_range(1, P as u64)),
        "unaligned unshare"
    );
}

#[test]
fn grow_of_a_static_memory_keeps_the_shared_range() {
    let mut m = shared_memory(1, 64, MemoryStyle::Static);
    m.share_range(0, P as u64).unwrap();
    let c = m.copy().unwrap();
    m.grow(Pages(8)).unwrap();
    put(&m, 5, 5);
    assert_eq!(get(&c, 5), 5);
}

#[test]
fn grow_that_moves_a_dynamic_memory_keeps_the_shared_range() {
    let mut m = shared_memory(
        1,
        64,
        MemoryStyle::Dynamic {
            offset_guard_size: 0,
        },
    );
    put(&m, P - 1, 4);
    m.share_range(0, P as u64).unwrap();
    let c = m.copy().unwrap();
    m.grow(Pages(8)).unwrap();
    assert_eq!(get(&m, P - 1), 4, "the shared bytes move with the base");
    put(&m, 5, 5);
    assert_eq!(get(&c, 5), 5, "original -> copy after the move");
    put(&c, 6, 6);
    assert_eq!(get(&m, 6), 6, "copy -> original after the move");
}

#[test]
fn both_copies_see_the_same_region_offset_and_attachment() {
    let mut m = shared_memory(4, 16, MemoryStyle::Static);
    m.share_range(P as u64, 2 * P as u64).unwrap();
    let c = m.copy().unwrap();
    let (r1, o1) = m.shared_region_at(2 * P as u64 + 8).unwrap();
    let (r2, o2) = c.shared_region_at(2 * P as u64 + 8).unwrap();
    assert!(Arc::ptr_eq(&r1, &r2));
    assert_eq!((o1, o2), (P as u64 + 8, P as u64 + 8));
    assert!(m.shared_region_at(P as u64 - 1).is_none());
    assert!(m.shared_region_at(3 * P as u64).is_none());

    let a1 = r1.attachment::<Mutex<u32>>().unwrap();
    let a2 = r2.attachment::<Mutex<u32>>().unwrap();
    assert!(Arc::ptr_eq(&a1, &a2));
    assert!(
        r1.attachment::<String>().is_none(),
        "another type is refused"
    );
}

#[test]
fn reset_drops_the_shared_ranges() {
    let mut m = shared_memory(2, 4, MemoryStyle::Static);
    m.share_range(0, P as u64).unwrap();
    m.reset().unwrap();
    assert!(m.shared_region_at(0).is_none());
}

#[test]
fn a_shared_region_lives_while_a_copy_holds_it() {
    let mut m = shared_memory(2, 4, MemoryStyle::Static);
    m.share_range(0, P as u64).unwrap();
    let c = m.copy().unwrap();
    put(&m, 1, 8);
    drop(m);
    assert_eq!(get(&c, 1), 8);
    put(&c, 2, 9);
    assert_eq!(get(&c, 2), 9);
}

#[test]
fn copy_gaps_leaves_the_holes_zero() {
    let src: Vec<u8> = (1..=10).collect();
    let mut dst = vec![0u8; 10];
    copy_gaps(&src, &mut dst, &[(2, 3), (8, 5)]);
    assert_eq!(dst, [1, 2, 0, 0, 0, 6, 7, 8, 0, 0]);
    let mut all = vec![0u8; 10];
    copy_gaps(&src, &mut all, &[]);
    assert_eq!(all, src);
}
