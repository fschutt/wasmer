use super::*;
use crate::memory::{LinearMemory, MAX_LAYERS, MAX_RUNS, VMOwnedMemory, VMSharedMemory};
use std::time::Instant;
use wasmer_types::{DirtyScan, MemoryStyle, MemoryType, Pages, WASM_PAGE_SIZE};

const WP: usize = WASM_PAGE_SIZE;

#[allow(clippy::mut_from_ref)]
fn bytes(m: &dyn LinearMemory) -> &mut [u8] {
    let def = unsafe { m.vmmemory().as_ref() };
    unsafe { std::slice::from_raw_parts_mut(def.base, def.current_length) }
}

fn memory(pages: u32, max: u32, style: MemoryStyle, backing: MemoryBacking) -> VMOwnedMemory {
    VMOwnedMemory::new_with_backing(&MemoryType::new(pages, Some(max), false), &style, backing)
        .unwrap()
}

fn dynamic() -> MemoryStyle {
    MemoryStyle::Dynamic {
        offset_guard_size: 0,
    }
}

const BACKINGS: [MemoryBacking; 2] = [MemoryBacking::Anonymous, MemoryBacking::Object];
const STYLES: [MemoryStyle; 2] = [
    MemoryStyle::Static,
    MemoryStyle::Dynamic {
        offset_guard_size: 0,
    },
];

/// Read the object's bytes through a mapping of its own.
fn object_bytes(object: &MemObject, offset: usize, len: usize) -> Vec<u8> {
    let at = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            object.len(),
            libc::PROT_READ,
            libc::MAP_SHARED,
            object.raw_fd(),
            0,
        )
    };
    assert_ne!(at, libc::MAP_FAILED);
    let out = unsafe { std::slice::from_raw_parts((at as *const u8).add(offset), len) }.to_vec();
    unsafe { libc::munmap(at, object.len()) };
    out
}

fn filled_object(len: usize, byte: u8) -> Arc<MemObject> {
    let object = Arc::new(MemObject::new(len).unwrap());
    let at = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            object.raw_fd(),
            0,
        )
    };
    assert_ne!(at, libc::MAP_FAILED);
    unsafe {
        std::ptr::write_bytes(at as *mut u8, byte, len);
        libc::munmap(at, len);
    }
    object
}

#[test]
fn object_starts_zero_and_resizes() {
    let object = MemObject::new(4 * WP).unwrap();
    assert_eq!(object.len(), 4 * WP);
    assert!(!object.is_empty());
    assert!(object_bytes(&object, 0, 4 * WP).iter().all(|&b| b == 0));
    object.set_len(8 * WP).unwrap();
    assert_eq!(object.len(), 8 * WP);
    assert!(
        object_bytes(&object, 4 * WP, 4 * WP)
            .iter()
            .all(|&b| b == 0)
    );
}

#[test]
fn object_zero_clears_a_range() {
    let object = filled_object(4 * WP, 0xab);
    object.zero(WP, 2 * WP).unwrap();
    let all = object_bytes(&object, 0, 4 * WP);
    assert!(all[..WP].iter().all(|&b| b == 0xab));
    assert!(all[WP..3 * WP].iter().all(|&b| b == 0));
    assert!(all[3 * WP..].iter().all(|&b| b == 0xab));
    assert!(object.zero(3 * WP, 2 * WP).is_err(), "past the end");
}

#[test]
fn object_attachment_is_one_per_object() {
    let object = MemObject::new(WP).unwrap();
    let a = object.attachment::<std::sync::Mutex<u32>>().unwrap();
    *a.lock().unwrap() = 7;
    let b = object.attachment::<std::sync::Mutex<u32>>().unwrap();
    assert_eq!(*b.lock().unwrap(), 7);
    assert!(object.attachment::<String>().is_none(), "another type");
}

#[test]
fn backing_is_reported() {
    for backing in BACKINGS {
        let m = memory(1, 4, MemoryStyle::Static, backing);
        assert_eq!(m.backing(), backing);
    }
    assert_eq!(MemoryBacking::Object.effective(), MemoryBacking::Object);
    assert_eq!(MemoryBacking::default(), MemoryBacking::Anonymous);
}

