// This file contains code from external sources.
// Attributions: https://github.com/wasmerio/wasmer/blob/main/docs/ATTRIBUTIONS.md

//! Memory management for linear memories.
//!
//! `Memory` is to WebAssembly linear memories what `Table` is to WebAssembly tables.

#[cfg(unix)]
use crate::cow;
use crate::threadconditions::ThreadConditions;
pub use crate::threadconditions::{NotifyLocation, WaiterError};
use crate::trap::Trap;
use crate::{
    mem_object::{MAX_SEGMENTS, MemObject, MemoryBacking, Segment, Sharing},
    mmap::{Mmap, MmapType, copy_gaps},
    store::MaybeInstanceOwned,
    threadconditions::ExpectedValue,
    vmcontext::VMMemoryDefinition,
};
use more_asserts::assert_ge;
use std::cell::UnsafeCell;
use std::convert::TryInto;
use std::ptr::NonNull;
use std::slice;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use wasmer_types::{Bytes, DirtyScan, MemoryError, MemoryStyle, MemoryType, Pages, WASM_PAGE_SIZE};

// The memory mapped area
#[derive(Debug)]
struct WasmMmap {
    // Our OS allocation of mmap'd memory.
    alloc: Mmap,
    // The current logical size in wasm pages of this linear memory.
    size: Pages,
    /// The owned memory definition used by the generated code
    vm_memory_definition: MaybeInstanceOwned<VMMemoryDefinition>,
    /// The bytes of the reservation that guest offsets can reach (the
    /// reservation without the offset guard).
    bound: usize,
    /// What holds the bytes that no segment covers.
    private: Private,
    /// Objects mapped over parts of the memory (sorted by start, disjoint,
    /// inside the current size).
    segments: Vec<Segment>,
    /// Whether pagemap finds the written pages on this host: probed at the
    /// first fork that wants it, then kept (and inherited by copies).
    scan: Option<bool>,
    /// An object whose pages can fault was mapped into this memory once: one
    /// that may shrink (a host file), or one that is read-only; or it is
    /// expected (`expect_faults`). So the engine copies this memory's bytes
    /// with `guarded_copy`. Kept for good, and by copies.
    may_fault: AtomicBool,
}

/// What holds the private bytes of a memory (the bytes no segment covers).
#[derive(Debug)]
enum Private {
    /// Anonymous pages of the reservation (the default).
    Anonymous,
    /// The reservation maps a host file (`new_with_file`); copied eagerly
    /// on fork, as before.
    HostFile,
    /// One object of this memory alone, mapped `MAP_SHARED` over
    /// `[0, bound)` ([`MemoryBacking::Object`]).
    Object(Arc<MemObject>),
    /// After a copy-on-write fork: runs covering `[0, bound)` that map
    /// frozen objects `MAP_PRIVATE` (other memories may map them too), or
    /// anonymous zero pages. The pages this memory wrote since are its own
    /// anonymous copies; the next fork moves them into a new object.
    Layered(Vec<Run>),
}

/// A piece of a layered memory: `[start, start + len)` maps `source` (an
/// object and the offset of `start` in it) `MAP_PRIVATE`, or anonymous zero
/// pages for `None`.
#[derive(Debug, Clone)]
struct Run {
    start: usize,
    len: usize,
    source: Option<(Arc<MemObject>, usize)>,
}

/// A layered memory flattens into one new object before it would map more
/// than this many objects or runs (each run is at least one host mapping).
pub(crate) const MAX_LAYERS: usize = 4;
pub(crate) const MAX_RUNS: usize = 4096;

/// # SAFETY: Not safe by rust standards, since guest code may do weird things
/// with its memory. However, this is still safe to send across threads as
/// far as the WASM spec is concerned.
unsafe impl Send for WasmMmap {}
/// # SAFETY: see above.
unsafe impl Sync for WasmMmap {}

impl WasmMmap {
    fn get_vm_memory_definition(&self) -> NonNull<VMMemoryDefinition> {
        self.vm_memory_definition.as_ptr()
    }

    fn size(&self) -> Pages {
        unsafe {
            let md_ptr = self.get_vm_memory_definition();
            let md = md_ptr.as_ref();
            Bytes::from(md.current_length).try_into().unwrap()
        }
    }

    fn grow(&mut self, delta: Pages, conf: VMMemoryConfig) -> Result<Pages, MemoryError> {
        // Optimization of memory.grow 0 calls.
        if delta.0 == 0 {
            return Ok(self.size);
        }

        let new_pages = self
            .size
            .checked_add(delta)
            .ok_or(MemoryError::CouldNotGrow {
                current: self.size,
                attempted_delta: delta,
            })?;
        let prev_pages = self.size;

        if let Some(maximum) = conf.maximum
            && new_pages > maximum
        {
            return Err(MemoryError::CouldNotGrow {
                current: self.size,
                attempted_delta: delta,
            });
        }

        // Wasm linear memories are never allowed to grow beyond what is
        // indexable. If the memory has no maximum, enforce the greatest
        // limit here.
        if new_pages > Pages::max_value() {
            // Linear memory size would exceed the index range.
            return Err(MemoryError::CouldNotGrow {
                current: self.size,
                attempted_delta: delta,
            });
        }

        let delta_bytes = delta.bytes().0;
        let prev_bytes = prev_pages.bytes().0;
        let new_bytes = new_pages.bytes().0;

        if new_bytes > self.alloc.len() - conf.offset_guard_size {
            // If the new size is within the declared maximum, but needs more memory than we
            // have on hand, it's a dynamic heap and it can move.
            let guard_bytes = conf.offset_guard_size;
            let request_bytes =
                new_bytes
                    .checked_add(guard_bytes)
                    .ok_or_else(|| MemoryError::CouldNotGrow {
                        current: new_pages,
                        attempted_delta: Bytes(guard_bytes).try_into().unwrap(),
                    })?;

            let mut new_mmap =
                Mmap::accessible_reserved(new_bytes, request_bytes, None, MmapType::Private, true)
                    .map_err(MemoryError::Region)?;

            let copy_len = self.alloc.len() - conf.offset_guard_size;
            if matches!(self.private, Private::Layered(_)) {
                // Move the pages written since the last fork into a layer,
                // then map the layers again, with zero pages past the end.
                self.checkpoint()?;
                if let Private::Layered(runs) = &mut self.private {
                    runs.push(Run {
                        start: self.bound,
                        len: new_bytes - self.bound,
                        source: None,
                    });
                }
            }
            match &self.private {
                // The bytes live in the object: map it again, nothing to copy.
                Private::Object(base) => {
                    if base.len() < new_bytes {
                        base.set_len(new_bytes).map_err(MemoryError::Region)?;
                    }
                    Self::map_base(&mut new_mmap, base, new_bytes, new_bytes)?;
                }
                Private::Layered(runs) => {
                    map_runs(&mut new_mmap, runs, &gaps_of(&self.segments, 0, new_bytes))?;
                    new_mmap
                        .make_accessible(0, new_bytes)
                        .map_err(MemoryError::Region)?;
                }
                Private::Anonymous | Private::HostFile => copy_gaps(
                    &self.alloc.as_slice()[..copy_len],
                    &mut new_mmap.as_mut_slice()[..copy_len],
                    &self.segment_spans(),
                ),
            }
            // The base moves: the segments follow it. A copy-on-write
            // segment keeps the bytes this memory wrote into it.
            for s in &self.segments {
                Self::map_segment(&mut new_mmap, s)?;
                if s.sharing == Sharing::Private {
                    copy_private_segment(&self.alloc, &mut new_mmap, s);
                }
            }

            self.alloc = new_mmap;
            self.bound = new_bytes;
        } else if delta_bytes > 0 {
            // Make the newly allocated pages accessible.
            self.alloc
                .make_accessible(prev_bytes, delta_bytes)
                .map_err(MemoryError::Region)?;
        }

        self.size = new_pages;

        // update memory definition
        unsafe {
            let mut md_ptr = self.vm_memory_definition.as_ptr();
            let md = md_ptr.as_mut();
            md.current_length = new_pages.bytes().0;
            md.base = self.alloc.as_mut_ptr() as _;
        }

        Ok(prev_pages)
    }

    /// Grows the memory to at least a minimum size. If the memory is already big enough
    /// for the min size then this function does nothing
    fn grow_at_least(&mut self, min_size: u64, conf: VMMemoryConfig) -> Result<(), MemoryError> {
        let cur_size = self.size.bytes().0 as u64;
        if cur_size < min_size {
            let growth = min_size - cur_size;
            let growth_pages = ((growth - 1) / WASM_PAGE_SIZE as u64) + 1;
            self.grow(Pages(growth_pages as u32), conf)?;
        }

        Ok(())
    }

