//! Copies between host buffers and guest memory that other threads may be
//! accessing at the same time.
//!
//! A shared memory can change under a copy: guest threads write it with
//! machine code the Rust compiler never sees, and other host threads write it
//! through their own views. A plain `memcpy` lets the compiler assume the
//! memory does not change (and, for example, read a byte twice), so guest
//! memory is only ever touched with volatile accesses. Each one stays a single
//! hardware load or store: never split, merged, repeated or left out. When one
//! races with another access, it reads or leaves whatever the hardware does.
//!
//! What a copy guarantees, as WebAssembly's own non-atomic accesses do: every
//! byte it reads is a value that was stored to that byte, and every byte it
//! writes is stored exactly once. Nothing is atomic across bytes: a copy that
//! races with a write can see some bytes from before it and some from after.
//! Ordering against other threads needs atomics.
//!
//! These are not Rust atomics, which may not race with an overlapping atomic
//! access of a different size, while the guest and other host code access the
//! same bytes with every width.
//!
//! The host side of a copy is an ordinary `&[u8]` or `&mut [u8]` that no one
//! else can access during the call, so it is read and written normally, at any
//! alignment.
//!
//! Large copies move 16 bytes per access, four at a time, with the guest side
//! of a write and the host side of a read aligned. A store through the
//! unaligned wrapper used for small writes goes through the stack, so larger
//! writes are aligned to the guest memory and stored directly.
//!
//! From wasmerio/wasmer-engine#142 by @syrusakbary (MIT).

use std::mem::size_of;

/// The widest access, and the size of the large copies' steps.
type Chunk = u128;
const CHUNK: usize = size_of::<Chunk>();
/// What the large-copy loops move per iteration.
const BLOCK: usize = 4 * CHUNK;

#[repr(C, packed)]
struct Unaligned<T>(T);

/// Loads a `T` from guest memory at any alignment.
#[inline(always)]
unsafe fn guest_load<T: Copy>(src: *const u8) -> T {
    unsafe { (src as *const Unaligned<T>).read_volatile().0 }
}

/// Copies a `T` from the host to guest memory at `dst`, which is aligned
/// for `T`.
#[inline(always)]
unsafe fn guest_store<T: Copy>(src: *const u8, dst: *mut u8) {
    debug_assert!((dst as usize).is_multiple_of(align_of::<T>()));
    unsafe { (dst as *mut T).write_volatile((src as *const T).read_unaligned()) }
}

/// Copies a `T` from the host to guest memory at `dst`, at any alignment.
#[inline(always)]
unsafe fn guest_store_unaligned<T: Copy>(src: *const u8, dst: *mut u8) {
    unsafe { (dst as *mut Unaligned<T>).write_volatile((src as *const Unaligned<T>).read()) }
}

/// Copies `len` bytes of guest memory at `src` to the host buffer at `dst`.
///
/// With a fixed `len` of up to 32 bytes this inlines to one or two loads.
#[inline]
pub(super) unsafe fn volatile_memcpy_read(src: *const u8, dst: *mut u8, len: usize) {
    unsafe {
        if len <= 2 * CHUNK {
            read_small(src, dst, len)
        } else if len < 2 * BLOCK {
            read_chunks(src, dst, len)
        } else {
            read_large(src, dst, len)
        }
    }
}

/// Copies chunks until at most two are left, then the rest with
/// [`read_small`].
#[inline(always)]
unsafe fn read_chunks(src: *const u8, dst: *mut u8, len: usize) {
    unsafe {
        let mut i = 0;
        while len - i > 2 * CHUNK {
            let chunk: Chunk = guest_load(src.add(i));
            (dst.add(i) as *mut Chunk).write_unaligned(chunk);
            i += CHUNK;
        }
        read_small(src.add(i), dst.add(i), len - i);
    }
}

/// Copies up to two chunks with two loads of the widest size that fits, which
/// overlap when `len` is not twice that size. Every byte of `dst` still comes
/// from a single load.
#[inline(always)]
unsafe fn read_small(src: *const u8, dst: *mut u8, len: usize) {
    debug_assert!(len <= 2 * CHUNK);
    macro_rules! two {
        ($t:ty) => {{
            let last = len - size_of::<$t>();
            let first: $t = guest_load(src);
            let second: $t = guest_load(src.add(last));
            (dst as *mut $t).write_unaligned(first);
            (dst.add(last) as *mut $t).write_unaligned(second);
        }};
    }
    unsafe {
        if len >= CHUNK {
            two!(Chunk)
        } else if len >= 8 {
            two!(u64)
        } else if len >= 4 {
            two!(u32)
        } else if len >= 2 {
            two!(u16)
        } else if len == 1 {
            dst.write(guest_load::<u8>(src))
        }
    }
}

#[inline(never)]
unsafe fn read_large(src: *const u8, dst: *mut u8, len: usize) {
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") {
        return unsafe { read_large_avx2(src, dst, len) };
    }
    unsafe { read_large_generic(src, dst, len) }
}

/// [`read_large_generic`] with 32-byte chunks, two per block.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn read_large_avx2(src: *const u8, dst: *mut u8, len: usize) {
    // The chunk must be a 32-byte type so that LLVM can map each volatile
    // access to a single 256-bit vector register.
    // On CPUs with AVX2, the vector load/store units can perform faster than
    // an equivalent (unrolled) scalar loop.
    type Chunk = [u8; 32];
    const CHUNK_SIZE: usize = size_of::<Chunk>();
    unsafe {
        let mut i = (dst as usize).wrapping_neg() % BLOCK;
        read_chunks(src, dst, i);
        while len - i >= 2 * CHUNK_SIZE {
            let a: Chunk = guest_load(src.add(i));
            let b: Chunk = guest_load(src.add(i + CHUNK_SIZE));
            let out = dst.add(i) as *mut Chunk;
            out.write(a);
            out.add(1).write(b);
            i += 2 * CHUNK_SIZE;
        }
        read_chunks(src.add(i), dst.add(i), len - i);
    }
}

