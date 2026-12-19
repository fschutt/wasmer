use super::*;

const P: u64 = MAP_PAGE;

fn region(start: u64, len: u64, kind: MapKind) -> Region {
    Region {
        start,
        len,
        kind,
        prot: 3,
        source: MapSource::Anonymous,
    }
}

#[test]
fn nothing_to_place_in_an_empty_table() {
    let mut t = MmapTable::default();
    assert_eq!(t.place(P), None);
    assert!(!t.is_mapped(0, 100 * P));
}

#[test]
fn unmapped_grown_ranges_are_reused_first_fit() {
    let mut t = MmapTable::default();
    t.grew(10 * P, 4 * P);
    t.insert(region(10 * P, 4 * P, MapKind::Shared));
    assert_eq!(t.place(P), None, "all of it is mapped");
    let removed = t.remove(11 * P, 2 * P);
    assert_eq!(removed, vec![region(11 * P, 2 * P, MapKind::Shared)]);
    assert_eq!(t.place(3 * P), None, "the hole is 2 pages");
    assert_eq!(t.place(P), Some(11 * P));
    assert_eq!(t.place(P), Some(12 * P));
    assert_eq!(t.place(P), None);
}

#[test]
fn ranges_the_engine_did_not_grow_never_become_free() {
    let mut t = MmapTable::default();
    // A MAP_FIXED mapping over the guest's own heap.
    t.insert(region(2 * P, 2 * P, MapKind::Private));
    t.remove(2 * P, 2 * P);
    assert_eq!(t.place(P), None);
    // Half inside a grown range, half outside.
    t.grew(8 * P, P);
    t.insert(region(7 * P, 2 * P, MapKind::Private));
    t.remove(7 * P, 2 * P);
    assert_eq!(t.place(2 * P), None, "page 7 is the guest's");
    assert_eq!(t.place(P), Some(8 * P));
}

#[test]
fn remove_splits_and_clips() {
    let mut t = MmapTable::default();
    t.insert(region(0, 4 * P, MapKind::Private));
    t.insert(region(4 * P, 4 * P, MapKind::Shared));
    let removed = t.remove(2 * P, 4 * P);
    assert_eq!(
        removed,
        vec![
            region(2 * P, 2 * P, MapKind::Private),
            region(4 * P, 2 * P, MapKind::Shared)
        ]
    );
    assert_eq!(
        t.overlapping(0, 8 * P),
        vec![
            region(0, 2 * P, MapKind::Private),
            region(6 * P, 2 * P, MapKind::Shared)
        ]
    );
    assert!(t.remove(2 * P, 4 * P).is_empty(), "nothing is left there");
}

#[test]
fn overlapping_finds_a_region_that_starts_before() {
    let mut t = MmapTable::default();
    t.insert(region(0, 8 * P, MapKind::Shared));
    assert_eq!(
        t.overlapping(3 * P, P),
        vec![region(3 * P, P, MapKind::Shared)]
    );
    assert!(t.is_mapped(7 * P, 4 * P));
    assert!(!t.is_mapped(8 * P, 4 * P));
}

#[test]
fn protect_changes_only_the_range() {
    let mut t = MmapTable::default();
    t.grew(0, 4 * P);
    t.insert(region(0, 4 * P, MapKind::Private));
    t.protect(P, P, 1);
    let prots: Vec<(u64, u32)> = t
        .overlapping(0, 4 * P)
        .iter()
        .map(|r| (r.start, r.prot))
        .collect();
    assert_eq!(prots, vec![(0, 3), (P, 1), (2 * P, 3)]);
    assert_eq!(t.place(P), None, "protect frees nothing");
}

#[test]
fn a_fixed_mapping_takes_its_range_out_of_the_free_list() {
    let mut t = MmapTable::default();
    t.grew(0, 4 * P);
    t.insert(region(0, 4 * P, MapKind::Private));
    t.remove(0, 4 * P);
    t.insert(region(P, P, MapKind::Shared));
    assert_eq!(t.place(P), Some(0));
    assert_eq!(t.place(2 * P), Some(2 * P));
    assert_eq!(t.place(P), None);
}

#[test]
fn a_fork_copies_the_table() {
    let mut t = MmapTable::default();
    t.grew(0, 2 * P);
    t.insert(region(0, P, MapKind::Shared));
    let mut child = t.clone();
    child.remove(0, P);
    assert!(t.is_mapped(0, P), "the parent keeps its mapping");
    assert_eq!(child.place(P), Some(0));
    assert_eq!(t.place(P), None);
}

#[test]
fn merge_into_joins_touching_spans() {
    let mut spans = BTreeMap::new();
    merge_into(&mut spans, 0, 2);
    merge_into(&mut spans, 4, 2);
    merge_into(&mut spans, 2, 2);
    assert_eq!(spans.into_iter().collect::<Vec<_>>(), vec![(0, 6)]);
}

#[test]
fn an_attachment_lives_while_any_of_its_range_is_mapped() {
    use super::super::sysv_shm::{Caller, IPC_PRIVATE, SysvShm};
    let who = Caller {
        pid: 1,
        uid: 0,
        gid: 0,
        now: 0,
    };
    let shm = SysvShm::new(Default::default());
    let id = shm.get(IPC_PRIVATE, 2 * P, 0, who).unwrap();
    let nattch = || shm.segment(id).unwrap().meta().nattch;
    let mut t = MmapTable::default();
    t.insert_attached(
        region(4 * P, 2 * P, MapKind::Shared),
        shm.attach(id, who).unwrap(),
    );
    assert_eq!(t.attachment_at(4 * P).map(|(len, _)| len), Some(2 * P));
    assert_eq!(nattch(), 1);
    let fork = t.clone();
    assert_eq!(nattch(), 2, "a clone of the table attaches again");
    t.remove(4 * P, P);
    assert_eq!(nattch(), 2, "half of it is still mapped");
    t.remove(5 * P, P);
    assert_eq!(nattch(), 1);
    assert!(t.attachment_at(4 * P).is_none());
    drop(fork);
    assert_eq!(nattch(), 0);
}