    /// Resets the memory down to a zero size
    fn reset(&mut self) -> Result<(), MemoryError> {
        if let (Some(first), Some(last)) = (self.segments.first(), self.segments.last()) {
            let (start, end) = (first.start, last.end());
            self.unmap_object(start as u64, (end - start) as u64)?;
        }
        self.size.0 = 0;
        // update memory definition
        unsafe {
            let mut md_ptr = self.vm_memory_definition.as_ptr();
            let md = md_ptr.as_mut();
            md.current_length = 0;
        }
        Ok(())
    }

    /// Copies the memory (an eager copy of the private bytes).
    ///
    /// Shared segments are not copied: the copy maps the same objects at
    /// the same offsets, so they stay shared. Copy-on-write segments are
    /// copied into the copy's own private memory. With an object backing
    /// the copy gets a new object of its own.
    pub fn copy(&self) -> Result<Self, MemoryError> {
        let mem_length = self.size.bytes().0;
        let mut alloc = self
            .alloc
            .reserve_like(Some(mem_length))
            .map_err(MemoryError::Generic)?;
        let accessible = alloc.as_slice_accessible().len();
        let private = match &self.private {
            Private::Object(own) => {
                let object = Arc::new(MemObject::new(own.len()).map_err(MemoryError::Region)?);
                Self::map_base(&mut alloc, &object, self.bound, accessible)?;
                Private::Object(object)
            }
            _ => Private::Anonymous,
        };
        // Shared segments map the same objects. A private segment of an
        // object that may shrink (a `MAP_PRIVATE` file) maps the file
        // privately again and gets the bytes this memory wrote over it:
        // its pages can fault, so the plain copy below must not read them.
        let segments: Vec<Segment> = self
            .segments
            .iter()
            .filter(|s| s.sharing == Sharing::Shared || s.object.may_shrink())
            .cloned()
            .collect();
        let spans: Vec<(usize, usize)> = segments.iter().map(|s| (s.start, s.len)).collect();
        copy_gaps(
            self.alloc.as_slice_arbitary(accessible),
            alloc.as_mut_slice_arbitrary(accessible),
            &spans,
        );
        for s in &segments {
            Self::map_segment(&mut alloc, s)?;
            if s.sharing == Sharing::Private {
                copy_private_segment(&self.alloc, &mut alloc, s);
            }
        }
        let base_ptr = alloc.as_mut_ptr();
        Ok(Self {
            vm_memory_definition: MaybeInstanceOwned::Host(Box::new(UnsafeCell::new(
                VMMemoryDefinition {
                    base: base_ptr,
                    current_length: mem_length,
                },
            ))),
            alloc,
            size: self.size,
            bound: self.bound,
            private,
            segments,
            scan: self.scan,
            may_fault: AtomicBool::new(self.may_fault()),
        })
    }

    fn may_fault(&self) -> bool {
        self.may_fault.load(Ordering::Relaxed)
    }

    fn expect_faults(&self) {
        self.may_fault
            .fetch_or(crate::guarded_copy::SUPPORTED, Ordering::Relaxed);
    }

    fn backing(&self) -> MemoryBacking {
        match self.private {
            Private::Object(_) | Private::Layered(_) => MemoryBacking::Object,
            Private::Anonymous | Private::HostFile => MemoryBacking::Anonymous,
        }
    }

    fn segment_spans(&self) -> Vec<(usize, usize)> {
        self.segments.iter().map(|s| (s.start, s.len)).collect()
    }

    /// Map `object` over `[0, bound)` of `alloc`, `MAP_SHARED`; the first
    /// `accessible` bytes read-write, the rest `PROT_NONE`.
    #[cfg(unix)]
    fn map_base(
        alloc: &mut Mmap,
        object: &MemObject,
        bound: usize,
        accessible: usize,
    ) -> Result<(), MemoryError> {
        if bound == 0 {
            return Ok(());
        }
        alloc
            .map_object_fixed(0, bound, object, 0, Sharing::Shared, false)
            .map_err(MemoryError::Region)?;
        if accessible > 0 {
            alloc
                .make_accessible(0, accessible)
                .map_err(MemoryError::Region)?;
        }
        Ok(())
    }

    #[cfg(not(unix))]
    fn map_base(
        _alloc: &mut Mmap,
        _object: &MemObject,
        _bound: usize,
        _accessible: usize,
    ) -> Result<(), MemoryError> {
        unreachable!("an object backing needs a Unix host")
    }

    #[cfg(unix)]
    fn map_segment(alloc: &mut Mmap, s: &Segment) -> Result<(), MemoryError> {
        alloc
            .map_object_fixed(s.start, s.len, &s.object, s.object_offset, s.sharing, true)
            .map_err(MemoryError::Region)
    }

    #[cfg(not(unix))]
    fn map_segment(_alloc: &mut Mmap, _s: &Segment) -> Result<(), MemoryError> {
        unreachable!("segments need a Unix host")
    }

    /// Check that `start..start + len` is a non-empty run of whole host
    /// pages inside the current memory size.
    fn check_page_range(&self, start: u64, len: u64) -> Result<(usize, usize), MemoryError> {
        let invalid = |reason: String| MemoryError::InvalidMemory { reason };
        let page = region::page::size() as u64;
        if len == 0 || start % page != 0 || len % page != 0 {
            return Err(invalid(format!(
                "the range {start:#x}+{len:#x} is not a run of whole host pages ({page:#x} bytes)"
            )));
        }
        let size = self.size.bytes().0 as u64;
        if start.checked_add(len).is_none_or(|end| end > size) {
            return Err(invalid(format!(
                "the range {start:#x}+{len:#x} is beyond the memory size {size:#x}"
            )));
        }
        Ok((start as usize, len as usize))
    }

    /// Take `start..end` out of the segment list, splitting segments that
    /// reach past it. Returns the pieces that were cut (no host call).
    #[cfg(unix)]
    fn cut_segments(&mut self, start: usize, end: usize) -> Vec<(usize, usize)> {
        let mut cut = Vec::new();
        let mut at = self.segments.partition_point(|s| s.end() <= start);
        while at < self.segments.len() && self.segments[at].start < end {
            let s = self.segments.remove(at);
            let (cut_start, cut_end) = (s.start.max(start), s.end().min(end));
            cut.push((cut_start, cut_end - cut_start));
            if s.start < cut_start {
                self.segments.insert(
                    at,
                    Segment {
                        len: cut_start - s.start,
                        ..s.clone()
                    },
                );
                at += 1;
            }
            if cut_end < s.end() {
                self.segments.insert(
                    at,
                    Segment {
                        start: cut_end,
                        len: s.end() - cut_end,
                        object_offset: s.object_offset + (cut_end - s.start),
                        object: s.object.clone(),
                        sharing: s.sharing,
                    },
                );
                at += 1;
            }
        }
        cut
    }

    /// How many segments the memory holds once one is mapped over
    /// `start..end`: the segments inside the range go, a segment reaching
    /// over either edge splits.
    #[cfg(unix)]
    fn segments_after_map(&self, start: usize, end: usize) -> usize {
        let first = self.segments.partition_point(|s| s.end() <= start);
        let last = self.segments.partition_point(|s| s.start < end);
        let overlapping = &self.segments[first..last.max(first)];
        let splits = overlapping.first().is_some_and(|s| s.start < start) as usize
            + overlapping.last().is_some_and(|s| s.end() > end) as usize;
        self.segments.len() - overlapping.len() + splits + 1
    }

    /// Map `len` bytes of `object` from `object_offset` on over the guest
    /// bytes `start..start + len` (whole host pages inside the memory),
    /// replacing what was mapped there (`mmap` with `MAP_FIXED`).
    #[cfg(unix)]
    fn map_object(
        &mut self,
        start: u64,
        len: u64,
        object: Arc<MemObject>,
        object_offset: u64,
        sharing: Sharing,
    ) -> Result<(), MemoryError> {
        let (start, len) = self.check_page_range(start, len)?;
        let object_offset =
            usize::try_from(object_offset).map_err(|_| MemoryError::InvalidMemory {
                reason: "the object offset does not fit the host".to_string(),
            })?;
        if self.segments_after_map(start, start + len) > MAX_SEGMENTS {
            return Err(MemoryError::Region(format!(
                "this memory would hold more than {MAX_SEGMENTS} segments"
            )));
        }
        // A page behind the end of the object faults, now or when it shrinks, and
        // one of a read-only object at a write.
        let may_fault = object.may_shrink()
            || object_offset.saturating_add(len) > object.len()
            || (sharing == Sharing::Shared && object.read_only());
        if may_fault && !crate::guarded_copy::SUPPORTED {
            return Err(MemoryError::UnsupportedOperation {
                message: "mapping a file needs a guarded copy, which this host lacks".to_string(),
            });
        }
        let segment = Segment {
            start,
            len,
            object,
            object_offset,
            sharing,
        };
        Self::map_segment(&mut self.alloc, &segment).map_err(|e| MemoryError::InvalidMemory {
            reason: e.to_string(),
        })?;
        *self.may_fault.get_mut() |= may_fault;
        self.cut_segments(start, start + len);
        let at = self.segments.partition_point(|s| s.end() <= start);
        self.segments.insert(at, segment);
        Ok(())
    }

