// This file contains code from external sources.
// Attributions: https://github.com/wasmerio/wasmer/blob/main/docs/ATTRIBUTIONS.md

//! Memory management for linear memories.
//!
//! `Memory` is to WebAssembly linear memories what `Table` is to WebAssembly tables.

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
use std::sync::{Arc, RwLock};
use std::time::Duration;
use wasmer_types::{Bytes, MemoryError, MemoryStyle, MemoryType, Pages, WASM_PAGE_SIZE};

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
    /// With [`MemoryBacking::Object`]: the object behind every guest byte
    /// that no segment covers, mapped `MAP_SHARED` at the same offset over
    /// `[0, bound)`. No other memory maps it.
    base: Option<Arc<MemObject>>,
    /// Objects mapped over parts of the memory (sorted by start, disjoint,
    /// inside the current size).
    segments: Vec<Segment>,
}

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
            match &self.base {
                // The bytes live in the object: map it again, nothing to copy.
                Some(base) => {
                    if base.len() < new_bytes {
                        base.set_len(new_bytes).map_err(MemoryError::Region)?;
                    }
                    Self::map_base(&mut new_mmap, base, new_bytes, new_bytes)?;
                }
                None => copy_gaps(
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
                    new_mmap.as_mut_slice()[s.start..s.end()]
                        .copy_from_slice(&self.alloc.as_slice()[s.start..s.end()]);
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
        let base = match &self.base {
            Some(own) => {
                let object = Arc::new(MemObject::new(own.len()).map_err(MemoryError::Region)?);
                Self::map_base(&mut alloc, &object, self.bound, accessible)?;
                Some(object)
            }
            None => None,
        };
        let shared: Vec<Segment> = self
            .segments
            .iter()
            .filter(|s| s.sharing == Sharing::Shared)
            .cloned()
            .collect();
        let spans: Vec<(usize, usize)> = shared.iter().map(|s| (s.start, s.len)).collect();
        copy_gaps(
            self.alloc.as_slice_arbitary(accessible),
            alloc.as_mut_slice_arbitrary(accessible),
            &spans,
        );
        for s in &shared {
            Self::map_segment(&mut alloc, s)?;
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
            base,
            segments: shared,
        })
    }

    fn backing(&self) -> MemoryBacking {
        if self.base.is_some() {
            MemoryBacking::Object
        } else {
            MemoryBacking::Anonymous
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
            match &self.base {
                Some(base) => {
                    base.zero(cut_start, cut_len).map_err(MemoryError::Region)?;
                    self.alloc
                        .map_object_fixed(
                            cut_start,
                            cut_len,
                            base,
                            cut_start,
                            Sharing::Shared,
                            true,
                        )
                        .map_err(MemoryError::Region)?;
                }
                None => self
                    .alloc
                    .map_anon_fixed(cut_start, cut_len, true)
                    .map_err(MemoryError::Region)?,
            }
        }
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
        let base = self.base.as_ref().filter(|_| offset < self.bound)?;
        Some((base.clone(), offset as u64, Sharing::Private))
    }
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
            let base = match backing {
                MemoryBacking::Anonymous => None,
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
                    Some(object)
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
                base,
                segments: Vec::new(),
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
        VMSharedMemory {
            mmap: Arc::new(RwLock::new(self.mmap)),
            config: self.config,
            conditions: ThreadConditions::new(),
        }
    }

    /// Copies this memory to a new memory
    pub fn copy(&self) -> Result<Self, MemoryError> {
        Ok(Self {
            mmap: self.mmap.copy()?,
            config: self.config.clone(),
        })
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
}

impl VMSharedMemory {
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
        let guard = self.mmap.read().unwrap();
        Ok(Self {
            mmap: Arc::new(RwLock::new(guard.copy()?)),
            config: self.config.clone(),
            conditions: ThreadConditions::new(),
        })
    }
}

impl LinearMemory for VMSharedMemory {
    /// Returns the type for this memory.
    fn ty(&self) -> MemoryType {
        let minimum = {
            let guard = self.mmap.read().unwrap();
            guard.size()
        };
        self.config.ty(minimum)
    }

    /// Returns the size of the memory in pages
    fn size(&self) -> Pages {
        let guard = self.mmap.read().unwrap();
        guard.size()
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
        let guard = self.mmap.read().unwrap();
        guard.vm_memory_definition.as_ptr()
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

    /// The object behind the guest byte `offset`, the byte's offset in that
    /// object, and how it is mapped. `None` for anonymous bytes.
    fn object_at(&self, _offset: u64) -> Option<(Arc<MemObject>, u64, Sharing)> {
        None
    }
}
