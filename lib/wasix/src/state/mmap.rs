//! The engine's table of guest memory mappings (`mmap` and friends).
//!
//! One table per process. A fork copies it with the memory; exec starts
//! with an empty one. The table records what the guest mapped and where
//! the engine may place the next mapping. The bytes themselves live in the
//! linear memory: shared mappings are objects mapped over it, private ones
//! are its own pages.

use std::collections::BTreeMap;

use super::sysv_shm::ShmAttachment;

/// Mappings are placed and sized in whole wasm pages, which are whole host
/// pages on every host (4, 16 and 64 KiB).
pub(crate) const MAP_PAGE: u64 = wasmer_types::WASM_PAGE_SIZE as u64;

/// How a mapping's bytes are held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MapKind {
    /// The process' own pages (`MAP_PRIVATE`); a fork copies them.
    Private,
    /// An object mapped over the range (`MAP_SHARED`); a fork maps the same
    /// object, so parent and child see each other's writes.
    Shared,
}

/// Where a mapping's bytes come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MapSource {
    /// Zero pages (`MAP_ANONYMOUS`, System V segments).
    Anonymous,
    /// A host file, mapped directly: its pages can fault where the file
    /// shrinks, and `msync` writes them back.
    File,
    /// A copy of a file that lives only in the engine, taken at `mmap`
    /// time. Read-only when shared: the file would not see writes.
    Snapshot,
}

/// One mapping, or the part of it that is still mapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Region {
    pub start: u64,
    pub len: u64,
    pub kind: MapKind,
    /// The guest's `PROT_*` bits, as last set by `mmap` or `mprotect`.
    pub prot: u32,
    pub source: MapSource,
}

impl Region {
    pub fn end(&self) -> u64 {
        self.start + self.len
    }
}

/// The mappings of one process.
#[derive(Debug, Default, Clone)]
pub(crate) struct MmapTable {
    /// The mappings by start address: disjoint.
    regions: BTreeMap<u64, Region>,
    /// Ranges the engine grew the memory for and that hold no mapping now:
    /// the next mappings go there first. Start → length, disjoint, merged.
    free: BTreeMap<u64, u64>,
    /// Every range the engine grew the memory for (start → length,
    /// merged); the rest of the memory belongs to the guest's allocator.
    owned: BTreeMap<u64, u64>,
    /// System V attachments by start address (`shmat`): length and the
    /// attachment. One goes when no byte of its range is mapped any more;
    /// a clone of the table (a fork) attaches again.
    attached: BTreeMap<u64, (u64, ShmAttachment)>,
}

impl MmapTable {
    /// Take the first free range of at least `len` bytes (a `MAP_PAGE`
    /// multiple) and return its start, or `None` when the memory must grow.
    pub fn place(&mut self, len: u64) -> Option<u64> {
        let (&start, &free_len) = self.free.iter().find(|&(_, &l)| l >= len)?;
        self.free.remove(&start);
        if free_len > len {
            self.free.insert(start + len, free_len - len);
        }
        Some(start)
    }

    /// The engine grew the memory by `start..start + len` for a mapping:
    /// when that mapping goes, the range becomes free for the next one.
    pub fn grew(&mut self, start: u64, len: u64) {
        merge_into(&mut self.owned, start, len);
    }

    /// The mappings that overlap `start..start + len`, clipped to it.
    pub fn overlapping(&self, start: u64, len: u64) -> Vec<Region> {
        let end = start.saturating_add(len);
        let first = self
            .regions
            .range(..start)
            .next_back()
            .filter(|(_, r)| r.end() > start)
            .map(|(&s, _)| s)
            .unwrap_or(start);
        self.regions
            .range(first..end)
            .map(|(_, r)| clip(r, start, end))
            .collect()
    }

    /// Add a mapping. The caller removed whatever was mapped there first.
    pub fn insert(&mut self, region: Region) {
        debug_assert!(self.overlapping(region.start, region.len).is_empty());
        self.take_free(region.start, region.len);
        self.regions.insert(region.start, region);
    }

    /// Add the mapping of a System V segment, attached by `attachment`.
    pub fn insert_attached(&mut self, region: Region, attachment: ShmAttachment) {
        self.insert(region);
        self.attached.insert(region.start, (region.len, attachment));
    }

