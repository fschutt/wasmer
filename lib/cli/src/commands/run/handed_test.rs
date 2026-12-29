use std::{
    fs::File,
    io::{Seek, Write},
    os::fd::AsRawFd,
};

use super::{handed, read_handed};

fn file(content: &[u8]) -> File {
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(content).unwrap();
    file.rewind().unwrap();
    file
}

#[test]
fn a_handle_is_read_by_its_number_up_to_a_limit() {
    let read = |content: &[u8], most| {
        let file = file(content);
        read_handed(&file.as_raw_fd().to_string(), most)
    };
    assert_eq!(read(b"12345", 5), Ok(b"12345".to_vec()));
    assert_eq!(read(b"", 5), Ok(Vec::new()));
    assert!(read(b"123456", 5).unwrap_err().contains("more than 5"));
}

#[test]
fn a_number_without_a_handle_is_an_error() {
    for number in ["0", "1", "2", "-1", "", "three", "2147483647"] {
        assert!(handed(number).is_err(), "{number:?}");
    }
}