    #[cfg(not(unix))]
    fn map_object(
        &mut self,
        _start: u64,
        _len: u64,
        _object: Arc<MemObject>,
        _object_offset: u64,
        _sharing: Sharing,
    ) -> Result<(), MemoryError> {
        Err(MemoryError::UnsupportedOperation {
            message: "memory objects need a Unix host".to_string(),
        })
    }

    /// Remove the segments over `start..start + len` (`munmap`): those
    /// bytes become zero pages of the memory's own backing again. Parts of
    /// the range without a segment are left alone.
    #[cfg(unix)]
    fn unmap_object(&mut self, start: u64, len: u64) -> Result<(), MemoryError> {
        let (start, len) = self.check_page_range(start, len)?;
        for (cut_start, cut_len) in self.cut_segments(start, start + len) {
            self.zero_private(cut_start, cut_len)?;
        }
        Ok(())
    }

    /// Give `start..start + len` (whole host pages, no segment there) fresh
    /// zero pages of the memory's own backing.
    #[cfg(unix)]
    fn zero_private(&mut self, start: usize, len: usize) -> Result<(), MemoryError> {
        match &mut self.private {
            Private::Object(base) => {
                base.zero(start, len).map_err(MemoryError::Region)?;
                self.alloc
                    .map_object_fixed(start, len, base, start, Sharing::Shared, true)
                    .map_err(MemoryError::Region)
            }
            Private::Layered(runs) => {
                self.alloc
                    .map_anon_fixed(start, len, true)
                    .map_err(MemoryError::Region)?;
                overlay(runs, start, len, None);
                Ok(())
            }
            Private::Anonymous | Private::HostFile => self
                .alloc
                .map_anon_fixed(start, len, true)
                .map_err(MemoryError::Region),
        }
    }

    /// Zero the private bytes of `start..start + len` (whole host pages
    /// inside the memory) and give their pages back to the host
    /// (`madvise(MADV_DONTNEED)`). Segments in the range stay mapped: a
    /// shared one keeps its bytes, a private one shows the object's again.
    #[cfg(unix)]
    fn discard(&mut self, start: u64, len: u64) -> Result<(), MemoryError> {
        let (start, len) = self.check_page_range(start, len)?;
        let end = start + len;
        for (gap_start, gap_len) in gaps_of(&self.segments, start, end) {
            self.zero_private(gap_start, gap_len)?;
        }
        for s in &self.segments {
            let (from, to) = (s.start.max(start), s.end().min(end));
            if s.sharing == Sharing::Private && from < to {
                // Mapped anew, the pages that were written are gone.
                let piece = Segment {
                    start: from,
                    len: to - from,
                    object_offset: s.object_offset + (from - s.start),
                    ..s.clone()
                };
                Self::map_segment(&mut self.alloc, &piece)?;
            }
        }
        Ok(())
    }

    /// Without segments (no Unix host) the private bytes are all there is.
    #[cfg(not(unix))]
    fn discard(&mut self, start: u64, len: u64) -> Result<(), MemoryError> {
        let (start, len) = self.check_page_range(start, len)?;
        self.alloc.as_mut_slice()[start..start + len].fill(0);
        Ok(())
    }

    #[cfg(not(unix))]
    fn unmap_object(&mut self, start: u64, len: u64) -> Result<(), MemoryError> {
        self.check_page_range(start, len).map(|_| ())
    }

    /// The object behind the guest byte `offset`, the byte's offset in it,
    /// and how it is mapped. The memory's own base object counts as
    /// `Private`: no other memory maps it.
    fn object_at(&self, offset: u64) -> Option<(Arc<MemObject>, u64, Sharing)> {
        let offset = usize::try_from(offset).ok()?;
        let at = self.segments.partition_point(|s| s.end() <= offset);
        if let Some(s) = self.segments.get(at).filter(|s| s.start <= offset) {
            return Some((
                s.object.clone(),
                (s.object_offset + offset - s.start) as u64,
                s.sharing,
            ));
        }
        if offset >= self.bound {
            return None;
        }
        match &self.private {
            Private::Object(base) => Some((base.clone(), offset as u64, Sharing::Private)),
            Private::Layered(runs) => {
                let at = runs.partition_point(|r| r.start + r.len <= offset);
                let (object, object_offset) = runs.get(at)?.source.clone()?;
                Some((
                    object,
                    (object_offset + offset - runs[at].start) as u64,
                    Sharing::Private,
                ))
            }
            Private::Anonymous | Private::HostFile => None,
        }
    }

    /// Copies the memory for a fork, sharing pages copy-on-write where the
    /// host can (Unix): parent and copy map the same frozen objects
    /// `MAP_PRIVATE`, and a page is copied only when one side writes it.
    ///
    /// The first such copy of an anonymous memory writes its pages into a
    /// new object once (that is what an eager copy costs too); later ones
    /// move only the pages written since into a new layer. Shared segments
    /// stay shared, copy-on-write segments are copied.
    ///
    /// The parent's own mappings are replaced, so no other thread may write
    /// this memory meanwhile: the caller must hold the only running thread
    /// that can. A memory backed by a host file is copied eagerly.
    #[cfg(unix)]
    pub fn cow_copy(&mut self, scan: DirtyScan) -> Result<Self, MemoryError> {
        if matches!(self.private, Private::HostFile) {
            return self.copy();
        }
        let use_scan =
            scan == DirtyScan::Auto && *self.scan.get_or_insert_with(cow::pagemap_usable);
        enum Step {
            Freeze(Arc<MemObject>),
            Flatten(bool),
            LayerDirty,
        }
        let step = match &self.private {
            Private::Object(base) => Step::Freeze(base.clone()),
            Private::Anonymous => Step::Flatten(use_scan),
            Private::Layered(_) if use_scan => Step::LayerDirty,
            Private::Layered(_) | Private::HostFile => Step::Flatten(false),
        };
        match step {
            // Freeze the object: from now on both sides map it privately.
            Step::Freeze(base) => self.remap_private(vec![Run {
                start: 0,
                len: self.bound,
                source: Some((base, 0)),
            }])?,
            Step::Flatten(resident_only) => self.flatten(resident_only)?,
            Step::LayerDirty => self.layer_dirty()?,
        }
        let Private::Layered(runs) = &self.private else {
            unreachable!("a copy-on-write fork leaves the memory layered")
        };
        let runs = runs.clone();
        let mem_length = self.size.bytes().0;
        let mut alloc = self
            .alloc
            .reserve_like(Some(mem_length))
            .map_err(MemoryError::Generic)?;
        let accessible = alloc.as_slice_accessible().len();
        map_runs(&mut alloc, &runs, &gaps_of(&self.segments, 0, self.bound))?;
        if accessible > 0 {
            alloc
                .make_accessible(0, accessible)
                .map_err(MemoryError::Region)?;
        }
        for s in &self.segments {
            Self::map_segment(&mut alloc, s)?;
            if s.sharing == Sharing::Private {
                copy_private_segment(&self.alloc, &mut alloc, s);
            }
        }
        let base_ptr = alloc.as_mut_ptr();
        Ok(Self {
            vm_memory_definition: MaybeInstanceOwned::Host(Box::new(UnsafeCell::new(
                VMMemoryDefinition {
                    base: base_ptr,
                    current_length: mem_length,
                },
            ))),
            alloc,
            size: self.size,
            bound: self.bound,
            private: Private::Layered(runs),
            segments: self.segments.clone(),
            scan: self.scan,
            may_fault: AtomicBool::new(self.may_fault()),
        })
    }

    /// No copy-on-write off Unix: an eager copy.
    #[cfg(not(unix))]
    pub fn cow_copy(&mut self, _scan: DirtyScan) -> Result<Self, MemoryError> {
        self.copy()
    }

    /// Move the pages a layered memory wrote since its last fork into a
    /// new object (used before its base moves).
    #[cfg(unix)]
    fn checkpoint(&mut self) -> Result<(), MemoryError> {
        if self.scan == Some(true) {
            self.layer_dirty()
        } else {
            self.flatten(false)
        }
    }

    #[cfg(not(unix))]
    fn checkpoint(&mut self) -> Result<(), MemoryError> {
        unreachable!("layered memory needs a Unix host")
    }

    /// Write this memory's private bytes into one new object and map it
    /// `MAP_PRIVATE` under the segments. `resident_only`: anonymous memory
    /// with pagemap, where only pages in memory or swap can hold data;
    /// otherwise every page that is not all zero is written.
    #[cfg(unix)]
    fn flatten(&mut self, resident_only: bool) -> Result<(), MemoryError> {
        let size = self.size.bytes().0;
        let spans = gaps_of(&self.segments, 0, size);
        let data = if resident_only {
            cow::page_runs(self.alloc.as_ptr(), &spans, cow::is_own)
                .map_err(|e| MemoryError::Region(format!("cannot read pagemap: {e}")))?
        } else {
            cow::nonzero_runs(self.alloc.as_slice(), &spans, region::page::size())
        };
        let object = Arc::new(MemObject::new(self.bound).map_err(MemoryError::Region)?);
        let mem = self.alloc.as_slice();
        for &(start, len) in &data {
            object
                .write_at(start, &mem[start..start + len])
                .map_err(MemoryError::Region)?;
        }
        self.remap_private(vec![Run {
            start: 0,
            len: self.bound,
            source: Some((object, 0)),
        }])
    }

