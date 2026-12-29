//! The functions of the host that the programs of a guest may import.
//!
//! A program says in its file which functions of the host it wants, for example `wasix_32v1.sock_open`. With such a list
//! every program, thread and library of a guest is compared with it before its first instruction runs, and one that wants
//! more does not start. Example: the list of a website has no `wasix_32v1.sock_open_raw`, so an uploaded program that
//! wants to build its own network packets is refused by the name of this function.
//!
//! A library also calls functions of the program that loads it. Those come from the guest itself and need no place on
//! the list ([`AllowedImports::check`]).

use std::{
    collections::{BTreeMap, BTreeSet},
    str::FromStr,
    sync::Arc,
};

use wasmer::{Extern, Imports, Module};

/// Where a library finds the functions of the other modules of its program. The engine puts them there while it links.
const OF_THE_PROGRAM: &str = "env";

/// A list of functions: one `module.name` for each line.
///
/// ```text
/// wasi_snapshot_preview1.fd_write
/// wasix_32v1.sock_open
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AllowedImports(Arc<BTreeMap<String, BTreeSet<String>>>);

/// Why a text is no list of functions.
#[derive(thiserror::Error, Clone, Debug, PartialEq, Eq)]
pub enum ImportListError {
    #[error("the list of imports is empty")]
    Empty,
    #[error("line {number} of the list of imports is no `module.name`: {line:?}")]
    NoImport { number: usize, line: String },
}

/// A module wants a function that is not on the list.
#[derive(thiserror::Error, Clone, Debug, PartialEq, Eq)]
#[error("the program wants {module}.{name}, which is not on the list of allowed imports")]
pub struct ImportNotAllowed {
    pub module: String,
    pub name: String,
}

impl FromStr for AllowedImports {
    type Err = ImportListError;

    fn from_str(list: &str) -> Result<Self, Self::Err> {
        let mut allowed = BTreeMap::<String, BTreeSet<String>>::new();
        for (before, line) in list.lines().enumerate() {
            let Some((module, name)) = import(line) else {
                return Err(ImportListError::NoImport {
                    number: before + 1,
                    line: line.to_owned(),
                });
            };
            allowed
                .entry(module.to_owned())
                .or_default()
                .insert(name.to_owned());
        }
        if allowed.is_empty() {
            return Err(ImportListError::Empty);
        }
        Ok(Self(Arc::new(allowed)))
    }
}

/// The two parts of `module.name`. With one dot there is only one way to read a line.
fn import(line: &str) -> Option<(&str, &str)> {
    let is_word = |word: &str| {
        !word.is_empty()
            && word
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'$'))
    };
    line.split_once('.')
        .filter(|(module, name)| is_word(module) && is_word(name))
}

impl AllowedImports {
    pub fn contains(&self, module: &str, name: &str) -> bool {
        self.0.get(module).is_some_and(|names| names.contains(name))
    }

    /// Compares the functions that `module` imports with the list.
    ///
    /// `linked` are the functions of the program's other modules ([`functions_of_the_program`]), and `imports` is what the
    /// module gets now. A function that is the same in both belongs to the program itself. When a part of the host has
    /// put its own function in this place, the function needs a line on the list like every other one of the host.
    pub(crate) fn check(
        &self,
        module: &Module,
        linked: &BTreeMap<String, Extern>,
        imports: &Imports,
    ) -> Result<(), ImportNotAllowed> {
        let of_the_program = |name: &str| {
            linked.get(name).is_some_and(|function| {
                imports.get_export(OF_THE_PROGRAM, name).as_ref() == Some(function)
            })
        };
        for import in module.imports().functions() {
            let (module, name) = (import.module(), import.name());
            if !self.contains(module, name) && !(module == OF_THE_PROGRAM && of_the_program(name)) {
                return Err(ImportNotAllowed {
                    module: module.to_owned(),
                    name: name.to_owned(),
                });
            }
        }
        Ok(())
    }
}

/// The functions that `module` gets from the other modules of its program. `imports` is what the linker has made, before
/// other parts of the host add theirs.
pub(crate) fn functions_of_the_program(
    module: &Module,
    imports: &Imports,
) -> BTreeMap<String, Extern> {
    module
        .imports()
        .functions()
        .filter(|import| import.module() == OF_THE_PROGRAM)
        .filter_map(|import| {
            let function = imports.get_export(OF_THE_PROGRAM, import.name())?;
            Some((import.name().to_owned(), function))
        })
        .collect()
}

#[cfg(test)]
#[path = "allowed_imports_test.rs"]
mod tests;