#[test]
fn object_memory_reads_writes_and_grows() {
    for style in STYLES {
        for backing in BACKINGS {
            let mut m = memory(1, 16, style, backing);
            bytes(&m)[100] = 1;
            bytes(&m)[WP - 1] = 2;
            assert_eq!(m.grow(Pages(3)).unwrap(), Pages(1), "{style:?} {backing:?}");
            assert_eq!(m.size(), Pages(4));
            let b = bytes(&m);
            assert_eq!((b[100], b[WP - 1]), (1, 2), "{style:?} {backing:?}");
            assert!(b[WP..].iter().all(|&x| x == 0), "new pages are zero");
            b[4 * WP - 1] = 3;
            assert!(m.grow(Pages(13)).is_err(), "past the maximum");
            assert_eq!(bytes(&m)[4 * WP - 1], 3);
        }
    }
}

#[test]
fn base_object_counts_as_private() {
    let m = memory(2, 4, MemoryStyle::Static, MemoryBacking::Object);
    let (_, offset, sharing) = m.object_at(WP as u64 + 8).unwrap();
    assert_eq!((offset, sharing), (WP as u64 + 8, Sharing::Private));
    let a = memory(2, 4, MemoryStyle::Static, MemoryBacking::Anonymous);
    assert!(a.object_at(8).is_none());
}

#[test]
fn shared_segment_is_seen_by_both_memories() {
    for backing in BACKINGS {
        let mut a = memory(4, 8, MemoryStyle::Static, backing);
        let mut b = memory(4, 8, dynamic(), backing);
        let object = Arc::new(MemObject::new(2 * WP).unwrap());
        a.map_object(WP as u64, 2 * WP as u64, object.clone(), 0, Sharing::Shared)
            .unwrap();
        b.map_object(
            2 * WP as u64,
            2 * WP as u64,
            object.clone(),
            0,
            Sharing::Shared,
        )
        .unwrap();
        bytes(&a)[WP + 5] = 42;
        assert_eq!(bytes(&b)[2 * WP + 5], 42, "{backing:?}");
        bytes(&b)[3 * WP + 1] = 43;
        assert_eq!(bytes(&a)[2 * WP + 1], 43, "{backing:?}");
        assert_eq!(object_bytes(&object, 5, 1), [42]);
        let (found, offset, sharing) = a.object_at(2 * WP as u64 + 1).unwrap();
        assert!(Arc::ptr_eq(&found, &object));
        assert_eq!((offset, sharing), (WP as u64 + 1, Sharing::Shared));
    }
}

#[test]
fn private_segment_is_copy_on_write() {
    for backing in BACKINGS {
        let object = filled_object(WP, 9);
        let mut a = memory(2, 4, MemoryStyle::Static, backing);
        a.map_object(0, WP as u64, object.clone(), 0, Sharing::Private)
            .unwrap();
        assert!(bytes(&a)[..WP].iter().all(|&x| x == 9), "{backing:?}");
        bytes(&a)[0] = 1;
        assert_eq!(object_bytes(&object, 0, 1), [9], "the write stays private");
    }
}

#[test]
fn unmap_gives_zero_pages_and_splits_segments() {
    for backing in BACKINGS {
        let mut m = memory(4, 8, MemoryStyle::Static, backing);
        bytes(&m)[2 * WP] = 5;
        let object = filled_object(3 * WP, 7);
        m.map_object(WP as u64, 3 * WP as u64, object.clone(), 0, Sharing::Shared)
            .unwrap();
        assert_eq!(bytes(&m)[2 * WP], 7);
        m.unmap_object(2 * WP as u64, WP as u64).unwrap();
        let b = bytes(&m);
        assert!(b[2 * WP..3 * WP].iter().all(|&x| x == 0), "{backing:?}");
        assert_eq!((b[WP], b[3 * WP]), (7, 7), "both halves stay mapped");
        let (_, offset, _) = m.object_at(3 * WP as u64).unwrap();
        assert_eq!(offset, 2 * WP as u64, "the tail keeps its object offset");
        // Unmapping where no segment is leaves the bytes alone.
        bytes(&m)[10] = 4;
        m.unmap_object(0, WP as u64).unwrap();
        assert_eq!(bytes(&m)[10], 4);
        assert_eq!(
            object_bytes(&object, 2 * WP, 1),
            [7],
            "the object keeps its bytes"
        );
    }
}

