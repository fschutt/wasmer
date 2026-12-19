use super::*;

const WHO: Caller = Caller {
    pid: 7,
    uid: 0,
    gid: 0,
    now: 1_000,
};

fn limits(max_segments: usize, max_segment_bytes: u64, max_total_bytes: u64) -> ShmLimits {
    ShmLimits {
        max_segments,
        max_segment_bytes,
        max_total_bytes,
    }
}

#[test]
fn keys_create_find_and_refuse() {
    let shm = SysvShm::new(ShmLimits::default());
    assert_eq!(shm.get(42, 100, 0o600, WHO), Err(Errno::Noent));
    let id = shm.get(42, 100, IPC_CREAT | 0o600, WHO).unwrap();
    assert_eq!(shm.get(42, 100, 0, WHO), Ok(id));
    assert_eq!(shm.get(42, 50, IPC_CREAT, WHO), Ok(id));
    assert_eq!(
        shm.get(42, 101, 0, WHO),
        Err(Errno::Inval),
        "bigger than the segment"
    );
    assert_eq!(
        shm.get(42, 100, IPC_CREAT | IPC_EXCL, WHO),
        Err(Errno::Exist)
    );
    let (seg, meta) = shm.stat(id).unwrap();
    assert_eq!((seg.key, seg.size, seg.mapped_len()), (42, 100, MAP_PAGE));
    assert_eq!(
        (meta.mode, meta.cpid, meta.ctime, meta.nattch),
        (0o600, 7, 1_000, 0)
    );
}

#[test]
fn private_keys_always_make_a_new_segment() {
    let shm = SysvShm::new(ShmLimits::default());
    let a = shm.get(IPC_PRIVATE, 10, 0, WHO).unwrap();
    let b = shm.get(IPC_PRIVATE, 10, 0, WHO).unwrap();
    assert_ne!(a, b);
    assert_eq!(shm.len(), 2);
}

#[test]
fn the_segment_count_limit_gives_nospc() {
    let shm = SysvShm::new(limits(2, 1 << 20, 1 << 30));
    shm.get(IPC_PRIVATE, 1, 0, WHO).unwrap();
    shm.get(IPC_PRIVATE, 1, 0, WHO).unwrap();
    assert_eq!(shm.get(IPC_PRIVATE, 1, 0, WHO), Err(Errno::Nospc));
}

#[test]
fn the_segment_size_limit_gives_inval() {
    let shm = SysvShm::new(limits(16, 2 * MAP_PAGE, 1 << 30));
    assert!(shm.get(IPC_PRIVATE, 2 * MAP_PAGE, 0, WHO).is_ok());
    assert_eq!(
        shm.get(IPC_PRIVATE, 2 * MAP_PAGE + 1, 0, WHO),
        Err(Errno::Inval)
    );
    assert_eq!(shm.get(IPC_PRIVATE, 0, 0, WHO), Err(Errno::Inval));
}

#[test]
fn the_total_size_limit_gives_nomem() {
    let shm = SysvShm::new(limits(16, 1 << 30, 3 * MAP_PAGE));
    shm.get(IPC_PRIVATE, 2 * MAP_PAGE, 0, WHO).unwrap();
    // Sizes count in whole pages: one byte more takes a page.
    assert_eq!(
        shm.get(IPC_PRIVATE, MAP_PAGE + 1, 0, WHO),
        Err(Errno::Nomem)
    );
    assert!(shm.get(IPC_PRIVATE, MAP_PAGE, 0, WHO).is_ok());
}

#[test]
fn attachments_count_through_clone_and_drop() {
    let shm = SysvShm::new(ShmLimits::default());
    let id = shm.get(1, 10, IPC_CREAT, WHO).unwrap();
    let a = shm.attach(id, WHO).unwrap();
    let forked = a.clone();
    assert_eq!(shm.stat(id).unwrap().1.nattch, 2);
    drop(a);
    assert_eq!(shm.stat(id).unwrap().1.nattch, 1);
    forked.detached_by(Caller {
        pid: 9,
        now: 2_000,
        ..WHO
    });
    drop(forked);
    let meta = shm.stat(id).unwrap().1;
    assert_eq!((meta.nattch, meta.lpid, meta.dtime), (0, 9, 2_000));
    assert_eq!(
        shm.len(),
        1,
        "a segment outlives its attachments until IPC_RMID"
    );
}

#[test]
fn remove_frees_with_the_last_attachment() {
    let shm = SysvShm::new(ShmLimits::default());
    let id = shm.get(5, 10, IPC_CREAT, WHO).unwrap();
    let a = shm.attach(id, WHO).unwrap();
    shm.remove(id, WHO).unwrap();
    // The key is gone at once: a new segment can take it.
    let other = shm.get(5, 10, IPC_CREAT, WHO).unwrap();
    assert_ne!(other, id);
    // The removed segment still exists and can be attached again.
    assert!(shm.stat(id).unwrap().1.removed);
    let b = shm.attach(id, WHO).unwrap();
    drop(a);
    assert!(shm.segment(id).is_some());
    drop(b);
    assert!(shm.segment(id).is_none());
    assert_eq!(shm.attach(id, WHO).err(), Some(Errno::Inval));
    // Without attachments IPC_RMID frees at once.
    shm.remove(other, WHO).unwrap();
    assert_eq!(shm.len(), 0);
}

#[test]
fn removed_ids_are_not_reused_at_once() {
    let shm = SysvShm::new(limits(1, 1 << 20, 1 << 30));
    let a = shm.get(IPC_PRIVATE, 1, 0, WHO).unwrap();
    shm.remove(a, WHO).unwrap();
    let b = shm.get(IPC_PRIVATE, 1, 0, WHO).unwrap();
    assert_ne!(a, b, "the same slot gets a new sequence number");
    assert!(shm.segment(a).is_none());
    assert_eq!(shm.stat(a).err(), Some(Errno::Inval));
}

#[test]
fn set_changes_owner_and_mode_bits() {
    let shm = SysvShm::new(ShmLimits::default());
    let id = shm.get(3, 10, IPC_CREAT | 0o600, WHO).unwrap();
    shm.set(id, 5, 6, 0o7640, Caller { now: 3_000, ..WHO })
        .unwrap();
    let meta = shm.stat(id).unwrap().1;
    assert_eq!(
        (meta.uid, meta.gid, meta.mode, meta.ctime),
        (5, 6, 0o640, 3_000)
    );
    assert_eq!(meta.cuid, 0, "the creator stays");
    assert_eq!(shm.set(12345, 0, 0, 0, WHO), Err(Errno::Inval));
}
