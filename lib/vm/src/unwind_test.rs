use super::*;
use wasmer_types::{FunctionType, TagKind, UNWIND_FRAME_FLAG_STORE_BOUND, unwind_frame_ident};

const PAYLOAD: usize = UNWIND_FRAME_PAYLOAD_OFFSET as usize;

fn ident(func_index: u32) -> u64 {
    unwind_frame_ident(0xabcd_0123, func_index)
}

/// Reads a `u32` at `offset` of a frame.
fn read_u32(frame: NonNull<u8>, offset: usize) -> u32 {
    // SAFETY: the tests only read inside the frames they asked for.
    unsafe { frame.as_ptr().add(offset).cast::<u32>().read_unaligned() }
}

/// Writes a `u32` at `offset` of a frame.
fn write_u32(frame: NonNull<u8>, offset: usize, value: u32) {
    // SAFETY: the tests only write inside the frames they asked for.
    unsafe {
        frame
            .as_ptr()
            .add(offset)
            .cast::<u32>()
            .write_unaligned(value)
    }
}

fn number_tag(store: &mut StoreObjects) -> InternalStoreHandle<VMTag> {
    let signature = FunctionType::new(vec![Type::I32], vec![]);
    InternalStoreHandle::new(store, VMTag::new(TagKind::Exception, signature))
}

#[test]
fn a_rewind_returns_the_saved_frames_outermost_first() {
    let mut state = VMUnwindState::default();
    assert_eq!(state.phase(), UnwindPhase::Normal);

    state.start_unwind().unwrap();
    assert_eq!(state.phase(), UnwindPhase::Unwinding);
    let inner = state.push_frame(ident(7), 3, 8, 0).unwrap();
    write_u32(inner, PAYLOAD, 0x1122_3344);
    write_u32(inner, PAYLOAD + 4, 0x5566_7788);
    let outer = state.push_frame(ident(2), 1, 4, 0).unwrap();
    write_u32(outer, PAYLOAD, 99);
    let frames = state.finish_unwind().unwrap();
    assert_eq!(frames.len(), 2);
    assert_eq!(state.phase(), UnwindPhase::Normal);
    assert_eq!(state.saved_frames(), 0);

    state.start_rewind(frames).unwrap();
    assert_eq!(state.phase(), UnwindPhase::Rewinding);
    let first = state.pop_frame(ident(2)).unwrap();
    assert_eq!(read_u32(first, UNWIND_FRAME_SITE_OFFSET as usize), 1);
    assert_eq!(
        read_u32(first, UNWIND_FRAME_PAYLOAD_SIZE_OFFSET as usize),
        4
    );
    assert_eq!(read_u32(first, PAYLOAD), 99);
    let second = state.pop_frame(ident(7)).unwrap();
    assert_eq!(read_u32(second, UNWIND_FRAME_SITE_OFFSET as usize), 3);
    assert_eq!(
        read_u32(second, UNWIND_FRAME_PAYLOAD_SIZE_OFFSET as usize),
        8
    );
    assert_eq!(read_u32(second, PAYLOAD), 0x1122_3344);
    assert_eq!(read_u32(second, PAYLOAD + 4), 0x5566_7788);
    state.finish_rewind().unwrap();
    assert_eq!(state.phase(), UnwindPhase::Normal);
}

#[test]
fn the_same_frames_rewind_twice() {
    let mut state = VMUnwindState::default();
    state.start_unwind().unwrap();
    let frame = state.push_frame(ident(1), 0, 4, 0).unwrap();
    write_u32(frame, PAYLOAD, 41);
    let frames = state.finish_unwind().unwrap();

    for _ in 0..2 {
        state.start_rewind(frames.clone()).unwrap();
        let frame = state.pop_frame(ident(1)).unwrap();
        assert_eq!(read_u32(frame, PAYLOAD), 41);
        state.finish_rewind().unwrap();
    }
}

