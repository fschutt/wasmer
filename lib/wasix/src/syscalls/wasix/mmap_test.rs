use super::abi::*;
use super::*;

const RW: u32 = PROT_READ | PROT_WRITE;

#[test]
fn anonymous_requests_are_rounded_to_pages() {
    let req = check_map(0, 1, RW, MAP_SHARED | MAP_ANONYMOUS).unwrap();
    assert_eq!(
        req,
        MapRequest {
            kind: MapKind::Shared,
            fixed: None,
            noreplace: false,
            len: MAP_PAGE,
            prot: RW,
            file: false,
        }
    );
    let req = check_map(123, MAP_PAGE + 1, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS).unwrap();
    assert_eq!(
        (req.kind, req.fixed, req.len),
        (MapKind::Private, None, 2 * MAP_PAGE)
    );
}

#[test]
fn fixed_mappings_need_an_aligned_address() {
    let flags = MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED;
    assert_eq!(
        check_map(3 * MAP_PAGE, 1, RW, flags).unwrap().fixed,
        Some(3 * MAP_PAGE)
    );
    assert_eq!(
        check_map(3 * MAP_PAGE + 4096, 1, RW, flags),
        Err(Errno::Inval)
    );
    let req = check_map(0, 1, RW, MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE).unwrap();
    assert_eq!((req.fixed, req.noreplace), (Some(0), true));
}

#[test]
fn bad_requests_are_refused() {
    let anon = MAP_SHARED | MAP_ANONYMOUS;
    assert_eq!(check_map(0, 0, RW, anon), Err(Errno::Inval), "empty");
    assert_eq!(check_map(0, 1, 8, anon), Err(Errno::Inval), "unknown prot");
    assert_eq!(
        check_map(0, 1, RW, MAP_ANONYMOUS),
        Err(Errno::Inval),
        "no type"
    );
    assert!(
        check_map(0, 1, RW, MAP_SHARED).unwrap().file,
        "a file mapping"
    );
    assert_eq!(
        check_map(0, u64::MAX, RW, anon),
        Err(Errno::Nomem),
        "too long"
    );
    assert_eq!(
        check_map(0, 1, RW, MAP_SHARED_VALIDATE | MAP_ANONYMOUS | 0x40),
        Err(Errno::Notsup),
        "MAP_SHARED_VALIDATE with an unknown flag"
    );
    assert!(
        check_map(0, 1, RW, MAP_SHARED | MAP_ANONYMOUS | 0x40).is_ok(),
        "ignored without it"
    );
    assert!(check_map(0, 1, RW, anon | MAP_NORESERVE | MAP_POPULATE).is_ok());
}

#[test]
fn ranges_need_an_aligned_start() {
    assert_eq!(check_range(MAP_PAGE, 1), Ok(MAP_PAGE));
    assert_eq!(check_range(MAP_PAGE, 0), Ok(0));
    assert_eq!(check_range(1, MAP_PAGE), Err(Errno::Inval));
    assert_eq!(check_range(0, u64::MAX), Err(Errno::Nomem));
}

#[test]
fn advice_is_sorted() {
    assert_eq!(check_advice(MADV_DONTNEED), Ok(Advice::Discard));
    for hint in [
        MADV_NORMAL,
        MADV_WILLNEED,
        MADV_FREE,
        MADV_HUGEPAGE,
        MADV_DONTFORK,
    ] {
        assert_eq!(check_advice(hint), Ok(Advice::Hint), "{hint}");
    }
    assert_eq!(
        check_advice(9),
        Err(Errno::Inval),
        "MADV_REMOVE is not supported yet"
    );
    assert_eq!(check_advice(1000), Err(Errno::Inval));
}

#[test]
fn host_files_are_mapped_themselves() {
    for kind in [MapKind::Shared, MapKind::Private] {
        assert_eq!(
            plan_file_map(kind, RW, 2 * MAP_PAGE, true, true, true),
            Ok(FilePlan::Host)
        );
    }
    assert_eq!(
        plan_file_map(MapKind::Shared, RW, 4096, true, true, true),
        Err(Errno::Inval),
        "the offset is not a 64 KiB page"
    );
    assert_eq!(
        plan_file_map(MapKind::Private, PROT_READ, 0, false, true, true),
        Err(Errno::Access),
        "not readable"
    );
    assert_eq!(
        plan_file_map(MapKind::Shared, RW, 0, true, false, true),
        Err(Errno::Access),
        "shared and writable needs a writable descriptor"
    );
    assert_eq!(
        plan_file_map(MapKind::Private, RW, 0, true, false, true),
        Ok(FilePlan::Host),
        "private writes stay in the process"
    );
}

