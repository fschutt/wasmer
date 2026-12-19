//! The store's state for unwinding and rewinding the wasm stack.
//!
//! Code compiled with unwind support saves the frames of the wasm stack
//! here, one per function, and takes them back during a rewind. The layout
//! of a frame is described in `wasmer_types`.

use crate::{StoreObjects, VMExceptionObj, VMTag, store::InternalStoreHandle};
use std::{fmt, ptr::NonNull};
use wasmer_types::{
    RawValue, Type, UNWIND_FRAME_FLAG_NOT_A_SITE, UNWIND_FRAME_MAX_PAYLOAD,
    UNWIND_FRAME_PAYLOAD_OFFSET, UNWIND_FRAME_PAYLOAD_SIZE_OFFSET, UNWIND_FRAME_SITE_OFFSET,
    UNWIND_STATE_NORMAL, UNWIND_STATE_REWINDING, UNWIND_STATE_UNWINDING, UNWIND_STATE_WORD_OFFSET,
    UnwindError, UnwindException, UnwindFrame, UnwindPhase, UnwindSnapshot,
};

/// The unwind state of a store.
///
/// Instrumented code reads the state word through a pointer that every
/// `VMContext` of the store holds.
#[derive(Debug, Default)]
#[repr(C)]
pub struct VMUnwindState {
    /// One of the `UNWIND_STATE_*` values. Instrumented code reads it, so it
    /// stays the first field.
    state: u32,
    /// The saved frames. An unwind appends them, the innermost first. A
    /// rewind takes them from the end, the outermost first.
    frames: Vec<UnwindFrame>,
    /// The frame instrumented code reads during a rewind.
    current: Option<Box<[u128]>>,
}

const _: () = {
    assert!(std::mem::offset_of!(VMUnwindState, state) == UNWIND_STATE_WORD_OFFSET as usize);
};

impl VMUnwindState {
    /// What the wasm stack of the store is doing.
    pub fn phase(&self) -> UnwindPhase {
        UnwindPhase::from_state_word(self.state).unwrap_or(UnwindPhase::Normal)
    }

    /// The number of frames that are saved and not taken back.
    pub fn saved_frames(&self) -> usize {
        self.frames.len()
    }

    fn expect_phase(&self, expected: UnwindPhase) -> Result<(), UnwindError> {
        let found = self.phase();
        if found == expected {
            Ok(())
        } else {
            Err(UnwindError::WrongPhase { expected, found })
        }
    }

    /// Starts an unwind. Every instrumented function now saves its frame and
    /// returns.
    pub fn start_unwind(&mut self) -> Result<(), UnwindError> {
        self.expect_phase(UnwindPhase::Normal)?;
        self.frames.clear();
        self.current = None;
        self.state = UNWIND_STATE_UNWINDING;
        Ok(())
    }

    /// Ends an unwind and hands out the saved frames, the innermost first.
    pub fn finish_unwind(&mut self) -> Result<Vec<UnwindFrame>, UnwindError> {
        self.expect_phase(UnwindPhase::Unwinding)?;
        self.state = UNWIND_STATE_NORMAL;
        Ok(std::mem::take(&mut self.frames))
    }

    /// Starts a rewind of `frames`, which are in the order an unwind saved
    /// them.
    pub fn start_rewind(&mut self, frames: Vec<UnwindFrame>) -> Result<(), UnwindError> {
        self.expect_phase(UnwindPhase::Normal)?;
        self.frames = frames;
        self.current = None;
        self.state = UNWIND_STATE_REWINDING;
        Ok(())
    }

    /// Ends a rewind. Every saved frame must have been taken back.
    pub fn finish_rewind(&mut self) -> Result<(), UnwindError> {
        self.expect_phase(UnwindPhase::Rewinding)?;
        if !self.frames.is_empty() {
            return Err(UnwindError::FramesLeft {
                count: self.frames.len(),
            });
        }
        self.current = None;
        self.state = UNWIND_STATE_NORMAL;
        Ok(())
    }

    /// Drops every saved frame and lets the wasm stack run normally again.
    pub fn reset(&mut self) {
        self.frames.clear();
        self.current = None;
        self.state = UNWIND_STATE_NORMAL;
    }