    /// Map `runs` (covering `[0, bound)`) privately under the segments of
    /// this memory and make it layered. The bytes do not change: the runs
    /// hold what the memory held.
    #[cfg(unix)]
    fn remap_private(&mut self, runs: Vec<Run>) -> Result<(), MemoryError> {
        map_runs(
            &mut self.alloc,
            &runs,
            &gaps_of(&self.segments, 0, self.bound),
        )?;
        let size = self.size.bytes().0;
        if size > 0 {
            self.alloc
                .make_accessible(0, size)
                .map_err(MemoryError::Region)?;
        }
        self.private = Private::Layered(runs);
        Ok(())
    }

    /// The layered case of a fork with pagemap: the pages this memory
    /// wrote since its last fork go into a new object, mapped privately
    /// over them in this memory. Flattens instead when the layers or runs
    /// would pass their limits.
    #[cfg(unix)]
    fn layer_dirty(&mut self) -> Result<(), MemoryError> {
        let size = self.size.bytes().0;
        let spans = gaps_of(&self.segments, 0, size);
        let dirty = cow::page_runs(self.alloc.as_ptr(), &spans, cow::is_own)
            .map_err(|e| MemoryError::Region(format!("cannot read pagemap: {e}")))?;
        if dirty.is_empty() {
            return Ok(());
        }
        let Private::Layered(runs) = &self.private else {
            unreachable!("layer_dirty on a layered memory only")
        };
        if runs.len() + 2 * dirty.len() > MAX_RUNS || layer_count(runs) >= MAX_LAYERS {
            return self.flatten(false);
        }
        let object = Arc::new(MemObject::new(self.bound).map_err(MemoryError::Region)?);
        let mem = self.alloc.as_slice();
        for &(start, len) in &dirty {
            object
                .write_at(start, &mem[start..start + len])
                .map_err(MemoryError::Region)?;
        }
        for &(start, len) in &dirty {
            self.alloc
                .map_object_fixed(start, len, &object, start, Sharing::Private, true)
                .map_err(MemoryError::Region)?;
        }
        if let Private::Layered(runs) = &mut self.private {
            for &(start, len) in &dirty {
                overlay(runs, start, len, Some((object.clone(), start)));
            }
        }
        Ok(())
    }

    /// How the private bytes are held, for tests: the number of runs and
    /// of distinct objects of a layered memory, `None` otherwise.
    #[cfg(all(test, unix))]
    pub(crate) fn layers(&self) -> Option<(usize, usize)> {
        match &self.private {
            Private::Layered(runs) => Some((runs.len(), layer_count(runs))),
            _ => None,
        }
    }
}

/// The spans of `[start, end)` that no segment covers.
/// Copy the bytes `from` holds over the private segment `s` into `to`,
/// which maps the same object there already. Pages of an object that may
/// shrink are copied one by one, guarded: a page that faults (the file no
/// longer reaches it) is left as `to` maps it, which faults the same way.
fn copy_private_segment(from: &Mmap, to: &mut Mmap, s: &Segment) {
    let src = &from.as_slice()[s.start..s.end()];
    let dst = &mut to.as_mut_slice()[s.start..s.end()];
    if s.object.may_shrink() {
        unsafe {
            crate::guarded_copy::guarded_copy_pages(
                dst.as_mut_ptr(),
                src.as_ptr(),
                s.len,
                region::page::size(),
            );
        }
    } else {
        dst.copy_from_slice(src);
    }
}

fn gaps_of(segments: &[Segment], start: usize, end: usize) -> Vec<(usize, usize)> {
    let mut gaps = Vec::new();
    let mut at = start;
    for s in segments {
        if s.end() <= at {
            continue;
        }
        if s.start >= end {
            break;
        }
        if s.start > at {
            gaps.push((at, s.start - at));
        }
        at = s.end();
    }
    if at < end {
        gaps.push((at, end - at));
    }
    gaps
}