#[test]
fn map_object_checks_the_range() {
    let mut m = memory(2, 4, MemoryStyle::Static, MemoryBacking::Object);
    let object = Arc::new(MemObject::new(4 * WP).unwrap());
    let page = region::page::size() as u64;
    let err = |r: Result<(), wasmer_types::MemoryError>| r.is_err();
    assert!(err(m.map_object(
        1,
        page,
        object.clone(),
        0,
        Sharing::Shared
    )));
    assert!(err(m.map_object(
        0,
        page + 1,
        object.clone(),
        0,
        Sharing::Shared
    )));
    assert!(err(m.map_object(0, 0, object.clone(), 0, Sharing::Shared)));
    assert!(err(m.map_object(
        WP as u64,
        2 * WP as u64,
        object.clone(),
        0,
        Sharing::Shared
    )));
    assert!(err(m.map_object(
        0,
        WP as u64,
        object.clone(),
        1,
        Sharing::Shared
    )));
    assert!(err(m.map_object(
        0,
        WP as u64,
        object.clone(),
        4 * WP as u64,
        Sharing::Shared
    )));
    assert!(m.unmap_object(WP as u64, 2 * WP as u64).is_err());
    assert!(m.object_at(0).is_some(), "nothing was mapped");
}

#[test]
fn segments_follow_a_moving_grow() {
    for backing in BACKINGS {
        let mut m = memory(2, 16, dynamic(), backing);
        let shared = Arc::new(MemObject::new(WP).unwrap());
        let private = filled_object(WP, 3);
        m.map_object(0, WP as u64, shared.clone(), 0, Sharing::Shared)
            .unwrap();
        m.map_object(WP as u64, WP as u64, private.clone(), 0, Sharing::Private)
            .unwrap();
        bytes(&m)[WP] = 4;
        let before = bytes(&m).as_ptr();
        m.grow(Pages(6)).unwrap();
        assert_ne!(before, bytes(&m).as_ptr(), "a dynamic memory moves");
        bytes(&m)[1] = 8;
        assert_eq!(
            object_bytes(&shared, 1, 1),
            [8],
            "{backing:?}: still shared"
        );
        assert_eq!(bytes(&m)[WP], 4, "{backing:?}: the private write survives");
        assert_eq!(bytes(&m)[WP + 1], 3);
        assert_eq!(object_bytes(&private, 0, 1), [3]);
    }
}

#[test]
fn copy_keeps_shared_and_flattens_private() {
    for backing in BACKINGS {
        let mut m = memory(4, 8, MemoryStyle::Static, backing);
        let shared = Arc::new(MemObject::new(WP).unwrap());
        let private = filled_object(WP, 3);
        m.map_object(WP as u64, WP as u64, shared.clone(), 0, Sharing::Shared)
            .unwrap();
        m.map_object(
            2 * WP as u64,
            WP as u64,
            private.clone(),
            0,
            Sharing::Private,
        )
        .unwrap();
        bytes(&m)[7] = 1;
        bytes(&m)[2 * WP] = 2;
        let c = m.copy().unwrap();
        assert_eq!(c.backing(), backing);
        let cb = bytes(&c);
        assert_eq!(
            (cb[7], cb[2 * WP], cb[2 * WP + 1]),
            (1, 2, 3),
            "{backing:?}"
        );
        cb[7] = 9;
        assert_eq!(bytes(&m)[7], 1, "{backing:?}: the copy has its own bytes");
        cb[WP] = 6;
        assert_eq!(
            bytes(&m)[WP],
            6,
            "{backing:?}: the shared segment stays shared"
        );
        assert_eq!(
            c.object_at(2 * WP as u64).map(|o| o.2),
            match backing {
                MemoryBacking::Object => Some(Sharing::Private),
                MemoryBacking::Anonymous => None,
            }
        );
        if backing == MemoryBacking::Object {
            let (cbase, ..) = c.object_at(0).unwrap();
            let (mbase, ..) = m.object_at(0).unwrap();
            assert!(
                !Arc::ptr_eq(&cbase, &mbase),
                "the copy gets a base object of its own"
            );
        }
    }
}