    /// The attachment whose mapping starts at `start` and its length
    /// (`shmdt` takes the start address).
    pub fn attachment_at(&self, start: u64) -> Option<(u64, &ShmAttachment)> {
        self.attached.get(&start).map(|(len, a)| (*len, a))
    }

    /// Remove the mappings over `start..start + len` (splitting those that
    /// reach past it) and return the removed pieces. The pieces inside
    /// ranges the engine grew become free again. Attachments with nothing
    /// mapped left detach.
    pub fn remove(&mut self, start: u64, len: u64) -> Vec<Region> {
        let pieces = self.cut(start, len, true);
        let end = start + len;
        let gone: Vec<u64> = self
            .attached
            .range(..end)
            .filter(|&(&s, &(l, _))| s + l > start && !self.is_mapped(s, l))
            .map(|(&s, _)| s)
            .collect();
        for s in gone {
            self.attached.remove(&s);
        }
        pieces
    }

    fn cut(&mut self, start: u64, len: u64, give_back: bool) -> Vec<Region> {
        let end = start + len;
        let pieces = self.overlapping(start, len);
        for piece in &pieces {
            let key = self
                .regions
                .range(..=piece.start)
                .next_back()
                .map(|(&s, _)| s)
                .expect("a piece lies in a region");
            let whole = self.regions.remove(&key).expect("the region exists");
            if whole.start < start {
                self.regions.insert(
                    whole.start,
                    Region {
                        len: start - whole.start,
                        ..whole
                    },
                );
            }
            if whole.end() > end {
                self.regions.insert(
                    end,
                    Region {
                        start: end,
                        len: whole.end() - end,
                        ..whole
                    },
                );
            }
            if give_back {
                self.give_back(piece.start, piece.len);
            }
        }
        pieces
    }

    /// Set the protection of the mapped parts of `start..start + len`.
    pub fn protect(&mut self, start: u64, len: u64, prot: u32) {
        for piece in self.cut(start, len, false) {
            self.regions.insert(piece.start, Region { prot, ..piece });
        }
    }

    /// Whether any mapping overlaps `start..start + len`.
    pub fn is_mapped(&self, start: u64, len: u64) -> bool {
        !self.overlapping(start, len).is_empty()
    }

    /// The parts of `start..start + len` inside ranges the engine grew
    /// become free.
    fn give_back(&mut self, start: u64, len: u64) {
        let end = start + len;
        let owned: Vec<(u64, u64)> = self
            .owned
            .range(..end)
            .filter(|&(&s, &l)| s + l > start)
            .map(|(&s, &l)| (s.max(start), (s + l).min(end)))
            .collect();
        for (s, e) in owned {
            merge_into(&mut self.free, s, e - s);
        }
    }

    /// Take `start..start + len` out of the free list (a `MAP_FIXED`
    /// mapping or a placed one lands there).
    fn take_free(&mut self, start: u64, len: u64) {
        let end = start + len;
        let hits: Vec<(u64, u64)> = self
            .free
            .range(..end)
            .filter(|&(&s, &l)| s + l > start)
            .map(|(&s, &l)| (s, l))
            .collect();
        for (s, l) in hits {
            self.free.remove(&s);
            if s < start {
                self.free.insert(s, start - s);
            }
            if s + l > end {
                self.free.insert(end, s + l - end);
            }
        }
    }
}

/// Insert `start..start + len` into a map of disjoint spans, merging it
/// with its neighbours.
fn merge_into(spans: &mut BTreeMap<u64, u64>, mut start: u64, mut len: u64) {
    if let Some((&s, &l)) = spans.range(..=start).next_back()
        && s + l >= start
    {
        spans.remove(&s);
        len = (start + len).max(s + l) - s;
        start = s;
    }
    while let Some((&s, &l)) = spans.range(start..=start + len).next() {
        spans.remove(&s);
        len = (s + l).max(start + len) - start;
    }
    spans.insert(start, len);
}

fn clip(r: &Region, start: u64, end: u64) -> Region {
    let s = r.start.max(start);
    let e = r.end().min(end);
    Region {
        start: s,
        len: e - s,
        ..*r
    }
}

#[cfg(test)]
#[path = "mmap_test.rs"]
mod tests;
