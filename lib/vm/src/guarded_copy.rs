//! Copies of guest memory that survive a fault.
//!
//! A memory that maps a host file can fault where the file no longer
//! reaches (another process truncated it): the host raises `SIGBUS` on the
//! access. Wasm code that touches such a page traps like an out-of-bounds
//! access. The engine's own copies of such memory (a syscall reading a
//! buffer, a fork copying a private file mapping) go through
//! [`guarded_copy`] instead: the trap handler sees the fault inside its
//! copy loop and resumes at a landing that reports it, so the copy fails
//! with an error instead of taking the host down.
//!
//! The copy loop is a few instructions of assembly with three exported
//! labels (start and end of the instructions that may fault, and the
//! landing), the same scheme as a kernel's exception table.

/// Whether this host has the guarded copy. Without it, nothing may map
/// memory that can fault (the caller refuses the mapping).
pub const SUPPORTED: bool = cfg!(any(
    all(
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "freebsd"
        ),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(
        target_vendor = "apple",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
));

/// The guarded copy faulted: some bytes of the range were not readable or
/// not writable. A prefix of the range may have been copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyFault;

/// Copy `len` bytes from `src` to `dst`, which must not overlap. A fault
/// on either side ends the copy with [`CopyFault`].
///
/// # Safety
/// Both ranges must be mapped address space that nothing else in the
/// process relies on being unmapped (guest memory). Without
/// [`SUPPORTED`], this is a plain copy and a fault is fatal.
pub unsafe fn guarded_copy(dst: *mut u8, src: *const u8, len: usize) -> Result<(), CopyFault> {
    if len == 0 {
        return Ok(());
    }
    #[cfg(any(
        all(
            any(target_os = "linux", target_os = "android", target_os = "freebsd"),
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
        all(
            target_vendor = "apple",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
    ))]
    {
        // The handler must be in place before anything can fault.
        crate::init_traps();
        if unsafe { imp::wasmer_vm_guarded_copy(dst, src, len) } == 0 {
            Ok(())
        } else {
            Err(CopyFault)
        }
    }
    #[cfg(not(any(
        all(
            any(target_os = "linux", target_os = "android", target_os = "freebsd"),
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
        all(
            target_vendor = "apple",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
    )))]
    {
        unsafe { std::ptr::copy_nonoverlapping(src, dst, len) };
        Ok(())
    }
}

/// Copy `len` bytes page by page (`page` bytes each) and return the
/// offsets of the pages that faulted; the other pages are copied.
///
/// # Safety
/// As [`guarded_copy`].
pub unsafe fn guarded_copy_pages(
    dst: *mut u8,
    src: *const u8,
    len: usize,
    page: usize,
) -> Vec<usize> {
    let mut faulted = Vec::new();
    let mut at = 0;
    while at < len {
        let n = page.min(len - at);
        if unsafe { guarded_copy(dst.add(at), src.add(at), n) }.is_err() {
            faulted.push(at);
        }
        at += n;
    }
    faulted
}

/// Where the trap handler resumes a guarded copy that faulted at `pc`, or
/// `None` when `pc` is not in the copy loop.
#[allow(dead_code)]
pub(crate) fn fixup_for(pc: usize) -> Option<usize> {
    #[cfg(any(
        all(
            any(target_os = "linux", target_os = "android", target_os = "freebsd"),
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
        all(
            target_vendor = "apple",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
    ))]
    {
        // Only the addresses of the labels are taken, nothing is read.
        #[allow(unused_unsafe)]
        let (start, end, fixup) = unsafe {
            (
                &raw const imp::wasmer_vm_guarded_copy_start as usize,
                &raw const imp::wasmer_vm_guarded_copy_end as usize,
                &raw const imp::wasmer_vm_guarded_copy_fixup as usize,
            )
        };
        if (start..end).contains(&pc) {
            return Some(fixup);
        }
    }
    let _ = pc;
    None
}

#[cfg(any(
    all(
        any(target_os = "linux", target_os = "android", target_os = "freebsd"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(
        target_vendor = "apple",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
))]
mod imp {
    unsafe extern "C" {
        /// Returns 0 when all bytes were copied, 1 after a fault.
        pub(super) fn wasmer_vm_guarded_copy(dst: *mut u8, src: *const u8, len: usize) -> usize;
        // Labels, not data: only their addresses are used.
        pub(super) static wasmer_vm_guarded_copy_start: u8;
        pub(super) static wasmer_vm_guarded_copy_end: u8;
        pub(super) static wasmer_vm_guarded_copy_fixup: u8;
    }