#[test]
fn reset_takes_the_segments_out() {
    let mut m = memory(2, 4, MemoryStyle::Static, MemoryBacking::Object);
    let object = Arc::new(MemObject::new(WP).unwrap());
    m.map_object(0, WP as u64, object.clone(), 0, Sharing::Shared)
        .unwrap();
    m.reset().unwrap();
    assert_eq!(m.size(), Pages(0));
    m.grow(Pages(1)).unwrap();
    bytes(&m)[0] = 1;
    assert_eq!(object_bytes(&object, 0, 1), [0]);
}

#[test]
fn shared_memory_maps_objects_too() {
    let mut m = VMSharedMemory::new_with_backing(
        &MemoryType::new(2, Some(4), true),
        &MemoryStyle::Static,
        MemoryBacking::Object,
    )
    .unwrap();
    let object = Arc::new(MemObject::new(WP).unwrap());
    m.map_object(WP as u64, WP as u64, object.clone(), 0, Sharing::Shared)
        .unwrap();
    bytes(&m)[WP + 2] = 5;
    assert_eq!(object_bytes(&object, 2, 1), [5]);
    let mut clone = m.clone();
    clone.unmap_object(WP as u64, WP as u64).unwrap();
    assert!(
        m.object_at(WP as u64)
            .is_some_and(|o| o.2 == Sharing::Private)
    );
}

#[test]
fn segment_count_is_capped() {
    let page = region::page::size();
    let pages = (MAX_SEGMENTS + 2) * 2 * page;
    let wasm_pages = pages.div_ceil(WP) as u32;
    let mut m = memory(wasm_pages, wasm_pages, dynamic(), MemoryBacking::Anonymous);
    let object = Arc::new(MemObject::new(page).unwrap());
    for i in 0..MAX_SEGMENTS {
        m.map_object(
            (2 * i * page) as u64,
            page as u64,
            object.clone(),
            0,
            Sharing::Shared,
        )
        .unwrap();
    }
    let at = (2 * MAX_SEGMENTS * page) as u64;
    assert!(
        m.map_object(at, page as u64, object.clone(), 0, Sharing::Shared)
            .is_err()
    );
    // Replacing a segment does not add one.
    m.map_object(0, page as u64, object.clone(), 0, Sharing::Private)
        .unwrap();
    m.unmap_object(0, page as u64).unwrap();
    m.map_object(at, page as u64, object, 0, Sharing::Shared)
        .unwrap();
}

#[test]
fn discard_zeroes_private_bytes_and_keeps_segments() {
    for backing in BACKINGS {
        let mut m = memory(4, 8, MemoryStyle::Static, backing);
        let object = filled_object(WP, 7);
        m.map_object(WP as u64, WP as u64, object.clone(), 0, Sharing::Shared)
            .unwrap();
        bytes(&m)[5] = 1;
        bytes(&m)[2 * WP] = 2;
        m.discard(0, 4 * WP as u64).unwrap();
        let b = bytes(&m);
        assert_eq!((b[5], b[2 * WP]), (0, 0), "{backing:?}");
        assert_eq!(b[WP], 7, "{backing:?}: the segment keeps its bytes");
        b[3 * WP] = 9;
        assert_eq!(bytes(&m)[3 * WP], 9, "{backing:?}: still writable");
        assert!(m.discard(1, WP as u64).is_err(), "unaligned");
        assert!(m.discard(0, 5 * WP as u64).is_err(), "beyond the memory");
    }
    // A layered memory: the child keeps its snapshot.
    let mut m = memory(2, 4, MemoryStyle::Static, MemoryBacking::Anonymous);
    bytes(&m)[0] = 3;
    let c = m.cow_copy(DirtyScan::Auto).unwrap();
    m.discard(0, WP as u64).unwrap();
    assert_eq!((bytes(&m)[0], bytes(&c)[0]), (0, 3));
}

