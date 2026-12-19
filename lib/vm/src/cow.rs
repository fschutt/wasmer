//! Page scans for the copy-on-write fork.
//!
//! After a fork, a memory maps frozen objects `MAP_PRIVATE`. A page is then
//! either still the object's page (a shmem page-cache page) or this
//! process' own copy, made at its first write (an anonymous page). Linux's
//! `/proc/self/pagemap` tells them apart with bit 61 ("file page or shared
//! anonymous"), which unprivileged processes may read. No soft-dirty bit
//! and no `clear_refs` are needed. Where pagemap is missing or answers
//! otherwise, the fork copies the whole private memory instead
//! ([`crate::DirtyScan::Flatten`]).

/// The page is in memory.
pub(crate) const PM_PRESENT: u64 = 1 << 63;
/// The page is swapped out.
pub(crate) const PM_SWAP: u64 = 1 << 62;
/// The page is a file page or shared anonymous memory.
pub(crate) const PM_FILE: u64 = 1 << 61;

/// A page this process wrote after mapping an object `MAP_PRIVATE` (or a
/// written page of anonymous memory): its own copy, in memory or swapped.
pub(crate) fn is_own(entry: u64) -> bool {
    entry & (PM_PRESENT | PM_SWAP) != 0 && entry & PM_FILE == 0
}

/// What the probe must see: the written page is the process' own, the read
/// page is the object's.
#[cfg_attr(not(any(target_os = "linux", target_os = "android")), allow(dead_code))]
pub(crate) fn probe_verdict(written: u64, read: u64) -> bool {
    is_own(written) && read & PM_PRESENT != 0 && read & PM_FILE != 0
}

/// Whether pagemap tells written pages of a private object mapping apart
/// from the object's pages on this host: map a two-page object
/// `MAP_PRIVATE`, write the first page, read the second, and look.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn pagemap_usable() -> bool {
    let page = region::page::size();
    let Ok(object) = crate::mem_object::MemObject::new(2 * page) else {
        return false;
    };
    if object.write_at(page, &[1]).is_err() {
        return false;
    }
    let at = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            2 * page,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE,
            object.raw_fd(),
            0,
        )
    };
    if at == libc::MAP_FAILED {
        return false;
    }
    let base = at as *mut u8;
    let entries = unsafe {
        std::ptr::write_volatile(base, 7);
        let _ = std::ptr::read_volatile(base.add(page));
        read_entries(base as usize / page, 2)
    };
    unsafe { libc::munmap(at, 2 * page) };
    match entries {
        Ok(e) if e.len() == 2 => probe_verdict(e[0], e[1]),
        _ => false,
    }
}

/// No pagemap off Linux.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub(crate) fn pagemap_usable() -> bool {
    false
}

/// `count` pagemap entries from the page with index `first` on.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn read_entries(first: usize, count: usize) -> std::io::Result<Vec<u64>> {
    use std::os::unix::fs::FileExt;
    let file = std::fs::File::open("/proc/self/pagemap")?;
    let mut bytes = vec![0u8; count * 8];
    file.read_exact_at(&mut bytes, (first * 8) as u64)?;
    Ok(bytes
        .chunks_exact(8)
        .map(|c| u64::from_ne_bytes(c.try_into().unwrap()))
        .collect())
}

/// The runs of host pages inside `ranges` (offsets from `base`, sorted,
/// page-aligned) whose pagemap entry satisfies `pick`. Adjacent pages
/// merge into one run.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn page_runs(
    base: *const u8,
    ranges: &[(usize, usize)],
    pick: fn(u64) -> bool,
) -> std::io::Result<Vec<(usize, usize)>> {
    use std::os::unix::fs::FileExt;
    const CHUNK: usize = 1 << 16; // entries per read: 512 KiB
    let page = region::page::size();
    let file = std::fs::File::open("/proc/self/pagemap")?;
    let mut buf = vec![0u8; CHUNK * 8];
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for &(start, len) in ranges {
        let pages = len / page;
        let first = (base as usize + start) / page;
        let mut done = 0;
        while done < pages {
            let n = (pages - done).min(CHUNK);
            file.read_exact_at(&mut buf[..n * 8], ((first + done) * 8) as u64)?;
            for (i, c) in buf[..n * 8].chunks_exact(8).enumerate() {
                if pick(u64::from_ne_bytes(c.try_into().unwrap())) {
                    push_page(&mut runs, start + (done + i) * page, page);
                }
            }
            done += n;
        }
    }
    Ok(runs)
}

/// No pagemap off Linux.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub(crate) fn page_runs(
    _base: *const u8,
    _ranges: &[(usize, usize)],
    _pick: fn(u64) -> bool,
) -> std::io::Result<Vec<(usize, usize)>> {
    Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
}

/// The runs of host pages inside `ranges` of `mem` that hold a byte other
/// than zero. Reading a page that was never touched maps the shared zero
/// page, so this costs no memory.
pub(crate) fn nonzero_runs(
    mem: &[u8],
    ranges: &[(usize, usize)],
    page: usize,
) -> Vec<(usize, usize)> {
    let mut runs = Vec::new();
    for &(start, len) in ranges {
        let mut at = start;
        while at < start + len {
            let end = (at + page).min(start + len);
            if !is_zero(&mem[at..end]) {
                push_page(&mut runs, at, end - at);
            }
            at = end;
        }
    }
    runs
}

fn is_zero(bytes: &[u8]) -> bool {
    // SAFETY: any bit pattern is a valid u128.
    let (head, mid, tail) = unsafe { bytes.align_to::<u128>() };
    head.iter().all(|&b| b == 0) && mid.iter().all(|&w| w == 0) && tail.iter().all(|&b| b == 0)
}

fn push_page(runs: &mut Vec<(usize, usize)>, start: usize, len: usize) {
    match runs.last_mut() {
        Some((s, l)) if *s + *l == start => *l += len,
        _ => runs.push((start, len)),
    }
}

#[cfg(all(test, unix))]
#[path = "cow_test.rs"]
mod tests;
