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
    assert_eq!(
        check_map(0, 1, RW, MAP_SHARED),
        Err(Errno::Nodev),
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