#[test]
fn discard_shows_the_object_of_a_private_segment_again() {
    for backing in BACKINGS {
        let mut m = memory(4, 8, MemoryStyle::Static, backing);
        let object = filled_object(2 * WP, 7);
        m.map_object(
            WP as u64,
            2 * WP as u64,
            object.clone(),
            0,
            Sharing::Private,
        )
        .unwrap();
        bytes(&m)[WP] = 1;
        bytes(&m)[2 * WP] = 2;
        m.discard(0, 2 * WP as u64).unwrap();
        let b = bytes(&m);
        assert_eq!((b[WP], b[2 * WP]), (7, 2), "{backing:?}");
        b[WP] = 3;
        assert_eq!(
            object_bytes(&object, 0, 1),
            [7],
            "{backing:?}: still private"
        );
    }
}

/// Whether a fork finds the written pages with pagemap on this host.
const SCANS_DIRTY: bool = cfg!(any(target_os = "linux", target_os = "android"));
const SCANS: [DirtyScan; 2] = [DirtyScan::Auto, DirtyScan::Flatten];

#[test]
fn cow_fork_copies_and_isolates() {
    let page = region::page::size();
    for scan in SCANS {
        for style in STYLES {
            for backing in BACKINGS {
                let what = format!("{scan:?} {style:?} {backing:?}");
                let mut m = memory(4, 16, style, backing);
                bytes(&m)[0] = 1;
                bytes(&m)[page + 7] = 2;
                bytes(&m)[4 * WP - 1] = 3;
                let mut c = m.cow_copy(scan).unwrap();
                assert_eq!(c.size(), Pages(4), "{what}");
                let cb = bytes(&c);
                assert_eq!((cb[0], cb[page + 7], cb[4 * WP - 1]), (1, 2, 3), "{what}");
                assert!(cb[1..page].iter().all(|&x| x == 0), "{what}");
                cb[0] = 10;
                bytes(&m)[page + 7] = 20;
                assert_eq!(bytes(&m)[0], 1, "{what}: the parent keeps its byte");
                assert_eq!(bytes(&c)[page + 7], 2, "{what}: the child keeps its byte");
                // A second fork sees the parent's writes, not the child's.
                let d = m.cow_copy(scan).unwrap();
                let db = bytes(&d);
                assert_eq!((db[0], db[page + 7], db[4 * WP - 1]), (1, 20, 3), "{what}");
                // The child forks too.
                let e = c.cow_copy(scan).unwrap();
                assert_eq!((bytes(&e)[0], bytes(&e)[page + 7]), (10, 2), "{what}");
                bytes(&e)[0] = 11;
                assert_eq!(
                    (bytes(&m)[0], bytes(&c)[0], bytes(&d)[0]),
                    (1, 10, 1),
                    "{what}"
                );
                // Fork 1 makes one layer; fork 2 adds the written page as a
                // second one with pagemap, or flattens again without.
                let expected = if scan == DirtyScan::Auto && SCANS_DIRTY {
                    (3, 2)
                } else {
                    (1, 1)
                };
                assert_eq!(m.layers(), Some(expected), "{what}");
                assert_eq!(m.backing(), MemoryBacking::Object, "{what}");
            }
        }
    }
}

