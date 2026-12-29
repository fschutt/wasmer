use std::{fs::File, path::Path};

use tempfile::TempDir;
use wasmer::{Instance, Store, TypedFunction, imports};

use super::*;
use crate::runtime::module_cache::FileSystemCache;

const ADD: &[u8] = br#"(module
    (func (export "add") (param i64 i64) (result i64)
        (i64.add (local.get 0) (local.get 1))))"#;

fn tasks() -> Arc<TokioTaskManager> {
    Arc::new(TokioTaskManager::new(tokio::runtime::Handle::current()))
}

fn handed(folder: &Path) -> HandedCache {
    HandedCache::new(File::open(folder).unwrap().into(), tasks()).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_module_that_another_program_compiled_runs() {
    let host = TempDir::new().unwrap();
    let compiled = host.path().join("compiled");
    let engine = Engine::default();
    let key = ModuleHash::sha256(ADD);
    let module = Module::new(&engine, ADD).unwrap();
    FileSystemCache::new(&compiled, tasks())
        .save(key, &engine, &module)
        .await
        .unwrap();
    let cache = handed(&compiled);
    // the open folder counts, not the name that it had
    std::fs::rename(&compiled, host.path().join("moved")).unwrap();

    assert!(cache.contains(key, &engine).await.unwrap());
    let loaded = cache.load(key, &engine).await.unwrap();
    // the code stays, also when its file has gone since
    std::fs::remove_dir_all(host.path().join("moved")).unwrap();

    assert_eq!(loaded.serialize().unwrap(), module.serialize().unwrap());
    let mut store = Store::new(engine);
    let instance = Instance::new(&mut store, &loaded, &imports! {}).unwrap();
    let add: TypedFunction<(i64, i64), i64> =
        instance.exports.get_typed_function(&store, "add").unwrap();
    assert_eq!(add.call(&mut store, 40, 2).unwrap(), 42);
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_written_and_a_broken_file_stays() {
    let folder = TempDir::new().unwrap();
    let engine = Engine::default();
    let key = ModuleHash::sha256(ADD);
    let module = Module::new(&engine, ADD).unwrap();
    let cache = handed(folder.path());

    assert!(!cache.contains(key, &engine).await.unwrap());
    assert!(matches!(
        cache.load(key, &engine).await,
        Err(CacheError::NotFound)
    ));
    cache.save(key, &engine, &module).await.unwrap();
    assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 0);

    let broken = folder.path().join(file(key, &engine));
    std::fs::create_dir_all(broken.parent().unwrap()).unwrap();
    std::fs::write(&broken, "no code").unwrap();
    assert!(matches!(
        cache.load(key, &engine).await,
        Err(CacheError::Deserialize(_))
    ));
    assert!(broken.exists(), "the folder of all others is only read");
}

/// A link in the folder that leads out of it is not followed.
#[tokio::test(flavor = "multi_thread")]
async fn code_outside_of_the_folder_is_not_found() {
    let host = TempDir::new().unwrap();
    let (compiled, handed_folder) = (host.path().join("compiled"), host.path().join("handed"));
    let engine = Engine::default();
    let key = ModuleHash::sha256(ADD);
    let module = Module::new(&engine, ADD).unwrap();
    FileSystemCache::new(&compiled, tasks())
        .save(key, &engine, &module)
        .await
        .unwrap();
    let path = file(key, &engine);
    let link = handed_folder.join(&path);
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(compiled.join(&path), &link).unwrap();

    assert!(matches!(
        handed(&handed_folder).load(key, &engine).await,
        Err(CacheError::NotFound)
    ));
}