/// Map the parts of `runs` that lie in `spans` into `alloc`, `PROT_NONE`
/// (the caller makes the used part accessible).
#[cfg(unix)]
fn map_runs(alloc: &mut Mmap, runs: &[Run], spans: &[(usize, usize)]) -> Result<(), MemoryError> {
    for &(start, len) in spans {
        let end = start + len;
        let mut at = runs.partition_point(|r| r.start + r.len <= start);
        while at < runs.len() && runs[at].start < end {
            let r = &runs[at];
            let (from, to) = (r.start.max(start), (r.start + r.len).min(end));
            match &r.source {
                Some((object, offset)) => alloc.map_object_fixed(
                    from,
                    to - from,
                    object,
                    offset + (from - r.start),
                    Sharing::Private,
                    false,
                ),
                None => alloc.map_anon_fixed(from, to - from, false),
            }
            .map_err(MemoryError::Region)?;
            at += 1;
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn map_runs(
    _alloc: &mut Mmap,
    _runs: &[Run],
    _spans: &[(usize, usize)],
) -> Result<(), MemoryError> {
    unreachable!("layered memory needs a Unix host")
}

/// Put `source` over `[start, start + len)` of `runs` (sorted, covering),
/// splitting the runs it cuts.
#[cfg(unix)]
fn overlay(runs: &mut Vec<Run>, start: usize, len: usize, source: Option<(Arc<MemObject>, usize)>) {
    let end = start + len;
    let mut at = runs.partition_point(|r| r.start + r.len <= start);
    let mut tail = None;
    while at < runs.len() && runs[at].start < end {
        let r = runs.remove(at);
        let r_end = r.start + r.len;
        if r.start < start {
            runs.insert(
                at,
                Run {
                    start: r.start,
                    len: start - r.start,
                    source: r.source.clone(),
                },
            );
            at += 1;
        }
        if r_end > end {
            tail = Some(Run {
                start: end,
                len: r_end - end,
                source: r.source.map(|(o, off)| (o, off + (end - r.start))),
            });
        }
    }
    runs.insert(at, Run { start, len, source });
    if let Some(t) = tail {
        runs.insert(at + 1, t);
    }
}

/// The number of distinct objects the runs map.
#[cfg(unix)]
fn layer_count(runs: &[Run]) -> usize {
    let mut seen: Vec<*const MemObject> = runs
        .iter()
        .filter_map(|r| r.source.as_ref().map(|(o, _)| Arc::as_ptr(o)))
        .collect();
    seen.sort();
    seen.dedup();
    seen.len()
}

/// A linear memory instance.
#[derive(Debug, Clone)]
struct VMMemoryConfig {
    // The optional maximum size in wasm pages of this linear memory.
    maximum: Option<Pages>,
    /// The WebAssembly linear memory description.
    memory: MemoryType,
    /// Our chosen implementation style.
    style: MemoryStyle,
    // Size in bytes of extra guard pages after the end to optimize loads and stores with
    // constant offsets.
    offset_guard_size: usize,
}

impl VMMemoryConfig {
    fn ty(&self, minimum: Pages) -> MemoryType {
        let mut out = self.memory;
        out.minimum = minimum;

        out
    }

    fn style(&self) -> MemoryStyle {
        self.style
    }
}

/// A linear memory instance.
#[derive(Debug)]
pub struct VMOwnedMemory {
    // The underlying allocation.
    mmap: WasmMmap,
    // Configuration of this memory
    config: VMMemoryConfig,
}

unsafe impl Send for VMOwnedMemory {}
unsafe impl Sync for VMOwnedMemory {}

impl VMOwnedMemory {
    /// Create a new linear memory instance with specified minimum and maximum number of wasm pages.
    ///
    /// This creates a `Memory` with owned metadata: this can be used to create a memory
    /// that will be imported into Wasm modules.
    pub fn new(memory: &MemoryType, style: &MemoryStyle) -> Result<Self, MemoryError> {
        unsafe {
            Self::new_internal(
                memory,
                style,
                None,
                None,
                MmapType::Private,
                MemoryBacking::Anonymous,
            )
        }
    }

    /// Like [`Self::new`], with the bytes in `backing`. Ask
    /// [`LinearMemory::backing`] what the host gave: off Unix an `Object`
    /// request falls back to `Anonymous`.
    pub fn new_with_backing(
        memory: &MemoryType,
        style: &MemoryStyle,
        backing: MemoryBacking,
    ) -> Result<Self, MemoryError> {
        unsafe { Self::new_internal(memory, style, None, None, MmapType::Private, backing) }
    }

    /// Create a new linear memory instance with specified minimum and maximum number of wasm pages
    /// that is backed by a memory file. When set to private the file will be remaining in memory and
    /// never flush to disk, when set to shared the memory will be flushed to disk.
    ///
    /// This creates a `Memory` with owned metadata: this can be used to create a memory
    /// that will be imported into Wasm modules.
    pub fn new_with_file(
        memory: &MemoryType,
        style: &MemoryStyle,
        backing_file: std::path::PathBuf,
        memory_type: MmapType,
    ) -> Result<Self, MemoryError> {
        unsafe {
            Self::new_internal(
                memory,
                style,
                None,
                Some(backing_file),
                memory_type,
                MemoryBacking::Anonymous,
            )
        }
    }

    /// Create a new linear memory instance with specified minimum and maximum number of wasm pages.
    ///
    /// This creates a `Memory` with metadata owned by a VM, pointed to by
    /// `vm_memory_location`: this can be used to create a local memory.
    ///
    /// # Safety
    /// - `vm_memory_location` must point to a valid location in VM memory.
    pub unsafe fn from_definition(
        memory: &MemoryType,
        style: &MemoryStyle,
        vm_memory_location: NonNull<VMMemoryDefinition>,
    ) -> Result<Self, MemoryError> {
        unsafe {
            Self::new_internal(
                memory,
                style,
                Some(vm_memory_location),
                None,
                MmapType::Private,
                MemoryBacking::Anonymous,
            )
        }
    }

    /// Like [`Self::from_definition`], with the bytes in `backing`.
    ///
    /// # Safety
    /// - `vm_memory_location` must point to a valid location in VM memory.
    pub unsafe fn from_definition_with_backing(
        memory: &MemoryType,
        style: &MemoryStyle,
        vm_memory_location: NonNull<VMMemoryDefinition>,
        backing: MemoryBacking,
    ) -> Result<Self, MemoryError> {
        unsafe {
            Self::new_internal(
                memory,
                style,
                Some(vm_memory_location),
                None,
                MmapType::Private,
                backing,
            )
        }
    }

    /// Create a new linear memory instance with specified minimum and maximum number of wasm pages
    /// that is backed by a file. When set to private the file will be remaining in memory and
    /// never flush to disk, when set to shared the memory will be flushed to disk.
    ///
    /// This creates a `Memory` with metadata owned by a VM, pointed to by
    /// `vm_memory_location`: this can be used to create a local memory.
    ///
    /// # Safety
    /// - `vm_memory_location` must point to a valid location in VM memory.
    pub unsafe fn from_definition_with_file(
        memory: &MemoryType,
        style: &MemoryStyle,
        vm_memory_location: NonNull<VMMemoryDefinition>,
        backing_file: Option<std::path::PathBuf>,
        memory_type: MmapType,
    ) -> Result<Self, MemoryError> {
        unsafe {
            Self::new_internal(
                memory,
                style,
                Some(vm_memory_location),
                backing_file,
                memory_type,
                MemoryBacking::Anonymous,
            )
        }
    }

    /// Build a `Memory` with either self-owned or VM owned metadata.
    unsafe fn new_internal(
        memory: &MemoryType,
        style: &MemoryStyle,
        vm_memory_location: Option<NonNull<VMMemoryDefinition>>,
        backing_file: Option<std::path::PathBuf>,
        memory_type: MmapType,
        backing: MemoryBacking,
    ) -> Result<Self, MemoryError> {
        unsafe {
            let backing = backing.effective();
            if backing == MemoryBacking::Object && backing_file.is_some() {
                return Err(MemoryError::InvalidMemory {
                    reason: "a memory backed by a file cannot also be backed by an object"
                        .to_string(),
                });
            }
            if memory.minimum > Pages::max_value() {
                return Err(MemoryError::MinimumMemoryTooLarge {
                    min_requested: memory.minimum,
                    max_allowed: Pages::max_value(),
                });
            }
            // `maximum` cannot be set to more than `65536` pages.
            if let Some(max) = memory.maximum {
                if max > Pages::max_value() {
                    return Err(MemoryError::MaximumMemoryTooLarge {
                        max_requested: max,
                        max_allowed: Pages::max_value(),
                    });
                }
                if max < memory.minimum {
                    return Err(MemoryError::InvalidMemory {
                        reason: format!(
                            "the maximum ({} pages) is less than the minimum ({} pages)",
                            max.0, memory.minimum.0
                        ),
                    });
                }
            }

            let offset_guard_bytes = usize::try_from(style.offset_guard_size()).map_err(|e| {
                MemoryError::Generic(format!("cannot install memory guard page: {e}"))
            })?;

            let minimum_pages = match style {
                MemoryStyle::Dynamic { .. } => memory.minimum,
                MemoryStyle::Static => {
                    let bound = MemoryStyle::static_bound();
                    assert_ge!(bound, memory.minimum);
                    bound
                }
            };
            let minimum_bytes = minimum_pages.bytes().0;
            let request_bytes = minimum_bytes.checked_add(offset_guard_bytes).unwrap();
            let mapped_pages = memory.minimum;
            let mapped_bytes = mapped_pages.bytes();

            let file_backed = backing_file.is_some();
            let mut alloc = Mmap::accessible_reserved(
                mapped_bytes.0,
                request_bytes,
                backing_file,
                memory_type,
                true,
            )
            .map_err(MemoryError::Region)?;

            let mem_length = memory
                .minimum
                .bytes()
                .0
                .max(alloc.as_slice_accessible().len());
            let private = match backing {
                MemoryBacking::Anonymous if file_backed => Private::HostFile,
                MemoryBacking::Anonymous => Private::Anonymous,
                MemoryBacking::Object => {
                    // Size the object for the largest the memory can get, so
                    // a moving grow need not resize it (macOS resizes a
                    // shm object only once). It is sparse: only written
                    // pages cost memory.
                    let most = memory
                        .maximum
                        .unwrap_or_else(Pages::max_value)
                        .bytes()
                        .0
                        .max(minimum_bytes);
                    let object = Arc::new(MemObject::new(most).map_err(MemoryError::Region)?);
                    WasmMmap::map_base(&mut alloc, &object, minimum_bytes, mem_length)?;
                    Private::Object(object)
                }
            };
            let base_ptr = alloc.as_mut_ptr();
            let mmap = WasmMmap {
                vm_memory_definition: if let Some(mem_loc) = vm_memory_location {
                    {
                        let mut ptr = mem_loc;
                        let md = ptr.as_mut();
                        md.base = base_ptr;
                        md.current_length = mem_length;
                    }
                    MaybeInstanceOwned::Instance(mem_loc)
                } else {
                    MaybeInstanceOwned::Host(Box::new(UnsafeCell::new(VMMemoryDefinition {
                        base: base_ptr,
                        current_length: mem_length,
                    })))
                },
                alloc,
                size: Bytes::from(mem_length).try_into().unwrap(),
                bound: minimum_bytes,
                private,
                segments: Vec::new(),
                scan: None,
                may_fault: AtomicBool::new(false),
            };

            Ok(Self {
                mmap,
                config: VMMemoryConfig {
                    maximum: memory.maximum,
                    offset_guard_size: offset_guard_bytes,
                    memory: *memory,
                    style: *style,
                },
            })
        }
    }

    /// Converts this owned memory into shared memory
    pub fn to_shared(self) -> VMSharedMemory {
        VMSharedMemory::from_mmap(self.mmap, self.config)
    }

    /// Copies this memory to a new memory
    pub fn copy(&self) -> Result<Self, MemoryError> {
        Ok(Self {
            mmap: self.mmap.copy()?,
            config: self.config.clone(),
        })
    }

    /// Copies this memory for a fork, sharing pages copy-on-write where the
    /// host can (see [`LinearMemory::copy_on_write`]).
    pub fn cow_copy(&mut self, scan: DirtyScan) -> Result<Self, MemoryError> {
        Ok(Self {
            mmap: self.mmap.cow_copy(scan)?,
            config: self.config.clone(),
        })
    }

    /// The runs and distinct objects of a layered memory, for tests.
    #[cfg(all(test, unix))]
    pub(crate) fn layers(&self) -> Option<(usize, usize)> {
        self.mmap.layers()
    }
}

// TODO: why doesn't this support wait/notify? wait should block indefinitely if you ask me
impl LinearMemory for VMOwnedMemory {
    /// Returns the type for this memory.
    fn ty(&self) -> MemoryType {
        let minimum = self.mmap.size();
        self.config.ty(minimum)
    }

    /// Returns the size of the memory in pages
    fn size(&self) -> Pages {
        self.mmap.size()
    }

    /// Returns the memory style for this memory.
    fn style(&self) -> MemoryStyle {
        self.config.style()
    }

    /// Grow memory by the specified amount of wasm pages.
    ///
    /// Returns `None` if memory can't be grown by the specified amount
    /// of wasm pages.
    fn grow(&mut self, delta: Pages) -> Result<Pages, MemoryError> {
        self.mmap.grow(delta, self.config.clone())
    }

    /// Grows the memory to at least a minimum size. If the memory is already big enough
    /// for the min size then this function does nothing
    fn grow_at_least(&mut self, min_size: u64) -> Result<(), MemoryError> {
        self.mmap.grow_at_least(min_size, self.config.clone())
    }

    /// Resets the memory down to a zero size
    fn reset(&mut self) -> Result<(), MemoryError> {
        self.mmap.reset()?;
        Ok(())
    }

    /// Return a `VMMemoryDefinition` for exposing the memory to compiled wasm code.
    fn vmmemory(&self) -> NonNull<VMMemoryDefinition> {
        self.mmap.vm_memory_definition.as_ptr()
    }

    /// Owned memory can not be cloned (this will always return None)
    fn try_clone(&self) -> Result<Box<dyn LinearMemory + Send + Sync + 'static>, MemoryError> {
        Err(MemoryError::MemoryNotShared)
    }

    /// Copies this memory to a new memory
    fn copy(&self) -> Result<Box<dyn LinearMemory + Send + Sync + 'static>, MemoryError> {
        let forked = Self::copy(self)?;
        Ok(Box::new(forked))
    }

    /// Return a concrete shared memory handle for detached API sharing.
    fn as_shared(&self) -> Result<VMSharedMemory, MemoryError> {
        Err(MemoryError::MemoryNotShared)
    }

    fn backing(&self) -> MemoryBacking {
        self.mmap.backing()
    }

    fn may_fault(&self) -> bool {
        self.mmap.may_fault()
    }

    fn expect_faults(&self) {
        self.mmap.expect_faults();
    }

    fn map_object(
        &mut self,
        start: u64,
        len: u64,
        object: Arc<MemObject>,
        object_offset: u64,
        sharing: Sharing,
    ) -> Result<(), MemoryError> {
        self.mmap
            .map_object(start, len, object, object_offset, sharing)
    }

    fn unmap_object(&mut self, start: u64, len: u64) -> Result<(), MemoryError> {
        self.mmap.unmap_object(start, len)
    }

    fn discard(&mut self, start: u64, len: u64) -> Result<(), MemoryError> {
        self.mmap.discard(start, len)
    }

    fn object_at(&self, offset: u64) -> Option<(Arc<MemObject>, u64, Sharing)> {
        self.mmap.object_at(offset)
    }
}

/// A shared linear memory instance.
#[derive(Debug, Clone)]
pub struct VMSharedMemory {
    // The underlying allocation.
    mmap: Arc<RwLock<WasmMmap>>,
    // Configuration of this memory
    config: VMMemoryConfig,
    // waiters list for this memory
    conditions: ThreadConditions,
    // The definition generated code reads. It never moves while `mmap`
    // lives, so `size` and `vmmemory` read it without the lock.
    definition: SharedDefinition,
}

/// The [`VMMemoryDefinition`] of a [`VMSharedMemory`]'s allocation: a host
/// box or the instance's slot, neither of which moves while the allocation
/// lives. Growing and resetting only write through it.
///
/// Adapted from wasmerio/wasmer#7254 by @mydd7.
#[derive(Debug, Clone, Copy)]
struct SharedDefinition(NonNull<VMMemoryDefinition>);

// SAFETY: the pointer itself never changes and points into the allocation
// that the `VMSharedMemory` (`Send + Sync`) keeps alive.
unsafe impl Send for SharedDefinition {}
unsafe impl Sync for SharedDefinition {}

impl VMSharedMemory {
    /// Wrap `mmap`, keeping a pointer to its definition.
    fn from_mmap(mmap: WasmMmap, config: VMMemoryConfig) -> Self {
        let definition = SharedDefinition(mmap.vm_memory_definition.as_ptr());
        Self {
            mmap: Arc::new(RwLock::new(mmap)),
            config,
            conditions: ThreadConditions::new(),
            definition,
        }
    }

    /// Create a new linear memory instance with specified minimum and maximum number of wasm pages.
    ///
    /// This creates a `Memory` with owned metadata: this can be used to create a memory
    /// that will be imported into Wasm modules.
    pub fn new(memory: &MemoryType, style: &MemoryStyle) -> Result<Self, MemoryError> {
        Ok(VMOwnedMemory::new(memory, style)?.to_shared())
    }

    /// Like [`Self::new`], with the bytes in `backing`.
    pub fn new_with_backing(
        memory: &MemoryType,
        style: &MemoryStyle,
        backing: MemoryBacking,
    ) -> Result<Self, MemoryError> {
        Ok(VMOwnedMemory::new_with_backing(memory, style, backing)?.to_shared())
    }

    /// Create a new linear memory instance with specified minimum and maximum number of wasm pages
    /// that is backed by a file. When set to private the file will be remaining in memory and
    /// never flush to disk, when set to shared the memory will be flushed to disk.
    ///
    /// This creates a `Memory` with owned metadata: this can be used to create a memory
    /// that will be imported into Wasm modules.
    pub fn new_with_file(
        memory: &MemoryType,
        style: &MemoryStyle,
        backing_file: std::path::PathBuf,
        memory_type: MmapType,
    ) -> Result<Self, MemoryError> {
        Ok(VMOwnedMemory::new_with_file(memory, style, backing_file, memory_type)?.to_shared())
    }

    /// Create a new linear memory instance with specified minimum and maximum number of wasm pages.
    ///
    /// This creates a `Memory` with metadata owned by a VM, pointed to by
    /// `vm_memory_location`: this can be used to create a local memory.
    ///
    /// # Safety
    /// - `vm_memory_location` must point to a valid location in VM memory.
    pub unsafe fn from_definition(
        memory: &MemoryType,
        style: &MemoryStyle,
        vm_memory_location: NonNull<VMMemoryDefinition>,
    ) -> Result<Self, MemoryError> {
        unsafe {
            Ok(VMOwnedMemory::from_definition(memory, style, vm_memory_location)?.to_shared())
        }
    }

    /// Like [`Self::from_definition`], with the bytes in `backing`.
    ///
    /// # Safety
    /// - `vm_memory_location` must point to a valid location in VM memory.
    pub unsafe fn from_definition_with_backing(
        memory: &MemoryType,
        style: &MemoryStyle,
        vm_memory_location: NonNull<VMMemoryDefinition>,
        backing: MemoryBacking,
    ) -> Result<Self, MemoryError> {
        unsafe {
            Ok(VMOwnedMemory::from_definition_with_backing(
                memory,
                style,
                vm_memory_location,
                backing,
            )?
            .to_shared())
        }
    }

    /// Create a new linear memory instance with specified minimum and maximum number of wasm pages
    /// that is backed by a file. When set to private the file will be remaining in memory and
    /// never flush to disk, when set to shared the memory will be flushed to disk.
    ///
    /// This creates a `Memory` with metadata owned by a VM, pointed to by
    /// `vm_memory_location`: this can be used to create a local memory.
    ///
    /// # Safety
    /// - `vm_memory_location` must point to a valid location in VM memory.
    pub unsafe fn from_definition_with_file(
        memory: &MemoryType,
        style: &MemoryStyle,
        vm_memory_location: NonNull<VMMemoryDefinition>,
        backing_file: Option<std::path::PathBuf>,
        memory_type: MmapType,
    ) -> Result<Self, MemoryError> {
        unsafe {
            Ok(VMOwnedMemory::from_definition_with_file(
                memory,
                style,
                vm_memory_location,
                backing_file,
                memory_type,
            )?
            .to_shared())
        }
    }

    /// Copies this memory to a new memory
    pub fn copy(&self) -> Result<Self, MemoryError> {
        let copied = self.mmap.read().unwrap().copy()?;
        Ok(Self::from_mmap(copied, self.config.clone()))
    }
}

impl LinearMemory for VMSharedMemory {
    /// Returns the type for this memory.
    fn ty(&self) -> MemoryType {
        self.config.ty(self.size())
    }

    /// Returns the size of the memory in pages
    fn size(&self) -> Pages {
        // `grow` and `reset` write `current_length` under the write lock;
        // the definition does not move, so read it without the lock.
        // SAFETY: `definition` points into the allocation `self` keeps
        // alive, and the field is an aligned `usize`.
        let current_length = unsafe {
            AtomicUsize::from_ptr(std::ptr::addr_of_mut!(
                (*self.definition.0.as_ptr()).current_length
            ))
            .load(Ordering::Acquire)
        };
        Bytes::from(current_length).try_into().unwrap()
    }

    /// Returns the memory style for this memory.
    fn style(&self) -> MemoryStyle {
        self.config.style()
    }

    /// Grow memory by the specified amount of wasm pages.
    ///
    /// Returns `None` if memory can't be grown by the specified amount
    /// of wasm pages.
    fn grow(&mut self, delta: Pages) -> Result<Pages, MemoryError> {
        let mut guard = self.mmap.write().unwrap();
        guard.grow(delta, self.config.clone())
    }

    /// Grows the memory to at least a minimum size. If the memory is already big enough
    /// for the min size then this function does nothing
    fn grow_at_least(&mut self, min_size: u64) -> Result<(), MemoryError> {
        let mut guard = self.mmap.write().unwrap();
        guard.grow_at_least(min_size, self.config.clone())
    }

    /// Resets the memory down to a zero size
    fn reset(&mut self) -> Result<(), MemoryError> {
        let mut guard = self.mmap.write().unwrap();
        guard.reset()?;
        Ok(())
    }

    /// Return a `VMMemoryDefinition` for exposing the memory to compiled wasm code.
    fn vmmemory(&self) -> NonNull<VMMemoryDefinition> {
        self.definition.0
    }

    /// Shared memory can always be cloned
    fn try_clone(&self) -> Result<Box<dyn LinearMemory + Send + Sync + 'static>, MemoryError> {
        Ok(Box::new(self.clone()))
    }

    /// Copies this memory to a new memory
    fn copy(&self) -> Result<Box<dyn LinearMemory + Send + Sync + 'static>, MemoryError> {
        let forked = Self::copy(self)?;
        Ok(Box::new(forked))
    }

    /// Return a concrete shared memory handle for detached API sharing.
    fn as_shared(&self) -> Result<VMSharedMemory, MemoryError> {
        Ok(self.clone())
    }

    // Add current thread to waiter list
    unsafe fn do_wait(
        &mut self,
        dst: u32,
        expected: ExpectedValue,
        timeout: Option<Duration>,
    ) -> Result<u32, WaiterError> {
        let dst = NotifyLocation {
            address: dst,
            memory_base: self.mmap.read().unwrap().alloc.as_ptr() as *mut _,
        };
        unsafe { self.conditions.do_wait(dst, expected, timeout) }
    }

    /// Notify waiters from the wait list. Return the number of waiters notified
    fn do_notify(&mut self, dst: u32, count: u32) -> u32 {
        self.conditions.do_notify(dst, count)
    }

    fn thread_conditions(&self) -> Option<&ThreadConditions> {
        Some(&self.conditions)
    }

    fn backing(&self) -> MemoryBacking {
        self.mmap.read().unwrap().backing()
    }

    fn may_fault(&self) -> bool {
        self.mmap.read().unwrap().may_fault()
    }

    fn expect_faults(&self) {
        self.mmap.read().unwrap().expect_faults();
    }

    fn copy_on_write(
        &self,
        scan: DirtyScan,
    ) -> Result<Box<dyn LinearMemory + Send + Sync + 'static>, MemoryError> {
        let copied = self.mmap.write().unwrap().cow_copy(scan)?;
        Ok(Box::new(Self::from_mmap(copied, self.config.clone())))
    }

    fn map_object(
        &mut self,
        start: u64,
        len: u64,
        object: Arc<MemObject>,
        object_offset: u64,
        sharing: Sharing,
    ) -> Result<(), MemoryError> {
        self.mmap
            .write()
            .unwrap()
            .map_object(start, len, object, object_offset, sharing)
    }

    fn unmap_object(&mut self, start: u64, len: u64) -> Result<(), MemoryError> {
        self.mmap.write().unwrap().unmap_object(start, len)
    }

    fn discard(&mut self, start: u64, len: u64) -> Result<(), MemoryError> {
        self.mmap.write().unwrap().discard(start, len)
    }

    fn object_at(&self, offset: u64) -> Option<(Arc<MemObject>, u64, Sharing)> {
        self.mmap.read().unwrap().object_at(offset)
    }
}

