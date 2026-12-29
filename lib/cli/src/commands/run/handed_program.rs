//! `handle:5`: a program whose file another program has opened for this one.
//!
//! Example: a runner opens the package of a website, starts the engine with this file as handle 5 and says
//! `wasmer run handle:5`. The engine needs no right to open the path of the package.
//!
//! A package knows the names of its programs. A single module gets the path under which the guest knows it with the handle,
//! `handle:5:/app/server.wasm`: its first argument and the target of `/proc/self/exe`.

use std::{
    fmt::{self, Display, Formatter},
    fs::File,
    os::fd::OwnedFd,
    sync::Arc,
};

use anyhow::{Context, Result};

use super::{
    handed::handed,
    target::{ProgramFile, ProgramName},
};

const WORD: &str = "handle:";

#[derive(Debug, Clone)]
pub struct HandedProgram {
    file: Arc<OwnedFd>,
    /// As it stands on the command line
    text: String,
    guest: Option<String>,
}

impl HandedProgram {
    /// `None` when `text` names something else, for example a path or a package.
    pub fn infer(text: &str) -> Option<Result<Self, String>> {
        text.strip_prefix(WORD).map(|rest| Self::parse(text, rest))
    }

    fn parse(text: &str, rest: &str) -> Result<Self, String> {
        let (number, guest) = match rest.split_once(':') {
            Some((number, guest)) if guest.starts_with('/') => (number, Some(guest.to_owned())),
            Some((_, guest)) => {
                return Err(format!(
                    "{guest:?} is no absolute path of the guest; an example is {WORD}5:/app/server.wasm"
                ));
            }
            None => (rest, None),
        };
        Ok(Self {
            file: Arc::new(handed(number)?),
            text: text.to_owned(),
            guest,
        })
    }

    pub fn file(&self) -> Result<ProgramFile> {
        let file = self.file.try_clone().with_context(|| self.text.clone())?;
        let name = match &self.guest {
            Some(guest) => ProgramName::Guest(guest.clone()),
            None => ProgramName::Handle(self.text.clone()),
        };
        Ok(ProgramFile::new(File::from(file), name))
    }
}

impl Display for HandedProgram {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

#[cfg(test)]
#[path = "handed_program_test.rs"]
mod tests;
