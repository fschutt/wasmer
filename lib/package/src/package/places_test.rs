use std::path::Path;

use tempfile::TempDir;

use super::*;
use crate::package::Package;

/// A folder with a file beside the package (`secret/key`, which is not part of it) and the
/// package `pk` with the files that its manifest can name.
fn around() -> TempDir {
    let temp = TempDir::new().unwrap();
    for (path, text) in [
        ("secret/key", "{}"),
        ("pk/assets/page.html", "hello"),
        ("pk/p.wasm", "\0asm"),
        ("pk/README.md", "readme"),
        ("pk/a.json", "{}"),
    ] {
        let path = temp.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    temp
}

fn manifest(folder: &str, readme: &str, program: &str, annotations: &str) -> String {
    format!(
        r#"
        [package]
        name = "some/package"
        version = "0.0.0"
        description = "Test package"
        readme = '{readme}'
        [fs]
        "/public" = '{folder}'
        [[module]]
        name = "p"
        source = '{program}'
        abi = "wasi"
        [[command]]
        name = "p"
        module = "p"
        runner = "wasi"
        annotations = {{ file = '{annotations}', kind = "json" }}
        "#
    )
}

fn load(around: &TempDir, manifest: String) -> Result<Package, String> {
    let path = around.path().join("pk/wasmer.toml");
    std::fs::write(&path, manifest).unwrap();
    Package::from_manifest(path).map_err(|error| error.to_string())
}

fn is_refused(result: Result<Package, String>) -> bool {
    match result {
        Ok(_) => false,
        Err(why) => {
            assert!(why.contains("is outside of"), "{why}");
            true
        }
    }
}

#[test]
fn a_package_may_name_what_lies_in_its_folder() {
    let around = around();
    let absolute = around.path().join("pk/assets");
    for folder in [
        "assets",
        "./assets",
        "assets/../assets",
        "../pk/assets",
        absolute.to_str().unwrap(),
    ] {
        let text = manifest(folder, "README.md", "p.wasm", "a.json");
        assert!(load(&around, text).is_ok(), "{folder}");
    }
}

#[test]
fn a_package_that_names_something_beside_its_folder_is_refused() {
    let around = around();
    let absolute = around.path().join("secret");
    let (folder, file) = (
        absolute.to_str().unwrap(),
        absolute.join("key").to_str().unwrap().to_string(),
    );
    for folder in ["../secret", "assets/../../secret", "..", folder] {
        let text = manifest(folder, "README.md", "p.wasm", "a.json");
        assert!(is_refused(load(&around, text)), "[fs] {folder}");
    }
    for file in ["../secret/key", file.as_str()] {
        let texts = [
            ("readme", manifest("assets", file, "p.wasm", "a.json")),
            ("source", manifest("assets", "README.md", file, "a.json")),
            (
                "annotations",
                manifest("assets", "README.md", "p.wasm", file),
            ),
        ];
        for (what, text) in texts {
            assert!(is_refused(load(&around, text)), "{what} {file}");
        }
    }
}

/// A package can come with links in it. `ln -s ../secret out` has a harmless name.
#[cfg(unix)]
#[test]
fn a_link_counts_as_the_place_that_it_leads_to() {
    let around = around();
    let package = around.path().join("pk");
    for (target, name) in [("../secret", "out"), ("..", "up"), ("assets", "in")] {
        std::os::unix::fs::symlink(target, package.join(name)).unwrap();
    }

    let public = |folder| manifest(folder, "README.md", "p.wasm", "a.json");
    assert!(is_refused(load(&around, public("out"))));
    assert!(is_refused(load(&around, public("up/secret"))));
    assert!(load(&around, public("in")).is_ok());
    let text = manifest("assets", "README.md", "out/key", "a.json");
    assert!(is_refused(load(&around, text)));

    // The folder of the package itself is reached through a link.
    std::os::unix::fs::symlink("pk", around.path().join("link")).unwrap();
    std::fs::write(package.join("wasmer.toml"), public("assets")).unwrap();
    assert!(Package::from_manifest(around.path().join("link/wasmer.toml")).is_ok());
}

/// The bindings name a file, and that file imports the next one.
#[test]
fn a_file_of_bindings_cannot_lead_out() {
    let around = around();
    std::fs::write(around.path().join("secret/w.wai"), "").unwrap();
    for (file, import) in [("a.wai", "../secret/w.wai"), ("../secret/w.wai", "a.wai")] {
        std::fs::write(around.path().join("pk/a.wai"), "").unwrap();
        let text = format!(
            r#"
            [[module]]
            name = "p"
            source = "p.wasm"
            abi = "wasi"
            bindings = {{ wai-version = "0.2.0", exports = "{file}", imports = ["{import}"] }}
            "#
        );
        assert!(is_refused(load(&around, text)), "{file} {import}");
    }
}

#[test]
fn a_missing_file_is_judged_by_its_words() {
    let base_dir = Path::new("/none/of/this/exists");
    for (path, inside) in [
        ("a/b", true),
        ("./a", true),
        ("/none/of/this/exists/a", true),
        ("../a", false),
        ("a/../../b", false),
        ("/etc/none", false),
    ] {
        assert_eq!(is_inside(Path::new(path), base_dir), inside, "{path}");
    }
}

/// An unpacked package has a `manifest.json` that names its files again.
#[test]
fn the_manifest_of_an_unpacked_package_cannot_lead_out_either() {
    let around = around();
    let text = manifest("assets", "README.md", "p.wasm", "a.json");
    let packed = load(&around, text).unwrap().serialize().unwrap();
    let unpacked = around.path().join("unpacked");
    crate::utils::from_bytes(packed)
        .unwrap()
        .unpack(&unpacked, false)
        .unwrap();
    let path = unpacked.join("manifest.json");
    assert!(Package::from_json_manifest(path.clone()).is_ok());

    let words = std::fs::read_to_string(&path).unwrap();
    assert!(words.contains("/assets"), "{words}");
    std::fs::write(&path, words.replace("/assets", "/../secret")).unwrap();
    let result = Package::from_json_manifest(path).map_err(|error| error.to_string());
    assert!(is_refused(result));
}
