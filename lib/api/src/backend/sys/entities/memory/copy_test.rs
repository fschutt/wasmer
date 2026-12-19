use super::{volatile_memcpy_read, volatile_memcpy_write};

/// Every length through the small, medium and large paths, from and to
/// every offset within a block, in both directions, leaving the bytes
/// around the copy alone.
#[test]
fn copies_are_exact_at_every_offset_and_length() {
    let source: Vec<u8> = (0..512u32).map(|i| (i * 37 + 11) as u8).collect();
    let lengths = (0..=200).chain([255, 256, 257, 300, 383, 384, 385]);
    for len in lengths {
        for from in 0..16 {
            for to in 0..64 {
                let mut read = vec![0xAAu8; 512];
                let mut written = vec![0xAAu8; 512];
                unsafe {
                    let src = source.as_ptr().add(from);
                    volatile_memcpy_read(src, read.as_mut_ptr().add(to), len);
                    volatile_memcpy_write(src, written.as_mut_ptr().add(to), len);
                }
                for (name, buffer) in [("read", &read), ("write", &written)] {
                    let at = format!("{name}: len {len}, from {from}, to {to}");
                    assert_eq!(&buffer[to..to + len], &source[from..from + len], "{at}");
                    assert!(buffer[..to].iter().all(|&b| b == 0xAA), "before, {at}");
                    assert!(buffer[to + len..].iter().all(|&b| b == 0xAA), "after, {at}");
                }
            }
        }
    }
}
