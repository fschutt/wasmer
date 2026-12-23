use super::*;
use crate::mmap::is_zero;

#[test]
fn own_pages_are_present_or_swapped_and_not_file() {
    assert!(is_own(PM_PRESENT));
    assert!(is_own(PM_SWAP));
    assert!(is_own(PM_PRESENT | 0x1234), "the PFN bits do not matter");
    assert!(!is_own(0), "never touched");
    assert!(!is_own(PM_PRESENT | PM_FILE), "still the object's page");
    assert!(!is_own(PM_FILE), "a file bit alone is not present");
}

#[test]
fn probe_wants_an_own_page_and_an_object_page() {
    assert!(probe_verdict(PM_PRESENT, PM_PRESENT | PM_FILE));
    // A kernel that never sets the file bit would count every page as own:
    // the read page gives it away.
    assert!(!probe_verdict(PM_PRESENT, PM_PRESENT));
    // A kernel that hides the present bit (a pagemap with the bits
    // cleared) tells nothing.
    assert!(!probe_verdict(0, 0));
    // A write that did not make a private copy.
    assert!(!probe_verdict(PM_PRESENT | PM_FILE, PM_PRESENT | PM_FILE));
}

#[test]
fn nonzero_runs_merge_neighbours() {
    let page = 16;
    let mut mem = vec![0u8; 8 * page];
    mem[page] = 1; // page 1
    mem[3 * page - 1] = 1; // page 2, last byte
    mem[5 * page + 3] = 1; // page 5
    let runs = nonzero_runs(&mem, &[(0, 8 * page)], page);
    assert_eq!(runs, vec![(page, 2 * page), (5 * page, page)]);
    // Only inside the ranges.
    let runs = nonzero_runs(&mem, &[(0, page), (4 * page, 2 * page)], page);
    assert_eq!(runs, vec![(5 * page, page)]);
    // A range that ends inside a page.
    let runs = nonzero_runs(&mem, &[(5 * page, 4)], page);
    assert_eq!(runs, vec![(5 * page, 4)]);
}

#[test]
fn zero_check_sees_unaligned_bytes() {
    let mut mem = vec![0u8; 100];
    assert!(is_zero(&mem[3..97]));
    mem[3] = 1;
    assert!(!is_zero(&mem[3..97]));
    mem[3] = 0;
    mem[96] = 1;
    assert!(!is_zero(&mem[3..97]));
    assert!(is_zero(&mem[3..96]));
}

#[test]
fn push_page_merges_only_adjacent() {
    let mut runs = Vec::new();
    push_page(&mut runs, 0, 4);
    push_page(&mut runs, 4, 4);
    push_page(&mut runs, 12, 4);
    assert_eq!(runs, vec![(0, 8), (12, 4)]);
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn pagemap_works_here_and_finds_written_pages() {
    assert!(pagemap_usable(), "pagemap bit 61 is readable on Linux");
    let page = region::page::size();
    let at = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            4 * page,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    assert_ne!(at, libc::MAP_FAILED);
    let base = at as *mut u8;
    unsafe {
        std::ptr::write_volatile(base.add(page), 1);
        std::ptr::write_volatile(base.add(2 * page), 1);
    }
    let runs = page_runs(base, &[(0, 4 * page)], is_own).unwrap();
    unsafe { libc::munmap(at, 4 * page) };
    assert_eq!(runs, vec![(page, 2 * page)]);
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
#[test]
fn no_pagemap_off_linux() {
    assert!(!pagemap_usable());
    assert!(page_runs(std::ptr::null(), &[], is_own).is_err());
}