#[test]
fn cow_fork_keeps_shared_segments_and_copies_private_ones() {
    for scan in SCANS {
        for backing in BACKINGS {
            let what = format!("{scan:?} {backing:?}");
            let mut m = memory(4, 8, MemoryStyle::Static, backing);
            let shared = Arc::new(MemObject::new(WP).unwrap());
            let private = filled_object(WP, 3);
            m.map_object(WP as u64, WP as u64, shared.clone(), 0, Sharing::Shared)
                .unwrap();
            m.map_object(
                2 * WP as u64,
                WP as u64,
                private.clone(),
                0,
                Sharing::Private,
            )
            .unwrap();
            bytes(&m)[7] = 1;
            bytes(&m)[2 * WP] = 2;
            let c = m.cow_copy(scan).unwrap();
            let cb = bytes(&c);
            assert_eq!((cb[7], cb[2 * WP], cb[2 * WP + 1]), (1, 2, 3), "{what}");
            cb[WP] = 6;
            assert_eq!(bytes(&m)[WP], 6, "{what}: the shared segment stays shared");
            bytes(&m)[WP + 1] = 7;
            assert_eq!(bytes(&c)[WP + 1], 7, "{what}: both ways");
            cb[2 * WP] = 9;
            assert_eq!(
                bytes(&m)[2 * WP],
                2,
                "{what}: the private segment is copied"
            );
            assert_eq!(object_bytes(&private, 0, 1), [3], "{what}");
            let (found, offset, sharing) = c.object_at(WP as u64 + 1).unwrap();
            assert!(Arc::ptr_eq(&found, &shared), "{what}");
            assert_eq!((offset, sharing), (1, Sharing::Shared), "{what}");
        }
    }
}

#[test]
fn grow_after_cow_fork_keeps_the_bytes() {
    for scan in SCANS {
        for style in STYLES {
            for backing in BACKINGS {
                let what = format!("{scan:?} {style:?} {backing:?}");
                let mut m = memory(2, 16, style, backing);
                let shared = Arc::new(MemObject::new(WP).unwrap());
                m.map_object(WP as u64, WP as u64, shared.clone(), 0, Sharing::Shared)
                    .unwrap();
                bytes(&m)[5] = 1;
                let mut c = m.cow_copy(scan).unwrap();
                bytes(&m)[6] = 2;
                bytes(&c)[5] = 9;
                m.grow(Pages(6)).unwrap();
                let b = bytes(&m);
                assert_eq!((b[5], b[6]), (1, 2), "{what}");
                assert!(
                    b[2 * WP..].iter().all(|&x| x == 0),
                    "{what}: new pages are zero"
                );
                b[WP] = 7;
                assert_eq!(object_bytes(&shared, 0, 1), [7], "{what}: still shared");
                b[8 * WP - 1] = 4;
                c.grow(Pages(2)).unwrap();
                let cb = bytes(&c);
                assert_eq!((cb[5], cb[6], cb[WP]), (9, 0, 7), "{what}");
                assert!(cb[2 * WP..].iter().all(|&x| x == 0), "{what}");
                let d = m.cow_copy(scan).unwrap();
                let db = bytes(&d);
                assert_eq!((db[5], db[6], db[8 * WP - 1]), (1, 2, 4), "{what}");
            }
        }
    }
}

#[test]
fn unmap_after_cow_fork_gives_zero_pages() {
    for backing in BACKINGS {
        let mut m = memory(4, 8, MemoryStyle::Static, backing);
        let object = filled_object(2 * WP, 7);
        m.map_object(WP as u64, 2 * WP as u64, object.clone(), 0, Sharing::Shared)
            .unwrap();
        bytes(&m)[0] = 3;
        let mut c = m.cow_copy(DirtyScan::Auto).unwrap();
        c.unmap_object(WP as u64, WP as u64).unwrap();
        let cb = bytes(&c);
        assert!(cb[WP..2 * WP].iter().all(|&x| x == 0), "{backing:?}");
        assert_eq!((cb[0], cb[2 * WP]), (3, 7), "{backing:?}");
        assert!(c.object_at(WP as u64).is_none(), "{backing:?}");
        cb[WP] = 5;
        assert_eq!(
            bytes(&m)[WP],
            7,
            "{backing:?}: the parent keeps its mapping"
        );
        assert_eq!(object_bytes(&object, 0, 1), [7]);
        let d = c.cow_copy(DirtyScan::Auto).unwrap();
        let db = bytes(&d);
        assert_eq!((db[0], db[WP], db[2 * WP]), (3, 5, 7), "{backing:?}");
    }
}