/// Aligns `dst` to a block, then copies a block per iteration.
#[inline(always)]
unsafe fn read_large_generic(src: *const u8, dst: *mut u8, len: usize) {
    unsafe {
        let mut i = (dst as usize).wrapping_neg() % BLOCK;
        read_chunks(src, dst, i);
        while len - i >= BLOCK {
            let a: Chunk = guest_load(src.add(i));
            let b: Chunk = guest_load(src.add(i + CHUNK));
            let c: Chunk = guest_load(src.add(i + 2 * CHUNK));
            let d: Chunk = guest_load(src.add(i + 3 * CHUNK));
            let out = dst.add(i) as *mut Chunk;
            out.write(a);
            out.add(1).write(b);
            out.add(2).write(c);
            out.add(3).write(d);
            i += BLOCK;
        }
        read_chunks(src.add(i), dst.add(i), len - i);
    }
}

/// Copies `len` bytes of the host buffer at `src` to guest memory at `dst`.
///
/// With a fixed `len` below 32 bytes this inlines to a store per set bit
/// of `len` (two for the 16).
#[inline]
pub(super) unsafe fn volatile_memcpy_write(src: *const u8, dst: *mut u8, len: usize) {
    unsafe {
        if len < 2 * CHUNK {
            write_small(src, dst, len)
        } else {
            write_aligned(src, dst, len)
        }
    }
}

/// Copies fewer than two chunks, widest pieces first, at any alignment. A
/// piece of `n` bytes goes after the pieces wider than it, at offset
/// `len & !(2 * n - 1)`.
#[inline(always)]
unsafe fn write_small(src: *const u8, dst: *mut u8, len: usize) {
    debug_assert!(len < 2 * CHUNK);
    macro_rules! piece {
        ($t:ty, $at:expr) => {
            guest_store_unaligned::<$t>(src.add($at), dst.add($at))
        };
    }
    unsafe {
        if len & 16 != 0 {
            piece!(u64, 0);
            piece!(u64, 8);
        }
        if len & 8 != 0 {
            piece!(u64, len & !15)
        }
        if len & 4 != 0 {
            piece!(u32, len & !7)
        }
        if len & 2 != 0 {
            piece!(u16, len & !3)
        }
        if len & 1 != 0 {
            piece!(u8, len & !1)
        }
    }
}

/// Copies at least one chunk with stores aligned to the guest memory: pieces
/// of growing size up to a chunk boundary, chunks, then pieces of shrinking
/// size.
#[inline(always)]
unsafe fn write_aligned(src: *const u8, dst: *mut u8, len: usize) {
    debug_assert!(len >= CHUNK);
    macro_rules! piece {
        ($t:ty, $at:expr) => {{
            let at = $at;
            guest_store::<$t>(src.add(at), dst.add(at))
        }};
    }
    unsafe {
        // A piece of `n` bytes goes after the narrower ones, at
        // `head & (n - 1)`, which `dst + head` makes aligned.
        let head = (dst as usize).wrapping_neg() % CHUNK;
        if head & 1 != 0 {
            piece!(u8, 0)
        }
        if head & 2 != 0 {
            piece!(u16, head & 1)
        }
        if head & 4 != 0 {
            piece!(u32, head & 3)
        }
        if head & 8 != 0 {
            piece!(u64, head & 7)
        }
        let mut i = head;
        if len - i >= 2 * BLOCK {
            i += write_blocks(src.add(i), dst.add(i), len - i);
        }
        while len - i >= CHUNK {
            piece!(Chunk, i);
            i += CHUNK;
        }
        // `i` is chunk-aligned; the rest goes widest first, as in
        // `write_small`.
        let tail = len - i;
        if tail & 8 != 0 {
            piece!(u64, i)
        }
        if tail & 4 != 0 {
            piece!(u32, i + (tail & !7))
        }
        if tail & 2 != 0 {
            piece!(u16, i + (tail & !3))
        }
        if tail & 1 != 0 {
            piece!(u8, i + (tail & !1))
        }
    }
}

/// Aligns the chunk-aligned `dst` to a block, then copies a block per
/// iteration while one fits in `len`. Returns how many bytes it copied.
#[inline(never)]
unsafe fn write_blocks(src: *const u8, dst: *mut u8, len: usize) -> usize {
    debug_assert!((dst as usize).is_multiple_of(CHUNK) && len >= 2 * BLOCK);
    unsafe {
        let mut i = 0;
        while !(dst as usize + i).is_multiple_of(BLOCK) {
            guest_store::<Chunk>(src.add(i), dst.add(i));
            i += CHUNK;
        }
        while len - i >= BLOCK {
            let from = src.add(i) as *const Chunk;
            let a = from.read_unaligned();
            let b = from.add(1).read_unaligned();
            let c = from.add(2).read_unaligned();
            let d = from.add(3).read_unaligned();
            let out = dst.add(i) as *mut Chunk;
            out.write_volatile(a);
            out.add(1).write_volatile(b);
            out.add(2).write_volatile(c);
            out.add(3).write_volatile(d);
            i += BLOCK;
        }
        i
    }
}

#[cfg(test)]
#[path = "copy_test.rs"]
mod tests;
