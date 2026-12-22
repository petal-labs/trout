use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use trout_check::SpecLockManifest;

pub(crate) fn read_locks(
    path: &Path,
    inputs: &[String],
) -> Result<(SpecLockManifest, Option<SpecLockManifest>), String> {
    let text = fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    Ok((parse(path, &text)?, read_local(inputs)?))
}

fn read_local(inputs: &[String]) -> Result<Option<SpecLockManifest>, String> {
    // A manifest (or project directory) establishes the project root. File-list
    // invocations use the working directory, where `spec lock -o trout.lock.spec` writes.
    let path = super::input_manifest(inputs)
        .map(|manifest| manifest.with_file_name("trout.lock.spec"))
        .unwrap_or_else(|| PathBuf::from("trout.lock.spec"));
    match fs::read_to_string(&path) {
        Ok(text) => parse(&path, &text).map(Some),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("reading {}: {e}", path.display())),
    }
}

fn parse(path: &Path, text: &str) -> Result<SpecLockManifest, String> {
    SpecLockManifest::parse_lockfile_text(text)
        .map_err(|e| format!("parsing {}: {e}", path.display()))
}
