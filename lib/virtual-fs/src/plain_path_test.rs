use std::path::{Component, Path, PathBuf};

use super::plain;

/// Every path of up to five of these pieces: a plain one is what the cleaning would
/// make of it, and what is not plain is no clean path.
#[test]
fn a_plain_path_is_a_clean_one() {
    const PIECES: [&str; 6] = ["/", ".", "..", "a", "b.c", "..."];
    let mut paths = vec![String::new()];
    let mut from = 0;
    for _ in 0..5 {
        let to = paths.len();
        for i in from..to {
            for piece in PIECES {
                paths.push(format!("{}{piece}", paths[i]));
            }
        }
        from = to;
    }
    for path in &paths {
        let names: Vec<_> = Path::new(path)
            .components()
            .filter(|part| *part != Component::RootDir)
            .collect();
        let has_only_names = (names.iter()).all(|part| matches!(part, Component::Normal(_)));
        let cleaned: PathBuf = names.iter().collect();
        let written = path.strip_prefix('/').unwrap_or(path);
        let expected = (has_only_names && cleaned.as_os_str() == written).then_some(written);
        assert_eq!(
            plain(Path::new(path)).map(|path| path.to_str().unwrap()),
            expected,
            "{path:?}"
        );
    }
    assert_eq!(paths.len(), 1 + 6 + 36 + 216 + 1_296 + 7_776);
}
