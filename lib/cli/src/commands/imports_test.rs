use wasmer_wasix::allowed_imports::AllowedImports;

use super::*;

fn functions(words: &[&str]) -> BTreeSet<String> {
    let words = [&["imports"][..], words].concat();
    Imports::try_parse_from(words).unwrap().functions().unwrap()
}

#[test]
fn the_functions_are_a_list_that_run_takes() {
    let functions = functions(&[]);

    for one in [
        "wasi.thread-spawn",
        "wasi_unstable.fd_write",
        "wasi_snapshot_preview1.fd_write",
        "wasix_32v1.sock_open",
        "wasix_64v1.sock_open",
    ] {
        assert!(functions.contains(one), "{one}");
    }
    let text = Vec::from_iter(functions).join("\n");
    let allowed: AllowedImports = text.parse().unwrap();
    assert!(allowed.contains("wasix_32v1", "sock_open"));
}

#[cfg(feature = "napi-v8")]
#[test]
fn the_functions_of_napi_are_listed_when_they_are_asked_for() {
    let added = &functions(&["--experimental-napi"]) - &functions(&[]);

    assert!(added.contains("env.uv_cpu_info"));
    assert!(added.contains("napi.napi_get_undefined"));
}
