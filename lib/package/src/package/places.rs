//! Where the files and folders that a `wasmer.toml` names may lie: in the folder of the package.

use std::path::{Component, Path, PathBuf};

use wasmer_config::package::{
    Command, CommandAnnotations, CommandV2, FileCommandAnnotations, Manifest,
};

use super::ManifestError;

/// Refuses a package that names a file or a folder outside of its own folder.
///
/// Running a package gives its program everything that the manifest names. With
/// `"/public" = "../../.ssh"` under `[fs]`, a program that somebody downloaded would read the
/// keys of the person who starts it, as `/public`. The same goes for an absolute path and for
/// a link in the package that leads out of it, so what counts is where a path ends.
/// `"src/../assets"` ends in the package and is fine.
pub(crate) fn check(manifest: &Manifest, base_dir: &Path) -> Result<(), ManifestError> {
    for path in named(manifest, base_dir) {
        inside(base_dir, &path)?;
    }
    Ok(())
}

/// Where `path` of a manifest lies, or the error that it leads out of the package.
pub(crate) fn inside(base_dir: &Path, path: &Path) -> Result<PathBuf, ManifestError> {
    if is_inside(path, base_dir) {
        Ok(base_dir.join(path))
    } else {
        Err(ManifestError::OutsideBaseDirectory {
            path: path.to_path_buf(),
            base_dir: base_dir.to_path_buf(),
        })
    }
}

/// Every file and folder of the computer that is read because the manifest names it.
fn named(manifest: &Manifest, base_dir: &Path) -> Vec<PathBuf> {
    let folders = manifest.fs.values().cloned();
    let texts = manifest
        .package
        .iter()
        .flat_map(|package| [package.readme.clone(), package.license_file.clone()])
        .flatten();
    let programs = manifest.modules.iter().map(|module| module.source.clone());
    // A file of bindings can name other ones, and those are read too. One that is missing is
    // reported when the bindings themselves are read.
    let bindings = manifest
        .modules
        .iter()
        .filter_map(|module| module.bindings.as_ref())
        .filter_map(|bindings| bindings.referenced_files(base_dir).ok())
        .flatten();
    let annotations = manifest
        .commands
        .iter()
        .filter_map(|command| match command {
            Command::V2(CommandV2 {
                annotations: Some(CommandAnnotations::File(FileCommandAnnotations { file, .. })),
                ..
            }) => Some(file.clone()),
            Command::V1(_) | Command::V2(_) => None,
        });

    folders
        .chain(texts)
        .chain(programs)
        .chain(bindings)
        .chain(annotations)
        .collect()
}

/// Whether `path`, as it is written in the manifest, ends in `base_dir`.
fn is_inside(path: &Path, base_dir: &Path) -> bool {
    let place = base_dir.join(path);
    // `wasmer.toml` without a folder before it lies in the current one.
    let base_dir = if base_dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        base_dir
    };
    match (place.canonicalize(), base_dir.canonicalize()) {
        (Ok(place), Ok(base_dir)) => place.starts_with(base_dir),
        // Nobody can say where a missing file ends. Reading it fails with its own error, so
        // only a path that is written as one that leads out is refused here.
        _ => path
            .strip_prefix(base_dir)
            .unwrap_or(path)
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir)),
    }
}

#[cfg(test)]
#[path = "places_test.rs"]
mod tests;
