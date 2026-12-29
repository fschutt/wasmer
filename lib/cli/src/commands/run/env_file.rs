//! `--env-file`: variables for the guest, one `NAME=value` for each line.
//!
//! The file is a path, or `handle:9`: a file or a pipe that the program which starts this one has opened. Example: a runner
//! writes the password of a database into a pipe and starts the engine with the other end. Then the password stands in no file
//! and in no list of processes.

use std::{
    fmt::{self, Debug, Display, Formatter},
    path::PathBuf,
    str::FromStr,
    sync::Arc,
};

use anyhow::{Context, Result};

/// More than any program takes for all its variables together
#[cfg(unix)]
const MOST: usize = 4 * 1024 * 1024;

#[derive(Clone)]
pub enum EnvFile {
    Path(PathBuf),
    /// What was read from a handle when the command line was parsed: a pipe can be read once.
    #[cfg(unix)]
    Handed {
        /// As it stands on the command line
        text: String,
        content: Arc<[u8]>,
    },
}

impl FromStr for EnvFile {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        #[cfg(unix)]
        if let Some(number) = text.strip_prefix(super::handed::WORD) {
            return Ok(Self::Handed {
                text: text.to_owned(),
                content: super::handed::read_handed(number, MOST)?.into(),
            });
        }
        Ok(Self::Path(PathBuf::from(text)))
    }
}

impl EnvFile {
    pub fn variables(&self) -> Result<Vec<(String, String)>> {
        let content: Arc<[u8]> = match self {
            Self::Path(path) => std::fs::read(path)
                .with_context(|| format!("Could not read env file '{self}'"))?
                .into(),
            #[cfg(unix)]
            Self::Handed { content, .. } => content.clone(),
        };
        dotenvy::from_read_iter(&*content)
            .collect::<Result<_, _>>()
            .with_context(|| format!("Could not parse env file '{self}'"))
    }
}

impl Display for EnvFile {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Path(path) => Display::fmt(&path.display(), f),
            #[cfg(unix)]
            Self::Handed { text, .. } => f.write_str(text),
        }
    }
}

/// The name alone: the variables can be passwords.
impl Debug for EnvFile {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        Display::fmt(self, f)
    }
}

#[cfg(test)]
#[path = "env_file_test.rs"]
mod tests;
