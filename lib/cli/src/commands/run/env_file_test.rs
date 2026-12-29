use super::*;

fn pairs(file: &EnvFile) -> Vec<(String, String)> {
    file.variables().unwrap()
}

#[test]
fn a_path_is_read_when_the_variables_are_asked_for() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("secrets.env");
    let file: EnvFile = path.to_str().unwrap().parse().unwrap();
    assert!(file.variables().is_err(), "it is not there yet");

    std::fs::write(&path, "NAME=\"two words \"\nEMPTY=\n").unwrap();
    assert_eq!(
        pairs(&file),
        [
            ("NAME".to_owned(), "two words ".to_owned()),
            ("EMPTY".to_owned(), String::new()),
        ]
    );
}

#[cfg(unix)]
#[test]
fn a_pipe_is_read_once_and_its_words_are_not_shown() {
    use std::{io::Write, os::fd::AsRawFd};

    let (reader, mut writer) = std::io::pipe().unwrap();
    writer.write_all(b"PASSWORD=wood\n").unwrap();
    drop(writer);
    let name = format!("handle:{}", reader.as_raw_fd());
    let file: EnvFile = name.parse().unwrap();

    for _ in 0..2 {
        assert_eq!(pairs(&file), [("PASSWORD".to_owned(), "wood".to_owned())]);
    }
    assert_eq!(format!("{file:?}"), name);
    assert!("handle:2147483647".parse::<EnvFile>().is_err());
}