    /// Saves a new frame and returns its address.
    ///
    /// The frame holds its header. The caller writes `payload_size` bytes of
    /// payload behind it.
    ///
    /// A caller that cannot save a frame passes the flag
    /// `UNWIND_FRAME_FLAG_NOT_A_SITE` and gets the error that names it.
    pub fn push_frame(
        &mut self,
        ident: u64,
        site: u32,
        payload_size: u32,
        flags: u32,
    ) -> Result<NonNull<u8>, UnwindError> {
        self.expect_phase(UnwindPhase::Unwinding)?;
        if flags & UNWIND_FRAME_FLAG_NOT_A_SITE != 0 {
            return Err(UnwindError::NotInstrumented {
                func_index: (ident >> 32) as u32,
            });
        }
        if payload_size > UNWIND_FRAME_MAX_PAYLOAD {
            return Err(UnwindError::FrameTooLarge { size: payload_size });
        }
        let bytes = UNWIND_FRAME_PAYLOAD_OFFSET as usize + payload_size as usize;
        let words = bytes.div_ceil(size_of::<u128>());
        self.frames.push(UnwindFrame {
            ident,
            flags,
            data: vec![0u128; words].into_boxed_slice(),
        });
        // The allocation of the box stays where it is when the vector grows.
        let data = &mut self.frames.last_mut().unwrap().data;
        let base = data.as_mut_ptr().cast::<u8>();
        // SAFETY: the header lies in the first word, which was just allocated.
        unsafe {
            base.add(UNWIND_FRAME_SITE_OFFSET as usize)
                .cast::<u32>()
                .write(site);
            base.add(UNWIND_FRAME_PAYLOAD_SIZE_OFFSET as usize)
                .cast::<u32>()
                .write(payload_size);
        }
        Ok(NonNull::new(base).unwrap())
    }

    /// Takes the next frame back and returns its address.
    ///
    /// The frame stays readable until the next call of this function or the
    /// end of the rewind.
    pub fn pop_frame(&mut self, ident: u64) -> Result<NonNull<u8>, UnwindError> {
        self.expect_phase(UnwindPhase::Rewinding)?;
        let func_index = (ident >> 32) as u32;
        let Some(frame) = self.frames.pop() else {
            return Err(UnwindError::NoFrame { func_index });
        };
        if frame.ident != ident {
            let found_func_index = (frame.ident >> 32) as u32;
            self.frames.push(frame);
            return Err(UnwindError::FrameMismatch {
                func_index,
                found_func_index,
            });
        }
        let data = self.current.insert(frame.data);
        Ok(NonNull::new(data.as_mut_ptr().cast::<u8>()).unwrap())
    }
}

/// Keeps a [`VMUnwindState`] at an address that never changes.
///
/// Every `VMContext` of the store holds this address.
pub(crate) struct VMUnwindStateBox {
    ptr: NonNull<VMUnwindState>,
}

// SAFETY: the state is plain data. It is only written through `&mut self` or
// by instrumented code, which runs while the store is borrowed mutably.
unsafe impl Send for VMUnwindStateBox {}
// SAFETY: as above.
unsafe impl Sync for VMUnwindStateBox {}

impl VMUnwindStateBox {
    pub(crate) fn as_ptr(&self) -> *mut VMUnwindState {
        self.ptr.as_ptr()
    }

    pub(crate) fn get(&self) -> &VMUnwindState {
        // SAFETY: the pointer is valid for as long as `self` lives.
        unsafe { self.ptr.as_ref() }
    }

    pub(crate) fn get_mut(&mut self) -> &mut VMUnwindState {
        // SAFETY: as above, and `self` is borrowed mutably.
        unsafe { self.ptr.as_mut() }
    }
}

impl Default for VMUnwindStateBox {
    fn default() -> Self {
        let ptr = Box::into_raw(Box::<VMUnwindState>::default());
        Self {
            // SAFETY: a box is never null.
            ptr: unsafe { NonNull::new_unchecked(ptr) },
        }
    }
}

