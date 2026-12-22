use super::*;

#[test]
fn shmid_ds_has_the_abi_layout() {
    assert_eq!(std::mem::size_of::<ShmidDs>(), 72);
    assert_eq!(std::mem::align_of::<ShmidDs>(), 8);
    assert_eq!(std::mem::offset_of!(ShmidDs, segsz), 32);
    assert_eq!(std::mem::offset_of!(ShmidDs, nattch), 64);
}

#[test]
fn address_zero_lets_the_engine_place() {
    assert_eq!(attach_address(0, 0), Ok(None));
    assert_eq!(attach_address(0, SHM_RND), Ok(None));
}

#[test]
fn an_address_must_be_a_page_unless_rounded() {
    assert_eq!(attach_address(MAP_PAGE * 3, 0), Ok(Some(MAP_PAGE * 3)));
    assert_eq!(attach_address(MAP_PAGE * 3 + 8, 0), Err(Errno::Inval));
    assert_eq!(
        attach_address(MAP_PAGE * 3 + 8, SHM_RND),
        Ok(Some(MAP_PAGE * 3))
    );
}

#[test]
fn stat_reports_the_removed_bit_in_the_mode() {
    let meta = ShmMeta {
        mode: 0o600,
        nattch: 2,
        removed: true,
        ..Default::default()
    };
    let ds = ShmidDs::new(7, 100, &meta);
    assert_eq!(ds.mode, 0o1600);
    assert_eq!((ds.key, ds.segsz, ds.nattch), (7, 100, 2));
}
