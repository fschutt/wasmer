use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Error;
use indicatif::ProgressBar;
use wasmer_config::package::PackageSource;
use wasmer_wasix::{
    Runtime, bin_factory::BinaryPackage, runtime::task_manager::VirtualTaskManagerExt as _,
};

#[cfg(unix)]
use super::handed_program::HandedProgram;
use super::{ExecutableTarget, target::ProgramFile};

/// CLI representation of a target to execute.
#[derive(Debug, Clone)]
pub enum CliPackageSource {
    /// An open file that the program which starts this one has handed over.
    #[cfg(unix)]
    Handed(HandedProgram),
    /// A file on disk (`*.wasm`, `*.webc`, etc.).
    File(PathBuf),
    /// A directory containing a `wasmer.toml` file
    Dir(PathBuf),
    /// A package to be downloaded (a URL, package name, etc.)
    Package(PackageSource),
}

impl CliPackageSource {
    pub fn infer(s: &str) -> Result<CliPackageSource, Error> {
        #[cfg(unix)]
        if let Some(program) = HandedProgram::infer(s) {
            return program.map(Self::Handed).map_err(Error::msg);
        }

        let path = Path::new(s);
        if path.is_file() {
            return Ok(Self::File(path.to_path_buf()));
        } else if path.is_dir() {
            return Ok(Self::Dir(path.to_path_buf()));
        }

        if let Ok(pkg) = s.parse::<PackageSource>() {
            return Ok(Self::Package(pkg));
        }

        Err(anyhow::anyhow!(
            "Unable to resolve \"{s}\" as a URL, package name, or file on disk"
        ))
    }

    /// The file of the program, when it is one file.
    pub fn program_file(&self) -> Result<Option<ProgramFile>, Error> {
        match self {
            #[cfg(unix)]
            Self::Handed(program) => program.file().map(Some),
            Self::File(path) => ProgramFile::open(path).map(Some),
            Self::Dir(_) | Self::Package(_) => Ok(None),
        }
    }

    /// Try to resolve the [`PackageSource`] to an executable artifact.
    ///
    /// This will try to automatically download and cache any resources from the
    /// internet.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn resolve_target(
        &self,
        rt: &Arc<dyn Runtime + Send + Sync>,
        pb: &ProgressBar,
    ) -> Result<ExecutableTarget, Error> {
        match self {
            #[cfg(unix)]
            Self::Handed(program) => ExecutableTarget::from_file(program.file()?, rt, pb),
            Self::File(path) => ExecutableTarget::from_file(ProgramFile::open(path)?, rt, pb),
            Self::Dir(d) => ExecutableTarget::from_dir(d, rt, pb),
            Self::Package(pkg) => {
                pb.set_message("Loading from the registry");
                let inner_pck = pkg.clone();
                let inner_rt = rt.clone();
                let pkg = rt.task_manager().spawn_and_block_on(async move {
                    BinaryPackage::from_registry(&inner_pck, inner_rt.as_ref()).await
                })??;
                Ok(ExecutableTarget::Package(Box::new(pkg)))
            }
        }
    }
}

impl std::fmt::Display for CliPackageSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(unix)]
            Self::Handed(program) => write!(f, "{program}"),
            Self::File(path) | Self::Dir(path) => {
                write!(f, "{}", path.display())
            }
            Self::Package(p) => write!(f, "{p}"),
        }
    }
}