    // x86_64: `rep movsb` (fast on every CPU with ERMS). rdi = dst,
    // rsi = src, rdx = len; the direction flag is clear by the ABI.
    #[cfg(all(target_arch = "x86_64", not(target_vendor = "apple")))]
    std::arch::global_asm!(
        ".pushsection .text.wasmer_vm_guarded_copy,\"ax\",@progbits",
        ".p2align 4",
        ".globl wasmer_vm_guarded_copy",
        ".hidden wasmer_vm_guarded_copy",
        ".type wasmer_vm_guarded_copy,@function",
        "wasmer_vm_guarded_copy:",
        "mov rcx, rdx",
        ".globl wasmer_vm_guarded_copy_start",
        ".hidden wasmer_vm_guarded_copy_start",
        "wasmer_vm_guarded_copy_start:",
        "rep movsb",
        ".globl wasmer_vm_guarded_copy_end",
        ".hidden wasmer_vm_guarded_copy_end",
        "wasmer_vm_guarded_copy_end:",
        "xor eax, eax",
        "ret",
        ".globl wasmer_vm_guarded_copy_fixup",
        ".hidden wasmer_vm_guarded_copy_fixup",
        "wasmer_vm_guarded_copy_fixup:",
        "mov eax, 1",
        "ret",
        ".size wasmer_vm_guarded_copy, . - wasmer_vm_guarded_copy",
        ".popsection",
    );

    #[cfg(all(target_arch = "x86_64", target_vendor = "apple"))]
    std::arch::global_asm!(
        ".text",
        ".p2align 4",
        ".globl _wasmer_vm_guarded_copy",
        ".private_extern _wasmer_vm_guarded_copy",
        "_wasmer_vm_guarded_copy:",
        "mov rcx, rdx",
        ".globl _wasmer_vm_guarded_copy_start",
        ".private_extern _wasmer_vm_guarded_copy_start",
        "_wasmer_vm_guarded_copy_start:",
        "rep movsb",
        ".globl _wasmer_vm_guarded_copy_end",
        ".private_extern _wasmer_vm_guarded_copy_end",
        "_wasmer_vm_guarded_copy_end:",
        "xor eax, eax",
        "ret",
        ".globl _wasmer_vm_guarded_copy_fixup",
        ".private_extern _wasmer_vm_guarded_copy_fixup",
        "_wasmer_vm_guarded_copy_fixup:",
        "mov eax, 1",
        "ret",
    );

    // aarch64: 16 bytes per step, then single bytes. x0 = dst, x1 = src,
    // x2 = len; x3 and x4 are scratch.
    #[cfg(all(target_arch = "aarch64", not(target_vendor = "apple")))]
    std::arch::global_asm!(
        ".pushsection .text.wasmer_vm_guarded_copy,\"ax\",@progbits",
        ".p2align 4",
        ".globl wasmer_vm_guarded_copy",
        ".hidden wasmer_vm_guarded_copy",
        ".type wasmer_vm_guarded_copy,%function",
        "wasmer_vm_guarded_copy:",
        ".globl wasmer_vm_guarded_copy_start",
        ".hidden wasmer_vm_guarded_copy_start",
        "wasmer_vm_guarded_copy_start:",
        "cmp x2, #16",
        "b.lo 2f",
        "1:",
        "ldp x3, x4, [x1], #16",
        "stp x3, x4, [x0], #16",
        "sub x2, x2, #16",
        "cmp x2, #16",
        "b.hs 1b",
        "2:",
        "cbz x2, 4f",
        "3:",
        "ldrb w3, [x1], #1",
        "strb w3, [x0], #1",
        "subs x2, x2, #1",
        "b.ne 3b",
        "4:",
        ".globl wasmer_vm_guarded_copy_end",
        ".hidden wasmer_vm_guarded_copy_end",
        "wasmer_vm_guarded_copy_end:",
        "mov x0, #0",
        "ret",
        ".globl wasmer_vm_guarded_copy_fixup",
        ".hidden wasmer_vm_guarded_copy_fixup",
        "wasmer_vm_guarded_copy_fixup:",
        "mov x0, #1",
        "ret",
        ".size wasmer_vm_guarded_copy, . - wasmer_vm_guarded_copy",
        ".popsection",
    );

    #[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
    std::arch::global_asm!(
        ".text",
        ".p2align 4",
        ".globl _wasmer_vm_guarded_copy",
        ".private_extern _wasmer_vm_guarded_copy",
        "_wasmer_vm_guarded_copy:",
        ".globl _wasmer_vm_guarded_copy_start",
        ".private_extern _wasmer_vm_guarded_copy_start",
        "_wasmer_vm_guarded_copy_start:",
        "cmp x2, #16",
        "b.lo 2f",
        "1:",
        "ldp x3, x4, [x1], #16",
        "stp x3, x4, [x0], #16",
        "sub x2, x2, #16",
        "cmp x2, #16",
        "b.hs 1b",
        "2:",
        "cbz x2, 4f",
        "3:",
        "ldrb w3, [x1], #1",
        "strb w3, [x0], #1",
        "subs x2, x2, #1",
        "b.ne 3b",
        "4:",
        ".globl _wasmer_vm_guarded_copy_end",
        ".private_extern _wasmer_vm_guarded_copy_end",
        "_wasmer_vm_guarded_copy_end:",
        "mov x0, #0",
        "ret",
        ".globl _wasmer_vm_guarded_copy_fixup",
        ".private_extern _wasmer_vm_guarded_copy_fixup",
        "_wasmer_vm_guarded_copy_fixup:",
        "mov x0, #1",
        "ret",
    );
}

#[cfg(test)]
#[path = "guarded_copy_test.rs"]
mod tests;
