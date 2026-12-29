use std::{
    fmt::{self, Display, Formatter},
    fs::File,
    io::{Read as _, Seek as _},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Error, bail};
use indicatif::ProgressBar;
use wasmer::{Module, wat2wasm};
#[cfg(feature = "compiler")]
use wasmer_compiler::ArtifactBuild;
use wasmer_types::ModuleHash;
use wasmer_wasix::{
    Runtime,
    bin_factory::BinaryPackage,
    runtime::{module_cache::HashedModuleData, task_manager::VirtualTaskManagerExt as _},
};

/// What a program file is called.
#[derive(Debug, Clone)]
pub enum ProgramName {
    /// Its path on this machine.
    Host(PathBuf),
    /// The path under which the guest knows it, for a file that came here open.
    Guest(String),
    /// The words of the command line, for a file that came here open and got no name: `handle:5`.
    Handle(String),
}

impl ProgramName {
    fn as_path(&self) -> &Path {
        match self {
            Self::Host(path) => path,
            Self::Guest(name) | Self::Handle(name) => Path::new(name),
        }
    }
}

impl Display for ProgramName {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        self.as_path().display().fmt(f)
    }
}

/// What a program file contains, and so how it is run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgramKind {
    WebAssemblyBinary,
    Wat,
    LocalWebc,
    Artifact,
}

/// The open file of a program. What it is, its bytes and its code are all read from this one open file.
#[derive(Debug)]
pub struct ProgramFile {
    file: File,
    name: ProgramName,
}

impl ProgramFile {
    /// A file that is open already.
    pub fn new(file: File, name: ProgramName) -> Self {
        Self { file, name }
    }

    pub fn open(path: &Path) -> Result<Self, Error> {
        let file = File::open(path)
            .with_context(|| format!("Unable to open \"{}\" for reading", path.display()))?;
        Ok(Self::new(file, ProgramName::Host(path.to_path_buf())))
    }

    pub fn kind(&mut self) -> Result<ProgramKind, Error> {
        // Normally the first couple hundred bytes is enough to figure
        // out what type of file this is.
        let mut buffer = [0_u8; 512];

        self.file.rewind()?;
        let bytes_read = self.file.read(&mut buffer)?;

        let leading_bytes = &buffer[..bytes_read];

        if wasmer::is_wasm(leading_bytes) {
            return Ok(ProgramKind::WebAssemblyBinary);
        }

        if webc::detect(leading_bytes).is_ok() {
            return Ok(ProgramKind::LocalWebc);
        }

        #[cfg(feature = "compiler")]
        if ArtifactBuild::is_deserializable(leading_bytes) {
            return Ok(ProgramKind::Artifact);
        }

        // If we can't figure out the file type based on its content, fall back
        // to checking the extension.
        match self.name.as_path().extension().and_then(|s| s.to_str()) {
            Some("wat") => Ok(ProgramKind::Wat),
            Some("wasm") => Ok(ProgramKind::WebAssemblyBinary),
            Some("webc") => Ok(ProgramKind::LocalWebc),
            Some("wasmu") => Ok(ProgramKind::WebAssemblyBinary),
            _ => bail!("Unable to determine how to execute \"{}\"", self.name),
        }
    }

    fn read(&mut self) -> Result<Vec<u8>, Error> {
        self.file.rewind()?;
        let mut bytes = Vec::new();
        self.file
            .read_to_end(&mut bytes)
            .with_context(|| format!("Unable to read \"{}\"", self.name))?;
        Ok(bytes)
    }

    /// The WebAssembly binary in this file, also when it is written as text. `None` for a package and for compiled code.
    pub fn wasm(&mut self) -> Result<Option<Vec<u8>>, Error> {
        match self.kind()? {
            ProgramKind::WebAssemblyBinary => self.read().map(Some),
            ProgramKind::Wat => {
                let text = self.read()?;
                let binary = wat2wasm(&text)
                    .with_context(|| format!("Unable to convert \"{}\"", self.name))?;
                Ok(Some(binary.into_owned()))
            }
            ProgramKind::LocalWebc | ProgramKind::Artifact => Ok(None),
        }
    }

    /// The package in this file, with the packages that it needs.
    pub fn package(
        self,
        runtime: &Arc<dyn Runtime + Send + Sync>,
    ) -> Result<Box<BinaryPackage>, Error> {
        if let ProgramName::Guest(name) = &self.name {
            bail!(
                "the handle with the name {name} is a package, and its programs have names of their own"
            );
        }
        let container = wasmer_package::utils::from_open_file(self.file, self.name.as_path())?;
        let inner_runtime = runtime.clone();
        let package = runtime.task_manager().spawn_and_block_on(async move {
            BinaryPackage::from_webc(&container, inner_runtime.as_ref()).await
        })??;
        Ok(Box::new(package))
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum ExecutableTarget {
    WebAssembly {
        module: Module,
        module_hash: ModuleHash,
        name: ProgramName,
    },
    Package(Box<BinaryPackage>),
}

impl ExecutableTarget {
    /// Try to load a Wasmer package from a directory containing a `wasmer.toml`
    /// file.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn from_dir(
        dir: &Path,
        runtime: &Arc<dyn Runtime + Send + Sync>,
        pb: &ProgressBar,
    ) -> Result<Self, Error> {
        pb.set_message(format!("Loading \"{}\" into memory", dir.display()));
        pb.set_message("Resolving dependencies");
        let inner_runtime = runtime.clone();
        let pkg = runtime.task_manager().spawn_and_block_on({
            let path = dir.to_path_buf();

            async move { BinaryPackage::from_dir(&path, inner_runtime.as_ref()).await }
        })??;

        Ok(ExecutableTarget::Package(Box::new(pkg)))
    }

    /// Try to load a file into something that can be used to run it.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn from_file(
        mut program: ProgramFile,
        runtime: &Arc<dyn Runtime + Send + Sync>,
        pb: &ProgressBar,
    ) -> Result<Self, Error> {
        pb.set_message(format!("Loading from \"{}\"", program.name));

        match program.kind()? {
            ProgramKind::WebAssemblyBinary | ProgramKind::Wat => {
                let module_data = HashedModuleData::new(program.read()?);
                let module_hash = *module_data.hash();

                pb.set_message("Compiling to WebAssembly");
                let module = runtime
                    .load_hashed_module_sync(module_data, None)
                    .with_context(|| format!("Unable to compile \"{}\"", program.name))?;

                Ok(ExecutableTarget::WebAssembly {
                    module,
                    module_hash,
                    name: program.name,
                })
            }
            ProgramKind::Artifact => {
                let engine = runtime.engine();
                pb.set_message("Deserializing pre-compiled WebAssembly module");
                let ProgramFile { file, name } = program;
                let module = match &name {
                    // with the path a debugger finds the symbols
                    ProgramName::Host(path) => unsafe {
                        Module::deserialize_from_file(&engine, path)?
                    },
                    ProgramName::Guest(_) | ProgramName::Handle(_) => unsafe {
                        Module::deserialize_from_open_file(&engine, file)?
                    },
                };

                let module_hash = module.info().hash.ok_or_else(|| {
                    anyhow::Error::msg("module hash is not present in the artifact")
                })?;

                Ok(ExecutableTarget::WebAssembly {
                    module,
                    module_hash,
                    name,
                })
            }
            ProgramKind::LocalWebc => {
                pb.set_message("Resolving dependencies");
                program.package(runtime).map(ExecutableTarget::Package)
            }
        }
    }
}

#[cfg(test)]
#[path = "target_test.rs"]
mod tests;
