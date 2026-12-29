use std::{
    io::{Seek, SeekFrom, Write},
    os::fd::AsRawFd,
};

use super::HandedProgram;

const EMPTY_MODULE: &[u8] = b"\0asm\x01\0\0\0";

#[test]
fn only_words_with_handle_name_one() {
    for other in ["program.wasm", "owner/name@1.0", "./handle:5", "handles:5"] {
        assert!(HandedProgram::infer(other).is_none(), "{other}");
    }
    for wrong in ["handle:", "handle:1", "handle:five", "handle:2147483647"] {
        assert!(HandedProgram::infer(wrong).unwrap().is_err(), "{wrong}");
    }
}

#[test]
fn a_program_is_read_from_the_first_byte_each_time() {
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(EMPTY_MODULE).unwrap();
    // whoever wrote the file left the position at its end
    file.seek(SeekFrom::End(0)).unwrap();
    let number = file.as_raw_fd();
    let handed = |text: String| HandedProgram::infer(&text).unwrap();

    for text in [
        format!("handle:{number}"),
        format!("handle:{number}:/app/server.wasm"),
    ] {
        let program = handed(text.clone()).unwrap();
        assert_eq!(program.to_string(), text);
        for _ in 0..2 {
            let wasm = program.file().unwrap().wasm().unwrap();
            assert_eq!(wasm.as_deref(), Some(EMPTY_MODULE), "{text}");
        }
    }
    let why = handed(format!("handle:{number}:server.wasm")).unwrap_err();
    assert!(why.contains("no absolute path"), "{why}");
}
