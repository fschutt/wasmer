// Part of the logic, here, is borrowed as-is from rust's stdlib.

use crate::{InternalStoreHandle, VMContext, VMExceptionObj};
use wasmer_types::TagIndex;

mod dwarf;

cfg_select! {
    all(windows, target_arch = "x86_64") => {
        mod windows;
        pub use windows::*;
    }
    any(target_env = "msvc", target_family = "wasm") => {
        /// The implementation of Wasmer's personality function.
        ///
        /// # Safety
        ///
        /// Performs libunwind unwinding magic.
        pub unsafe fn wasmer_eh_personality() {
            panic!()
        }

        /// The second stage of the personality function. See module level documentation
        /// for an explanation of the exact procedure used during unwinding.
        ///
        /// # Safety
        ///
        /// Does pointer accesses, which must be valid.
        pub unsafe fn wasmer_eh_personality2() {
            panic!()
        }

        pub unsafe fn read_exnref(_exception: *mut std::ffi::c_void) -> u32 {
            panic!()
        }

        /// # Safety
        ///
        /// Performs libunwind unwinding magic. Highly unsafe.
        pub unsafe fn throw(_ctx: &crate::StoreObjects, _exnref: u32) -> ! {
            panic!()
        }

        /// Given a pointer to a caught exception, return the exnref contained within.
        ///
        /// # Safety
        ///
        /// `exception` must be a pointer the platform-specific exception type; this is
        /// `UwExceptionWrapper` for gcc.
        pub unsafe fn delete_exception(_exception: *mut std::ffi::c_void) {
            panic!()
        }
    }
    target_family = "unix" => {
        // gcc-like eh-personality mechanisms.
        mod gcc;
        pub use gcc::*;
    }
    _ => {
        // Targets that don't support unwinding.
        // - os=none ("bare metal" targets)
        // - os=uefi
        // - os=espidf
        // - os=hermit
        // - nvptx64-nvidia-cuda
        // - arch=avr
    }
}

const CATCH_ALL_TAG_VALUE: i32 = i32::MAX;
// This constant is not reflected in the generated code, but the switch block
// has a default action of rethrowing the exception, which this value should
// trigger.
const NO_MATCH_FOUND_TAG_VALUE: i32 = i32::MAX - 1;

/// What the first stage tells the second one of the frame that catches.
#[repr(C)]
pub struct CurrentFrameInfo {
    pub catch_tags: Vec<u32>,
    pub has_catch_all: bool,
}

/// The local tag of `frame` that the exception has.
///
/// # Safety
///
/// `vmctx` is the context of the frame, and `exnref` lives in its store.
#[cfg_attr(any(target_env = "msvc", target_family = "wasm"), allow(dead_code))]
unsafe fn matching_tag(vmctx: *mut VMContext, exnref: u32, frame: CurrentFrameInfo) -> i32 {
    unsafe {
        let instance = (*vmctx).instance();
        let exn = exn_obj_from_exnref(vmctx, exnref);

        for tag in frame.catch_tags {
            let unique_tag = instance.shared_tag_ptr(TagIndex::from_u32(tag)).index();
            if unique_tag == (*exn).tag_index() {
                return tag as i32;
            }
        }

        if frame.has_catch_all {
            CATCH_ALL_TAG_VALUE
        } else {
            NO_MATCH_FOUND_TAG_VALUE
        }
    }
}

pub(crate) fn exn_obj_from_exnref(vmctx: *mut VMContext, exnref: u32) -> *mut VMExceptionObj {
    let instance = unsafe { (*vmctx).instance_mut() };
    let exnref = InternalStoreHandle::<VMExceptionObj>::from_index(exnref as usize).unwrap();
    let exn = exnref.get_mut(instance.context_mut());
    exn as *mut VMExceptionObj
}