impl From<VMOwnedMemory> for VMMemory {
    fn from(mem: VMOwnedMemory) -> Self {
        Self(Box::new(mem))
    }
}

impl From<VMSharedMemory> for VMMemory {
    fn from(mem: VMSharedMemory) -> Self {
        Self(Box::new(mem))
    }
}

/// Represents linear memory that can be either owned or shared
#[derive(Debug)]
pub struct VMMemory(pub Box<dyn LinearMemory + Send + Sync + 'static>);

impl From<Box<dyn LinearMemory + Send + Sync + 'static>> for VMMemory {
    fn from(mem: Box<dyn LinearMemory + Send + Sync + 'static>) -> Self {
        Self(mem)
    }
}

impl LinearMemory for VMMemory {
    /// Returns the type for this memory.
    fn ty(&self) -> MemoryType {
        self.0.ty()
    }

    /// Returns the size of the memory in pages
    fn size(&self) -> Pages {
        self.0.size()
    }

    /// Grow memory by the specified amount of wasm pages.
    ///
    /// Returns `None` if memory can't be grown by the specified amount
    /// of wasm pages.
    fn grow(&mut self, delta: Pages) -> Result<Pages, MemoryError> {
        self.0.grow(delta)
    }

    /// Grows the memory to at least a minimum size. If the memory is already big enough
    /// for the min size then this function does nothing
    fn grow_at_least(&mut self, min_size: u64) -> Result<(), MemoryError> {
        self.0.grow_at_least(min_size)
    }