#[test]
fn a_frame_of_another_function_is_refused() {
    let mut state = VMUnwindState::default();
    state.start_unwind().unwrap();
    state.push_frame(ident(5), 0, 0, 0).unwrap();
    let frames = state.finish_unwind().unwrap();

    state.start_rewind(frames).unwrap();
    assert_eq!(
        state.pop_frame(ident(6)),
        Err(UnwindError::FrameMismatch {
            func_index: 6,
            found_func_index: 5,
        })
    );
    // The frame is still there for the function that saved it.
    assert_eq!(state.saved_frames(), 1);
    state.pop_frame(ident(5)).unwrap();
    assert_eq!(
        state.pop_frame(ident(5)),
        Err(UnwindError::NoFrame { func_index: 5 })
    );
}

#[test]
fn a_frame_of_another_module_is_refused() {
    let mut state = VMUnwindState::default();
    state.start_unwind().unwrap();
    state.push_frame(unwind_frame_ident(1, 5), 0, 0, 0).unwrap();
    let frames = state.finish_unwind().unwrap();

    state.start_rewind(frames).unwrap();
    assert!(state.pop_frame(unwind_frame_ident(2, 5)).is_err());
}

#[test]
fn a_rewind_with_frames_left_does_not_finish() {
    let mut state = VMUnwindState::default();
    state.start_unwind().unwrap();
    state.push_frame(ident(1), 0, 0, 0).unwrap();
    state.push_frame(ident(2), 0, 0, 0).unwrap();
    let frames = state.finish_unwind().unwrap();

    state.start_rewind(frames).unwrap();
    state.pop_frame(ident(2)).unwrap();
    assert_eq!(
        state.finish_rewind(),
        Err(UnwindError::FramesLeft { count: 1 })
    );
    assert_eq!(state.phase(), UnwindPhase::Rewinding);
    state.reset();
    assert_eq!(state.phase(), UnwindPhase::Normal);
    assert_eq!(state.saved_frames(), 0);
}

#[test]
fn frames_are_only_saved_while_unwinding() {
    let mut state = VMUnwindState::default();
    assert_eq!(
        state.push_frame(ident(1), 0, 0, 0),
        Err(UnwindError::WrongPhase {
            expected: UnwindPhase::Unwinding,
            found: UnwindPhase::Normal,
        })
    );
    assert_eq!(
        state.pop_frame(ident(1)),
        Err(UnwindError::WrongPhase {
            expected: UnwindPhase::Rewinding,
            found: UnwindPhase::Normal,
        })
    );
    state.start_unwind().unwrap();
    assert!(state.start_unwind().is_err());
    assert!(state.start_rewind(Vec::new()).is_err());
    assert!(state.finish_rewind().is_err());
}

#[test]
fn code_that_cannot_save_a_frame_gets_an_error() {
    let mut state = VMUnwindState::default();
    state.start_unwind().unwrap();
    assert_eq!(
        state.push_frame(ident(9), 0, 0, UNWIND_FRAME_FLAG_NOT_A_SITE),
        Err(UnwindError::NotInstrumented { func_index: 9 })
    );
    assert_eq!(state.saved_frames(), 0);
}

#[test]
fn an_oversized_frame_is_refused() {
    let mut state = VMUnwindState::default();
    state.start_unwind().unwrap();
    let size = UNWIND_FRAME_MAX_PAYLOAD + 1;
    assert_eq!(
        state.push_frame(ident(1), 0, size, 0),
        Err(UnwindError::FrameTooLarge { size })
    );
    assert_eq!(state.saved_frames(), 0);
}

#[test]
fn the_state_keeps_its_address_when_the_store_moves() {
    let store = StoreObjects::default();
    let before = store.unwind_state_ptr();
    let moved = Box::new(store);
    assert_eq!(before, moved.unwind_state_ptr());
}

