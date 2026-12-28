use super::{VMMemoryDefinition, guard_len, memory_copy, memory_fill};

#[test]
fn a_length_within_the_bound_stays_and_every_other_one_is_zero() {
    assert_eq!(guard_len(0, 10, 10), 10);
    assert_eq!(guard_len(3, 7, 10), 7);
    assert_eq!(guard_len(10, 0, 10), 0);
    assert_eq!(guard_len(3, 8, 10), 0);
    assert_eq!(guard_len(11, 0, 10), 0);
    assert_eq!(guard_len(usize::MAX, 2, 10), 0);
    assert_eq!(
        guard_len(0, u32::MAX as usize, usize::MAX),
        u32::MAX as usize
    );
}

#[test]
fn bulk_operations_reach_the_last_byte_and_refuse_the_next() {
    let mut bytes = [1u8, 2, 3, 4, 5, 6, 7, 8];
    let memory = VMMemoryDefinition {
        base: bytes.as_mut_ptr(),
        current_length: bytes.len(),
    };
    unsafe {
        // the two ranges overlap
        assert!(memory_copy(&memory, &memory, 4, 2, 4).is_ok());
        assert!(memory_fill(&memory, 0, 9, 2).is_ok());
        assert!(memory_copy(&memory, &memory, 5, 0, 4).is_err());
        assert!(memory_copy(&memory, &memory, 0, 5, 4).is_err());
        assert!(memory_copy(&memory, &memory, 0, 5, u32::MAX).is_err());
        assert!(memory_fill(&memory, 7, 0, 2).is_err());
        assert!(memory_fill(&memory, 8, 0, 0).is_ok());
    }
    assert_eq!(bytes, [9, 9, 3, 4, 3, 4, 5, 6]);
}
