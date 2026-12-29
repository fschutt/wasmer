use std::io::Write;

use super::*;

fn program(content: &[u8], name: &str) -> ProgramFile {
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(content).unwrap();
    ProgramFile::new(file, ProgramName::Guest(name.to_owned()))
}

#[test]
fn the_first_bytes_tell_what_a_file_is_and_then_its_name() {
    let kind = |content: &[u8], name| program(content, name).kind();

    assert_eq!(
        kind(b"\0asm\x01\0\0\0", "/app/text.wat").unwrap(),
        ProgramKind::WebAssemblyBinary
    );
    assert_eq!(kind(b"\0webc002", "/app").unwrap(), ProgramKind::LocalWebc);
    assert_eq!(kind(b"(module)", "/a.wat").unwrap(), ProgramKind::Wat);
    let why = kind(b"#!/bin/sh", "/app/start").unwrap_err().to_string();
    assert!(why.contains("/app/start"), "{why}");
}

#[test]
fn text_becomes_a_binary_and_a_package_holds_none() {
    let wasm = |content: &[u8], name| program(content, name).wasm();

    let binary = wasm(b"(module)", "/a.wat").unwrap().unwrap();
    assert!(binary.starts_with(b"\0asm"));
    assert!(wasm(b"(module", "/a.wat").is_err());
    assert!(wasm(b"\0webc002", "/app").unwrap().is_none());
}