#[test]
fn a_snapshot_of_another_store_brings_its_exceptions() {
    let mut parent = StoreObjects::default();
    let tag = number_tag(&mut parent);
    let payload = vec![RawValue { u128: 5 }].into_boxed_slice();
    let exception = VMExceptionObj::new(tag, payload);
    InternalStoreHandle::new(&mut parent, exception);

    parent.unwind_start().unwrap();
    let frame = parent
        .unwind_state_mut()
        .push_frame(ident(3), 2, 4, 0)
        .unwrap();
    // The frame holds the exnref of the exception: its index in the store.
    write_u32(frame, PAYLOAD, 1);
    let snapshot = parent.unwind_finish().unwrap();
    assert!(!snapshot.is_store_bound());
    assert_eq!(snapshot.frames().len(), 1);
    assert_eq!(snapshot.exceptions().len(), 1);

    let mut child = StoreObjects::default();
    number_tag(&mut child);
    child.rewind_start(&snapshot).unwrap();
    assert_eq!(child.unwind_phase(), UnwindPhase::Rewinding);
    assert_eq!(child.exception_objects().len(), 1);
    let copied = &child.exception_objects()[0];
    assert_eq!(copied.tag().index(), tag.index());
    // SAFETY: the payload lives as long as the exception object.
    let values = unsafe { copied.payload().as_ref() };
    // SAFETY: the payload was written as a `u128`.
    assert_eq!(unsafe { values[0].u128 }, 5);
    let frame = child.unwind_state_mut().pop_frame(ident(3)).unwrap();
    assert_eq!(read_u32(frame, PAYLOAD), 1);
    child.rewind_finish().unwrap();

    // The parent rewinds the same snapshot and keeps its own exceptions.
    parent.rewind_start(&snapshot).unwrap();
    assert_eq!(parent.exception_objects().len(), 1);
    parent.unwind_state_mut().pop_frame(ident(3)).unwrap();
    parent.rewind_finish().unwrap();
}

#[test]
fn a_store_without_the_tag_refuses_the_snapshot() {
    let mut parent = StoreObjects::default();
    let tag = number_tag(&mut parent);
    let payload = vec![RawValue { u128: 5 }].into_boxed_slice();
    InternalStoreHandle::new(&mut parent, VMExceptionObj::new(tag, payload));
    parent.unwind_start().unwrap();
    let snapshot = parent.unwind_finish().unwrap();

    let mut empty = StoreObjects::default();
    assert_eq!(
        empty.rewind_start(&snapshot),
        Err(UnwindError::TagMismatch { tag: 1 })
    );
    assert_eq!(empty.unwind_phase(), UnwindPhase::Normal);

    let mut other = StoreObjects::default();
    let signature = FunctionType::new(vec![Type::I64], vec![]);
    InternalStoreHandle::new(&mut other, VMTag::new(TagKind::Exception, signature));
    assert_eq!(
        other.rewind_start(&snapshot),
        Err(UnwindError::TagMismatch { tag: 1 })
    );
    assert!(other.exception_objects().is_empty());
}

#[test]
fn a_store_with_exceptions_refuses_a_snapshot_with_exceptions() {
    let mut parent = StoreObjects::default();
    let tag = number_tag(&mut parent);
    let payload = vec![RawValue { u128: 5 }].into_boxed_slice();
    InternalStoreHandle::new(&mut parent, VMExceptionObj::new(tag, payload));
    parent.unwind_start().unwrap();
    let snapshot = parent.unwind_finish().unwrap();

    let mut busy = StoreObjects::default();
    let tag = number_tag(&mut busy);
    let payload = vec![RawValue { u128: 6 }].into_boxed_slice();
    InternalStoreHandle::new(&mut busy, VMExceptionObj::new(tag, payload));
    assert_eq!(
        busy.rewind_start(&snapshot),
        Err(UnwindError::ExceptionsPresent)
    );
}

#[test]
fn a_frame_with_host_references_stays_in_its_store() {
    let mut parent = StoreObjects::default();
    parent.unwind_start().unwrap();
    parent
        .unwind_state_mut()
        .push_frame(ident(1), 0, 8, UNWIND_FRAME_FLAG_STORE_BOUND)
        .unwrap();
    let snapshot = parent.unwind_finish().unwrap();
    assert!(snapshot.is_store_bound());

    let mut child = StoreObjects::default();
    assert_eq!(child.rewind_start(&snapshot), Err(UnwindError::StoreBound));

    parent.rewind_start(&snapshot).unwrap();
    parent.unwind_state_mut().pop_frame(ident(1)).unwrap();
    parent.rewind_finish().unwrap();
}
