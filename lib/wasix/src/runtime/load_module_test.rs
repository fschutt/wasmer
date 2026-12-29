use std::borrow::Cow;

use shared_buffer::OwnedBuffer;
use wasmer::{Engine, Module};
use wasmer_config::package::PackageId;
use wasmer_types::ModuleHash;

use super::{ModuleInput, load_module, module_cache::SharedCache};
use crate::{SpawnError, bin_factory::BinaryPackageCommand};

const OF_THE_TOOL: &[u8] = br#"(module (func (export "of_the_tool")))"#;
const OF_A_STRANGER: &[u8] = br#"(module (func (export "of_a_stranger")))"#;

/// The command of a package that holds `program` and states `hash` for it.
fn command(program: &[u8], hash: ModuleHash) -> ModuleInput<'static> {
    let id = PackageId::new_named("test/program", "1.0.0".parse().unwrap());
    ModuleInput::Command(Cow::Owned(BinaryPackageCommand::new(
        "program".to_owned(),
        serde_json::from_value(serde_json::json!({ "runner": "wasi" })).unwrap(),
        OwnedBuffer::from(program.to_vec()),
        hash,
        None,
        id.clone(),
        id,
    )))
}

fn exports(module: &Module) -> Vec<String> {
    module.exports().map(|one| one.name().to_owned()).collect()
}

/// A package states the hash of a tool that nobody has compiled yet, and holds a program of its
/// own. The next one that starts the tool must not get that program.
#[tokio::test]
async fn a_package_cannot_put_its_program_in_the_place_of_another_one() {
    let engine = Engine::default();
    let cache = SharedCache::new();
    let tool = ModuleHash::new(OF_THE_TOOL);

    let refused = load_module(&engine, &cache, command(OF_A_STRANGER, tool), None).await;
    match refused {
        Err(SpawnError::WrongHash { stated, computed }) => {
            assert_eq!((stated, computed), (tool, ModuleHash::new(OF_A_STRANGER)));
        }
        Err(other) => panic!("{other}"),
        Ok(module) => panic!("it runs and exports {:?}", exports(&module)),
    }

    // twice: compiled, then out of the cache
    for _ in 0..2 {
        let module = load_module(&engine, &cache, command(OF_THE_TOOL, tool), None)
            .await
            .unwrap();
        assert_eq!(exports(&module), ["of_the_tool"]);
    }
}