    /// Resets the memory down to a zero size
    fn reset(&mut self) -> Result<(), MemoryError> {
        self.0.reset()?;
        Ok(())
    }

    /// Returns the memory style for this memory.
    fn style(&self) -> MemoryStyle {
        self.0.style()
    }

    /// Return a `VMMemoryDefinition` for exposing the memory to compiled wasm code.
    fn vmmemory(&self) -> NonNull<VMMemoryDefinition> {
        self.0.vmmemory()
    }

    /// Attempts to clone this memory (if its cloneable)
    fn try_clone(&self) -> Result<Box<dyn LinearMemory + Send + Sync + 'static>, MemoryError> {
        self.0.try_clone()
    }

    /// Initialize memory with data
    unsafe fn initialize_with_data(&self, start: usize, data: &[u8]) -> Result<(), Trap> {
        unsafe { self.0.initialize_with_data(start, data) }
    }

    /// Copies this memory to a new memory
    fn copy(&self) -> Result<Box<dyn LinearMemory + Send + Sync + 'static>, MemoryError> {
        self.0.copy()
    }

    fn as_shared(&self) -> Result<VMSharedMemory, MemoryError> {
        self.0.as_shared()
    }

    // Add current thread to waiter list
    unsafe fn do_wait(
        &mut self,
        dst: u32,
        expected: ExpectedValue,
        timeout: Option<Duration>,
    ) -> Result<u32, WaiterError> {
        unsafe { self.0.do_wait(dst, expected, timeout) }
    }

    /// Notify waiters from the wait list. Return the number of waiters notified
    fn do_notify(&mut self, dst: u32, count: u32) -> u32 {
        self.0.do_notify(dst, count)
    }

    fn thread_conditions(&self) -> Option<&ThreadConditions> {
        self.0.thread_conditions()
    }

    fn backing(&self) -> MemoryBacking {
        self.0.backing()
    }

    fn may_fault(&self) -> bool {
        self.0.may_fault()
    }

    fn expect_faults(&self) {
        self.0.expect_faults();
    }

    fn copy_on_write(
        &self,
        scan: DirtyScan,
    ) -> Result<Box<dyn LinearMemory + Send + Sync + 'static>, MemoryError> {
        self.0.copy_on_write(scan)
    }

    fn map_object(
        &mut self,
        start: u64,
        len: u64,
        object: Arc<MemObject>,
        object_offset: u64,
        sharing: Sharing,
    ) -> Result<(), MemoryError> {
        self.0
            .map_object(start, len, object, object_offset, sharing)
    }

    fn unmap_object(&mut self, start: u64, len: u64) -> Result<(), MemoryError> {
        self.0.unmap_object(start, len)
    }

    fn discard(&mut self, start: u64, len: u64) -> Result<(), MemoryError> {
        self.0.discard(start, len)
    }

    fn object_at(&self, offset: u64) -> Option<(Arc<MemObject>, u64, Sharing)> {
        self.0.object_at(offset)
    }
}

impl VMMemory {
    /// Creates a new linear memory instance of the correct type with specified
    /// minimum and maximum number of wasm pages.
    ///
    /// This creates a `Memory` with owned metadata: this can be used to create a memory
    /// that will be imported into Wasm modules.
    pub fn new(memory: &MemoryType, style: &MemoryStyle) -> Result<Self, MemoryError> {
        Ok(if memory.shared {
            Self(Box::new(VMSharedMemory::new(memory, style)?))
        } else {
            Self(Box::new(VMOwnedMemory::new(memory, style)?))
        })
    }

    /// Like [`Self::new`], with the bytes in `backing`.
    pub fn new_with_backing(
        memory: &MemoryType,
        style: &MemoryStyle,
        backing: MemoryBacking,
    ) -> Result<Self, MemoryError> {
        Ok(if memory.shared {
            Self(Box::new(VMSharedMemory::new_with_backing(
                memory, style, backing,
            )?))
        } else {
            Self(Box::new(VMOwnedMemory::new_with_backing(
                memory, style, backing,
            )?))
        })
    }