#[test]
fn engine_files_are_copied_unless_shared_and_writable() {
    assert_eq!(
        plan_file_map(MapKind::Private, RW, 0, true, true, false),
        Ok(FilePlan::Snapshot)
    );
    assert_eq!(
        plan_file_map(MapKind::Shared, PROT_READ, 0, true, true, false),
        Ok(FilePlan::Snapshot)
    );
    assert_eq!(
        plan_file_map(MapKind::Shared, RW, 0, true, true, false),
        Err(Errno::Nodev)
    );
}

#[test]
fn a_shared_snapshot_cannot_become_writable() {
    let r = |kind, source| Region {
        start: 0,
        len: MAP_PAGE,
        kind,
        prot: PROT_READ,
        source,
    };
    let snap = [r(MapKind::Shared, MapSource::Snapshot)];
    assert_eq!(check_protect(&snap, RW), Err(Errno::Access));
    assert_eq!(check_protect(&snap, PROT_READ), Ok(()));
    let private = [r(MapKind::Private, MapSource::Snapshot)];
    assert_eq!(check_protect(&private, RW), Ok(()));
    let file = [r(MapKind::Shared, MapSource::File)];
    assert_eq!(check_protect(&file, RW), Ok(()));
}

#[test]
fn a_range_ends_at_an_address() {
    let high = u64::MAX - MAP_PAGE + 1;
    assert_eq!(check_range(MAP_PAGE, 1), Ok(MAP_PAGE));
    assert_eq!(check_range(high, 2 * MAP_PAGE), Err(Errno::Nomem));
    assert_eq!(check_range(high, MAP_PAGE), Err(Errno::Nomem));
    for fixed in [MAP_FIXED, MAP_FIXED_NOREPLACE] {
        let flags = MAP_SHARED | MAP_ANONYMOUS | fixed;
        assert_eq!(check_map(high, MAP_PAGE, RW, flags), Err(Errno::Nomem));
    }
    // the table of mappings stands it too
    assert!(!MmapTable::default().is_mapped(high, 2 * MAP_PAGE));
}

/// Also a file that was mapped privately is gone after `munmap`, and the next
/// mapping there is zero.
#[cfg(unix)]
#[test]
fn unmap_takes_every_kind_of_mapping_out() {
    let mut store = wasmer::Store::default();
    let memory = Memory::new(&mut store, wasmer::MemoryType::new(4, None, false)).unwrap();
    let object = wasmer::MemoryObject::new(MAP_PAGE).unwrap();
    object.write_at(0, &[7; 16]).unwrap();
    for (kind, sharing) in [
        (MapKind::Shared, ObjectSharing::Shared),
        (MapKind::Private, ObjectSharing::Private),
    ] {
        let mut table = MmapTable::default();
        memory
            .map_object(&mut store, MAP_PAGE, MAP_PAGE, &object, 0, sharing)
            .unwrap();
        // The page after it: a private mapping longer than its file.
        memory.view(&store).write(2 * MAP_PAGE, &[5]).unwrap();
        table.insert(Region {
            start: MAP_PAGE,
            len: 2 * MAP_PAGE,
            kind,
            prot: RW,
            source: MapSource::File,
        });
        let read = |store: &wasmer::Store, at| memory.view(store).read_u8(at).unwrap();
        assert_eq!(read(&store, MAP_PAGE), 7);
        unmap_range(&memory, &mut store, &mut table, MAP_PAGE, 2 * MAP_PAGE).unwrap();
        assert_eq!(read(&store, MAP_PAGE), 0, "{kind:?}");
        if kind == MapKind::Private {
            assert_eq!(read(&store, 2 * MAP_PAGE), 0);
        }
        assert!(!table.is_mapped(MAP_PAGE, 2 * MAP_PAGE));
    }
}
