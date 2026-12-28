//! Exceptions of wasm on 64-bit Windows.
//!
//! The two stages are those of the other systems, see `gcc.rs`: a landing pad
//! gets the exception and asks [`wasmer_eh_personality2`] which of its tags it
//! is. The way there is another one. Windows would search a frame by calling
//! a handler that the frame names, and it ends the process for an exception
//! that nobody takes. So [`throw`] walks the frames itself, with the records
//! that Windows needs to walk them anyway, and goes to the landing pad.
//!
//! It walks only the frames of generated code that lie directly above it. The
//! first frame of the host behind them ends the walk, so no frame of the host
//! is left without its destructors, and the exception becomes a trap there.

use std::ffi::c_void;
use std::ptr::null_mut;

use windows_sys::Win32::System::Diagnostics::Debug::{
    CONTEXT, IMAGE_RUNTIME_FUNCTION_ENTRY, RtlCaptureContext, RtlLookupFunctionEntry,
    RtlPcToFileHeader, RtlRestoreContext, RtlVirtualUnwind, UNW_FLAG_NHANDLER,
};

use wasmer_types::UNWIND_TABLE_MARK;

use super::dwarf::eh::{self, EHAction, EHContext};
use super::{CurrentFrameInfo, matching_tag};
use crate::{InternalStoreHandle, StoreHandle, StoreObjects, VMContext, VMExceptionRef};

/// An exception on its way to a landing pad.
struct Exception {
    exnref: u32,
    /// What the second stage has to know of the frame that catches.
    frame: Option<CurrentFrameInfo>,
}

/// Where the walk ended.
struct Landing {
    pad: usize,
    /// `None` when the landing pad takes every exception.
    frame: Option<CurrentFrameInfo>,
}

/// Windows wants the registers at a multiple of 16.
#[repr(C, align(16))]
struct Registers(CONTEXT);

/// The first stage is part of [`throw`] here, and nothing calls this function.
///
/// # Safety
///
/// It touches nothing.
pub unsafe extern "C" fn wasmer_eh_personality() {
    std::process::abort();
}

/// The second stage: which of the tags of the landing pad the exception has.
///
/// # Safety
///
/// `vmctx` is the context of the frame that catches, and `exception` came to
/// its landing pad.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wasmer_eh_personality2(
    vmctx: *mut VMContext,
    exception: *mut c_void,
) -> i32 {
    unsafe {
        let exception = &mut *exception.cast::<Exception>();
        let Some(frame) = exception.frame.take() else {
            unreachable!("the second stage without a first one");
        };
        matching_tag(vmctx, exception.exnref, frame)
    }
}

/// # Safety
///
/// `exception` is null or came to a landing pad and was not deleted.
pub unsafe fn read_exnref(exception: *mut c_void) -> u32 {
    if exception.is_null() {
        0
    } else {
        unsafe { (*exception.cast::<Exception>()).exnref }
    }
}

/// # Safety
///
/// As for [`read_exnref`]; nobody uses the exception afterwards.
pub unsafe fn delete_exception(exception: *mut c_void) {
    if !exception.is_null() {
        drop(unsafe { Box::from_raw(exception.cast::<Exception>()) });
    }
}

/// Goes to the landing pad that takes the exception, or ends in a trap.
///
/// # Safety
///
/// Generated code called the host directly, and the frames of the host in
/// between have nothing to drop.
pub unsafe fn throw(ctx: &StoreObjects, exnref: u32) -> ! {
    if exnref == 0 {
        unsafe {
            crate::raise_lib_trap(crate::Trap::lib(
                wasmer_types::TrapCode::UninitializedExnRef,
            ))
        }
    }

    unsafe {
        let mut registers: Registers = std::mem::zeroed();
        RtlCaptureContext(&mut registers.0);
        if let Some(landing) = walk(&mut registers.0) {
            // One means that the second stage has to look at the tags.
            registers.0.Rdx = u64::from(landing.frame.is_some());
            registers.0.Rip = landing.pad as u64;
            registers.0.Rax = Box::into_raw(Box::new(Exception {
                exnref,
                frame: landing.frame,
            })) as u64;
            RtlRestoreContext(&registers.0, null_mut());
            // It does not come back.
            std::process::abort();
        }

        let exnref = VMExceptionRef(StoreHandle::from_internal(
            ctx.id(),
            InternalStoreHandle::from_index(exnref as usize).unwrap(),
        ));
        crate::raise_lib_trap(crate::Trap::uncaught_exception(exnref, ctx))
    }
}

/// Unwinds `registers` to the first frame that has a landing pad for the call
/// it is in.
unsafe fn walk(registers: &mut CONTEXT) -> Option<Landing> {
    let mut generated = false;
    loop {
        let mut image = null_mut();
        let in_host =
            !unsafe { RtlPcToFileHeader(registers.Rip as *const c_void, &mut image) }.is_null();
        if in_host && generated {
            return None;
        }
        generated = !in_host;

        let mut base = 0;
        let entry = unsafe { RtlLookupFunctionEntry(registers.Rip, &mut base, null_mut()) };
        // Every function that calls another one has a record.
        let function = unsafe { entry.as_ref() }?;
        if generated && let Some(landing) = unsafe { landing(base, function, registers.Rip) } {
            return Some(landing);
        }

        let below = registers.Rsp;
        let (mut data, mut frame) = (null_mut(), 0);
        unsafe {
            RtlVirtualUnwind(
                UNW_FLAG_NHANDLER,
                base,
                registers.Rip,
                entry,
                registers,
                &mut data,
                &mut frame,
                null_mut(),
            )
        };
        if registers.Rip == 0 || registers.Rsp <= below {
            return None;
        }
    }
}

/// The landing pad of a function of generated code for the call that returns to
/// `ip`.
///
/// The compiler puts its table behind the record of Windows: the mark, the
/// length of the table, and the table.
unsafe fn landing(base: u64, function: &IMAGE_RUNTIME_FUNCTION_ENTRY, ip: u64) -> Option<Landing> {
    let start = (base + u64::from(function.BeginAddress)) as *const u8;
    let table = unsafe {
        let record = (base + u64::from(function.Anonymous.UnwindInfoAddress)) as *const u8;
        let codes = usize::from(*record.add(2)).next_multiple_of(2);
        let trailer = record.add(4 + 2 * codes);
        if trailer.cast::<u32>().read_unaligned() != UNWIND_TABLE_MARK
            || trailer.add(4).cast::<u32>().read_unaligned() == 0
        {
            return None;
        }
        trailer.add(8)
    };

    let context = EHContext {
        // The return address can be the first byte behind the range of the
        // call.
        ip: (ip - 1) as *const u8,
        func_start: start,
        get_text_start: &|| start,
        get_data_start: &|| start,
    };
    let (pad, frame) = match unsafe { eh::find_eh_action(table, &context) } {
        Ok(EHAction::CatchAll { lpad }) => (lpad, None),
        Ok(EHAction::CatchSpecific { lpad, tags }) => (
            lpad,
            Some(CurrentFrameInfo {
                catch_tags: tags,
                has_catch_all: false,
            }),
        ),
        Ok(EHAction::CatchSpecificOrAll { lpad, tags }) => (
            lpad,
            Some(CurrentFrameInfo {
                catch_tags: tags,
                has_catch_all: true,
            }),
        ),
        Ok(EHAction::None | EHAction::Terminate) | Err(()) => return None,
    };
    Some(Landing {
        pad: pad as usize,
        frame,
    })
}