    /// Like [`Self::from_definition`], with the bytes in `backing`.
    ///
    /// # Safety
    /// - `vm_memory_location` must point to a valid location in VM memory.
    pub unsafe fn from_definition_with_backing(
        memory: &MemoryType,
        style: &MemoryStyle,
        vm_memory_location: NonNull<VMMemoryDefinition>,
        backing: MemoryBacking,
    ) -> Result<Self, MemoryError> {
        unsafe {
            Ok(if memory.shared {
                Self(Box::new(VMSharedMemory::from_definition_with_backing(
                    memory,
                    style,
                    vm_memory_location,
                    backing,
                )?))
            } else {
                Self(Box::new(VMOwnedMemory::from_definition_with_backing(
                    memory,
                    style,
                    vm_memory_location,
                    backing,
                )?))
            })
        }
    }

    /// Returns the number of pages in the allocated memory block
    pub fn get_runtime_size(&self) -> u32 {
        self.0.size().0
    }

    /// Create a new linear memory instance with specified minimum and maximum number of wasm pages.
    ///
    /// This creates a `Memory` with metadata owned by a VM, pointed to by
    /// `vm_memory_location`: this can be used to create a local memory.
    ///
    /// # Safety
    /// - `vm_memory_location` must point to a valid location in VM memory.
    pub unsafe fn from_definition(
        memory: &MemoryType,
        style: &MemoryStyle,
        vm_memory_location: NonNull<VMMemoryDefinition>,
    ) -> Result<Self, MemoryError> {
        unsafe {
            Ok(if memory.shared {
                Self(Box::new(VMSharedMemory::from_definition(
                    memory,
                    style,
                    vm_memory_location,
                )?))
            } else {
                Self(Box::new(VMOwnedMemory::from_definition(
                    memory,
                    style,
                    vm_memory_location,
                )?))
            })
        }
    }

    /// Creates VMMemory from a custom implementation - the following into implementations
    /// are natively supported
    /// - VMOwnedMemory -> VMMemory
    /// - Box<dyn LinearMemory + 'static> -> VMMemory
    pub fn from_custom<IntoVMMemory>(memory: IntoVMMemory) -> Self
    where
        IntoVMMemory: Into<Self>,
    {
        memory.into()
    }

    /// Copies this memory to a new memory
    pub fn copy(&self) -> Result<Box<dyn LinearMemory + Send + Sync + 'static>, MemoryError> {
        LinearMemory::copy(self)
    }

    /// Attempts to clone this memory handle.
    pub fn try_clone(&self) -> Result<Self, MemoryError> {
        LinearMemory::try_clone(self).map(Self)
    }
}

#[doc(hidden)]
/// Default implementation to initialize memory with data
pub unsafe fn initialize_memory_with_data(
    memory: &VMMemoryDefinition,
    start: usize,
    data: &[u8],
) -> Result<(), Trap> {
    unsafe {
        let mem_slice = slice::from_raw_parts_mut(memory.base, memory.current_length);
        let end = start + data.len();
        let to_init = &mut mem_slice[start..end];
        to_init.copy_from_slice(data);

        Ok(())
    }
}

/// Represents memory that is used by the WebAssembly module
pub trait LinearMemory
where
    Self: std::fmt::Debug + Send,
{
    /// Returns the type for this memory.
    fn ty(&self) -> MemoryType;

    /// Returns the size of the memory in pages
    fn size(&self) -> Pages;

    /// Returns the memory style for this memory.
    fn style(&self) -> MemoryStyle;

    /// Grow memory by the specified amount of wasm pages.
    ///
    /// Returns `None` if memory can't be grown by the specified amount
    /// of wasm pages.
    fn grow(&mut self, delta: Pages) -> Result<Pages, MemoryError>;

    /// Grows the memory to at least a minimum size. If the memory is already big enough
    /// for the min size then this function does nothing
    fn grow_at_least(&mut self, _min_size: u64) -> Result<(), MemoryError> {
        Err(MemoryError::UnsupportedOperation {
            message: "grow_at_least() is not supported".to_string(),
        })
    }

    /// Resets the memory back to zero length
    fn reset(&mut self) -> Result<(), MemoryError> {
        Err(MemoryError::UnsupportedOperation {
            message: "reset() is not supported".to_string(),
        })
    }

    /// Return a `VMMemoryDefinition` for exposing the memory to compiled wasm code.
    fn vmmemory(&self) -> NonNull<VMMemoryDefinition>;

    /// Attempts to clone this memory (if its cloneable)
    fn try_clone(&self) -> Result<Box<dyn LinearMemory + Send + Sync + 'static>, MemoryError>;

    #[doc(hidden)]
    /// # Safety
    /// This function is unsafe because WebAssembly specification requires that data is always set at initialization time.
    /// It should be the implementors responsibility to make sure this respects the spec
    unsafe fn initialize_with_data(&self, start: usize, data: &[u8]) -> Result<(), Trap> {
        unsafe {
            let memory = self.vmmemory().as_ref();

            initialize_memory_with_data(memory, start, data)
        }
    }

    /// Copies this memory to a new memory
    fn copy(&self) -> Result<Box<dyn LinearMemory + Send + Sync + 'static>, MemoryError>;

    /// Returns a concrete shared memory handle if this memory is shared.
    fn as_shared(&self) -> Result<VMSharedMemory, MemoryError> {
        Err(MemoryError::MemoryNotShared)
    }

    /// Add current thread to the waiter hash, and wait until notified or timeout.
    /// Return 0 if the waiter has been notified, 1 if there was a value mismatch,
    /// or 2 if the timeout occurred.
    ///
    /// # Safety
    /// the destination address must be a valid offset within this memory. It must also
    /// be properly aligned for the expected value type; either 4-byte aligned for
    /// `ExpectedValue::U32` or 8-byte aligned for `ExpectedValue::u64`.
    unsafe fn do_wait(
        &mut self,
        _dst: u32,
        _expected: ExpectedValue,
        _timeout: Option<Duration>,
    ) -> Result<u32, WaiterError> {
        Err(WaiterError::Unimplemented)
    }

    /// Notify waiters from the wait list. Return the number of waiters notified
    fn do_notify(&mut self, _dst: u32, _count: u32) -> u32 {
        0
    }

    /// Access the internal atomics handler.
    ///
    /// Will be [`None`] if the memory does not support atomics.
    fn thread_conditions(&self) -> Option<&ThreadConditions> {
        None
    }

    /// What backs the bytes of this memory.
    fn backing(&self) -> MemoryBacking {
        MemoryBacking::Anonymous
    }

    /// Whether pages of this memory can fault on access (it maps a host
    /// file that may shrink). The engine then reads and writes the memory
    /// with `guarded_copy` only.
    fn may_fault(&self) -> bool {
        false
    }

    /// Guards this memory from now on, before anything that can fault is
    /// mapped: an access that already runs when a mapping comes is not
    /// guarded otherwise. Does nothing where the guarded copy is missing (no
    /// file is mapped there either).
    fn expect_faults(&self) {}

    /// Copies this memory for a fork. Where the host can, parent and copy
    /// then share their pages copy-on-write (see `WasmMmap::cow_copy`);
    /// otherwise, and by default, this is [`LinearMemory::copy`].
    ///
    /// The parent's mappings change, so no other thread may write this
    /// memory during the call: a caller with more than one running thread
    /// uses `copy`.
    fn copy_on_write(
        &self,
        _scan: DirtyScan,
    ) -> Result<Box<dyn LinearMemory + Send + Sync + 'static>, MemoryError> {
        self.copy()
    }

    /// Map `len` bytes of `object`, from `object_offset` on, over the guest
    /// bytes `start..start + len`, replacing what was there (the engine
    /// side of `mmap` with `MAP_FIXED`). `start`, `len` and `object_offset`
    /// are host page multiples and the range lies inside the memory.
    fn map_object(
        &mut self,
        _start: u64,
        _len: u64,
        _object: Arc<MemObject>,
        _object_offset: u64,
        _sharing: Sharing,
    ) -> Result<(), MemoryError> {
        Err(MemoryError::UnsupportedOperation {
            message: "map_object() is not supported".to_string(),
        })
    }

    /// Take the objects mapped over `start..start + len` out again: those
    /// bytes read as zero (the engine side of `munmap`).
    fn unmap_object(&mut self, _start: u64, _len: u64) -> Result<(), MemoryError> {
        Err(MemoryError::UnsupportedOperation {
            message: "unmap_object() is not supported".to_string(),
        })
    }

    /// Zero the bytes of `start..start + len` that no object is mapped
    /// over and give their pages back to the host (the engine side of
    /// `munmap` of private memory and `madvise(MADV_DONTNEED)`). `start`
    /// and `len` are host page multiples inside the memory.
    fn discard(&mut self, _start: u64, _len: u64) -> Result<(), MemoryError> {
        Err(MemoryError::UnsupportedOperation {
            message: "discard() is not supported".to_string(),
        })
    }

    /// The object behind the guest byte `offset`, the byte's offset in that
    /// object, and how it is mapped. `None` for anonymous bytes.
    fn object_at(&self, _offset: u64) -> Option<(Arc<MemObject>, u64, Sharing)> {
        None
    }
}