#[test]
fn layers_stay_bounded_over_many_forks() {
    let page = region::page::size();
    let rounds = 3 * MAX_LAYERS;
    let mut m = memory(16, 16, dynamic(), MemoryBacking::Anonymous);
    let mut children = Vec::new();
    for round in 0..rounds {
        bytes(&m)[round * page] = round as u8 + 1;
        children.push(m.cow_copy(DirtyScan::Auto).unwrap());
        let (runs, objects) = m.layers().unwrap();
        assert!(
            objects <= MAX_LAYERS && runs <= MAX_RUNS,
            "round {round}: {runs} runs, {objects} objects"
        );
    }
    for (round, c) in children.iter().enumerate() {
        for r in 0..rounds {
            let expected = if r <= round { r as u8 + 1 } else { 0 };
            assert_eq!(bytes(c)[r * page], expected, "child {round}, page {r}");
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn many_dirty_runs_flatten() {
    let page = region::page::size();
    let pages = MAX_RUNS + 2;
    let wasm_pages = (2 * pages * page).div_ceil(WP) as u32;
    let mut m = memory(wasm_pages, wasm_pages, dynamic(), MemoryBacking::Anonymous);
    let _c = m.cow_copy(DirtyScan::Auto).unwrap();
    assert_eq!(m.layers(), Some((1, 1)));
    for i in 0..pages {
        bytes(&m)[2 * i * page] = 1;
    }
    let d = m.cow_copy(DirtyScan::Auto).unwrap();
    assert_eq!(m.layers(), Some((1, 1)), "too many runs: one object again");
    assert_eq!(bytes(&d)[2 * (pages - 1) * page], 1);
    assert_eq!(bytes(&d)[page], 0);
}

/// The gate for programs that never fork: their memory stays anonymous
/// pages, with no object behind it.
#[test]
fn memory_stays_anonymous_until_a_cow_fork() {
    for style in STYLES {
        let mut m = memory(2, 16, style, MemoryBacking::Anonymous);
        bytes(&m)[0] = 1;
        m.grow(Pages(4)).unwrap();
        let c = m.copy().unwrap();
        for x in [&m, &c] {
            assert_eq!(x.backing(), MemoryBacking::Anonymous, "{style:?}");
            assert!(x.layers().is_none(), "{style:?}");
            assert!(x.object_at(0).is_none(), "{style:?}");
        }
        let _child = m.cow_copy(DirtyScan::Auto).unwrap();
        assert!(m.layers().is_some(), "{style:?}");
        // An eager copy of a layered memory is anonymous again.
        let e = m.copy().unwrap();
        assert!(e.layers().is_none(), "{style:?}");
        assert_eq!(bytes(&e)[0], 1, "{style:?}");
    }
}

#[test]
fn shared_memory_forks_copy_on_write() {
    for backing in BACKINGS {
        let m = VMSharedMemory::new_with_backing(
            &MemoryType::new(2, Some(4), true),
            &MemoryStyle::Static,
            backing,
        )
        .unwrap();
        let view = m.clone();
        bytes(&m)[3] = 1;
        let c = m.copy_on_write(DirtyScan::Auto).unwrap();
        let c: &dyn LinearMemory = c.as_ref();
        assert_eq!(bytes(c)[3], 1, "{backing:?}");
        bytes(c)[3] = 2;
        assert_eq!(bytes(&view)[3], 1, "{backing:?}: the parent keeps its byte");
        bytes(&view)[4] = 5;
        assert_eq!(
            bytes(&m)[4],
            5,
            "{backing:?}: clones still share the parent"
        );
        assert_eq!(bytes(c)[4], 0, "{backing:?}");
    }
}

/// Not a check: what a fork costs, eager and copy-on-write, and what the
/// first write after it costs. Run with `--ignored --nocapture`.
#[test]
#[ignore]
#[allow(clippy::print_stdout)]
fn bench_cow_fork() {
    let page = region::page::size();
    for pages in [4096u32, 16384] {
        let mut m = memory(pages, pages, MemoryStyle::Static, MemoryBacking::Anonymous);
        bytes(&m).iter_mut().step_by(page).for_each(|x| *x = 1);
        let t = Instant::now();
        let eager = m.copy().unwrap();
        let eager_t = t.elapsed();
        drop(eager);
        let t = Instant::now();
        let first = m.cow_copy(DirtyScan::Auto).unwrap();
        let first_t = t.elapsed();
        bytes(&m).iter_mut().step_by(64 * page).for_each(|x| *x = 2);
        let t = Instant::now();
        let second = m.cow_copy(DirtyScan::Auto).unwrap();
        let second_t = t.elapsed();
        let t = Instant::now();
        bytes(&m).iter_mut().step_by(page).for_each(|x| *x = 3);
        let write_t = t.elapsed();
        drop((first, second));
        println!(
            "BENCH | cow | {} MiB | eager copy {:?} | cow fork 1 {:?} | cow fork 2 (1/64 dirty) {:?} | write every page after {:?} | layers {:?}",
            pages as usize * WP / (1 << 20),
            eager_t,
            first_t,
            second_t,
            write_t,
            m.layers()
        );
    }
}

/// Not a check: the cost of first touches and of a moving grow, per
/// backing. Run with `--ignored --nocapture`.
#[test]
#[ignore]
#[allow(clippy::print_stdout)]
fn bench_fault_and_grow() {
    let mib = |pages: u32| pages as usize * WP / (1 << 20);
    for backing in BACKINGS {
        for pages in [4096u32, 16384] {
            let m = memory(pages, pages, MemoryStyle::Static, backing);
            let b = bytes(&m);
            let page = region::page::size();
            let t = Instant::now();
            for at in (0..b.len()).step_by(page) {
                b[at] = 1;
            }
            let fault = t.elapsed();
            let t = Instant::now();
            for at in (0..b.len()).step_by(page) {
                b[at] = 2;
            }
            let warm = t.elapsed();
            let mut d = memory(pages / 2, pages, dynamic(), backing);
            bytes(&d).iter_mut().step_by(page).for_each(|x| *x = 1);
            let t = Instant::now();
            d.grow(Pages(pages / 2)).unwrap();
            let grow = t.elapsed();
            let t = Instant::now();
            let c = m.copy().unwrap();
            let copy = t.elapsed();
            drop(c);
            println!(
                "BENCH | {backing:?} | {} MiB | first touch {:?} | warm touch {:?} | moving grow from {} MiB {:?} | copy {:?}",
                mib(pages),
                fault,
                warm,
                mib(pages / 2),
                grow,
                copy
            );
        }
    }
}

/// The lock-free `size` and `vmmemory` of a shared memory follow grow,
/// reset, copies and copy-on-write forks (after wasmerio/wasmer#7254).
#[test]
fn shared_size_and_definition_follow_growth() {
    for backing in BACKINGS {
        let ty = MemoryType::new(1, Some(8), true);
        let mut memory = VMSharedMemory::new_with_backing(&ty, &dynamic(), backing).unwrap();
        let length = |m: &dyn LinearMemory| unsafe { m.vmmemory().as_ref().current_length };
        assert_eq!(memory.size(), Pages(1));
        assert_eq!(length(&memory), WP);

        memory.grow(Pages(1)).unwrap();
        assert_eq!(memory.size(), Pages(2));
        assert_eq!(memory.ty().minimum, Pages(2));
        assert_eq!(length(&memory), 2 * WP);

        let mut copy = memory.copy().unwrap();
        assert_ne!(copy.vmmemory(), memory.vmmemory());
        copy.grow(Pages(1)).unwrap();
        assert_eq!(copy.size(), Pages(3));
        assert_eq!(memory.size(), Pages(2));

        let mut cow = LinearMemory::copy_on_write(&memory, DirtyScan::Auto).unwrap();
        assert_ne!(cow.vmmemory(), memory.vmmemory());
        cow.grow(Pages(2)).unwrap();
        assert_eq!(cow.size(), Pages(4));
        assert_eq!(length(&*cow), 4 * WP);
        assert_eq!(memory.size(), Pages(2));

        memory.reset().unwrap();
        assert_eq!(memory.size(), Pages(0));
        assert_eq!(length(&memory), 0);
        assert_eq!(copy.size(), Pages(3));
        assert_eq!(cow.size(), Pages(4));
    }
}