impl Drop for VMUnwindStateBox {
    fn drop(&mut self) {
        // SAFETY: the pointer came from `Box::into_raw` and is dropped once.
        drop(unsafe { Box::from_raw(self.ptr.as_ptr()) });
    }
}

impl fmt::Debug for VMUnwindStateBox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.get().fmt(f)
    }
}

impl StoreObjects {
    /// What the wasm stack of this store is doing.
    pub fn unwind_phase(&self) -> UnwindPhase {
        self.unwind_state().phase()
    }

    /// Starts an unwind of the wasm stack.
    ///
    /// A host function calls this and returns. Every instrumented function on
    /// the wasm stack then saves its frame and returns to its caller, until
    /// the host is reached. The host ends the unwind with
    /// [`Self::unwind_finish`].
    pub fn unwind_start(&mut self) -> Result<(), UnwindError> {
        self.unwind_state_mut().start_unwind()
    }

    /// Ends an unwind and returns the saved wasm stack.
    pub fn unwind_finish(&mut self) -> Result<UnwindSnapshot, UnwindError> {
        let frames = self.unwind_state_mut().finish_unwind()?;
        let exceptions = self
            .exception_objects()
            .iter()
            .map(|exception| {
                let tag = exception.tag();
                let params: Box<[Type]> = tag.get(self).signature.params().into();
                // SAFETY: the payload lives as long as the exception object.
                // Nothing writes to it while the store is borrowed here.
                let payload = unsafe { exception.payload().as_ref() }
                    .iter()
                    // SAFETY: every bit pattern is a valid `u128`.
                    .map(|raw| unsafe { raw.u128 })
                    .collect();
                UnwindException {
                    tag: tag.index() as u32,
                    params,
                    payload,
                }
            })
            .collect();
        // SAFETY: the frames were saved by instrumented code through
        // `wasmer_vm_unwind_push` and were not changed since.
        Ok(unsafe { UnwindSnapshot::from_parts(self.id(), frames, exceptions) })
    }

    /// Starts a rewind of `snapshot`.
    ///
    /// The host then calls the function again that it called when the unwind
    /// began. Every instrumented function takes its frame back and calls on,
    /// until the host function that started the unwind is reached again. That
    /// function ends the rewind with [`Self::rewind_finish`].
    ///
    /// A snapshot of another store brings its exception objects along. They
    /// keep their indices, so this store must not hold any yet.
    pub fn rewind_start(&mut self, snapshot: &UnwindSnapshot) -> Result<(), UnwindError> {
        self.unwind_state().expect_phase(UnwindPhase::Normal)?;
        if snapshot.store_id() != self.id() {
            if snapshot.is_store_bound() {
                return Err(UnwindError::StoreBound);
            }
            self.install_exceptions(snapshot.exceptions())?;
        }
        self.unwind_state_mut()
            .start_rewind(snapshot.frames().to_vec())
    }

    /// Ends a rewind. The wasm stack runs normally again.
    pub fn rewind_finish(&mut self) -> Result<(), UnwindError> {
        self.unwind_state_mut().finish_rewind()
    }

    /// Gives up an unwind or a rewind and drops the saved frames.
    pub fn unwind_reset(&mut self) {
        self.unwind_state_mut().reset();
    }

    fn install_exceptions(&mut self, exceptions: &[UnwindException]) -> Result<(), UnwindError> {
        if exceptions.is_empty() {
            return Ok(());
        }
        if !self.exception_objects().is_empty() {
            return Err(UnwindError::ExceptionsPresent);
        }
        for exception in exceptions {
            let index = (exception.tag as usize).wrapping_sub(1);
            let matches = self
                .tag_objects()
                .get(index)
                .is_some_and(|tag| tag.signature.params() == &*exception.params);
            if !matches {
                return Err(UnwindError::TagMismatch { tag: exception.tag });
            }
        }
        for exception in exceptions {
            let tag = InternalStoreHandle::<VMTag>::from_index(exception.tag as usize).unwrap();
            let payload: Box<[RawValue]> = exception
                .payload
                .iter()
                .map(|value| RawValue { u128: *value })
                .collect();
            let object = VMExceptionObj::from_saved_payload(tag, payload);
            InternalStoreHandle::new(self, object);
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "unwind_test.rs"]
mod tests;
