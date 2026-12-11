//! The shared cache directory and input fingerprint of a Swift package. The
//! index, `swift package describe`'s answer and the version probes all live in
//! the same place, so a run that changes nothing can reuse them all.

use std::hash::{DefaultHasher, Hasher};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::{Error, TOOL};

/// Where everything cached for `root` is kept.
pub fn directory(root: &Path) -> PathBuf {
    let mut hasher = DefaultHasher::new();
    hasher.write(root.to_string_lossy().as_bytes());
    root.join(".build")
        .join(TOOL)
        .join("swift")
        .join(format!("{:016x}", hasher.finish()))
}

/// A fingerprint of the inputs `swift package describe` reads: the manifest,
/// its resolved pins, and every source file's path and content. A change to
/// any of them can change the target layout, so the cached description must be
/// rebuilt then.
pub fn fingerprint(root: &Path) -> Result<String, Error> {
    let mut hasher = DefaultHasher::new();
    for name in ["Package.swift", "Package.resolved"] {
        let path = root.join(name);
        match std::fs::read(&path) {
            Ok(bytes) => hasher.write(&bytes),
            Err(e) if e.kind() == ErrorKind::NotFound => hasher.write(b"absent"),
            Err(e) => return Err(io_error(&path, e)),
        }
    }
    let mut paths = Vec::new();
    for name in ["Sources", "Tests"] {
        collect(&root.join(name), root, &mut paths)?;
    }
    paths.sort();
    for path in paths {
        hasher.write(path.as_os_str().as_encoded_bytes());
        // A source's path, size and modification time are enough to tell that
        // SwiftPM's answer about it changed: a write moves its mtime. Reading
        // every file again here would repeat the index's own source hashing.
        let metadata = std::fs::metadata(root.join(&path)).map_err(|e| io_error(&path, e))?;
        hasher.write(&metadata.len().to_le_bytes());
        if let Ok(modified) = metadata.modified()
            && let Ok(age) = modified.duration_since(std::time::UNIX_EPOCH)
        {
            hasher.write(&age.as_nanos().to_le_bytes());
        }
    }
    Ok(format!("{:016x}", hasher.finish()))
}

/// Every file below `directory`, relative to the package root.
fn collect(directory: &Path, root: &Path, paths: &mut Vec<PathBuf>) -> Result<(), Error> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io_error(directory, e)),
    };
    for entry in entries {
        let entry = entry.map_err(|e| io_error(directory, e))?;
        let path = entry.path();
        if entry.file_type().map_err(|e| io_error(&path, e))?.is_dir() {
            collect(&path, root, paths)?;
        } else {
            paths.push(
                path.strip_prefix(root)
                    .expect("a package file below the root")
                    .to_path_buf(),
            );
        }
    }
    Ok(())
}

fn io_error(path: &Path, error: std::io::Error) -> Error {
    Error::new(format!("{}: {error}", path.display()))
}
