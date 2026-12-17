//! Deterministic packing of a release staging directory into `bundle.tar.gz`.

use std::io::Write;
use std::path::Path;

use flate2::{Compression, GzBuilder};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::{Error, Result};

/// One file inside the bundle, as recorded in `release.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    /// Path inside the bundle, using `/` separators.
    pub path: String,
    /// Hex SHA-256 of the file contents.
    pub sha256: String,
    /// File length in bytes.
    pub size: u64,
}

/// Lowercase hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

struct Entry {
    path: String,
    is_dir: bool,
    data: Vec<u8>,
}

fn collect(dir: &Path) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for item in WalkDir::new(dir).min_depth(1).follow_links(false) {
        let item =
            item.map_err(|err| Error::Failed(format!("cannot walk {}: {err}", dir.display())))?;
        let relative = item
            .path()
            .strip_prefix(dir)
            .map_err(|err| Error::Failed(format!("cannot make path relative: {err}")))?;
        let mut parts = Vec::new();
        for component in relative.components() {
            match component {
                std::path::Component::Normal(part) => {
                    parts.push(part.to_string_lossy().into_owned());
                }
                _ => {
                    return Err(Error::Refused(format!(
                        "unexpected path component in {}",
                        relative.display()
                    )));
                }
            }
        }
        let path = parts.join("/");
        let file_type = item.file_type();
        if file_type.is_symlink() {
            return Err(Error::Refused(format!(
                "symlinks are not allowed in a release bundle: {path}"
            )));
        } else if file_type.is_dir() {
            entries.push(Entry {
                path,
                is_dir: true,
                data: Vec::new(),
            });
        } else if file_type.is_file() {
            let data = std::fs::read(item.path())?;
            entries.push(Entry {
                path,
                is_dir: false,
                data,
            });
        } else {
            return Err(Error::Refused(format!(
                "special files are not allowed in a release bundle: {path}"
            )));
        }
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

/// Pack everything under `dir` into a deterministic gzipped tarball.
///
/// Returns the archive bytes and the sorted list of regular files inside it.
pub fn pack(dir: &Path) -> Result<(Vec<u8>, Vec<FileEntry>)> {
    let entries = collect(dir)?;
    let mut tar = tar::Builder::new(Vec::new());
    let mut files = Vec::new();

    for entry in &entries {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(if entry.is_dir {
            tar::EntryType::Directory
        } else {
            tar::EntryType::Regular
        });
        header.set_mode(if entry.is_dir { 0o755 } else { 0o644 });
        header.set_size(if entry.is_dir {
            0
        } else {
            entry.data.len() as u64
        });
        header.set_mtime(0);
        header.set_uid(0);
        header.set_gid(0);
        header
            .set_username("")
            .map_err(|err| Error::Failed(format!("cannot clear tar user name: {err}")))?;
        header
            .set_groupname("")
            .map_err(|err| Error::Failed(format!("cannot clear tar group name: {err}")))?;

        let path = if entry.is_dir {
            format!("{}/", entry.path)
        } else {
            entry.path.clone()
        };
        let data: &[u8] = if entry.is_dir { &[] } else { &entry.data };
        tar.append_data(&mut header, &path, data)
            .map_err(|err| Error::Failed(format!("cannot add {path} to bundle: {err}")))?;

        if !entry.is_dir {
            files.push(FileEntry {
                path: entry.path.clone(),
                sha256: sha256_hex(&entry.data),
                size: entry.data.len() as u64,
            });
        }
    }

    let tar_bytes = tar
        .into_inner()
        .map_err(|err| Error::Failed(format!("cannot finish tar archive: {err}")))?;
    let mut gz = GzBuilder::new()
        .mtime(0)
        .write(Vec::new(), Compression::default());
    gz.write_all(&tar_bytes)?;
    let bytes = gz
        .finish()
        .map_err(|err| Error::Failed(format!("cannot finish gzip stream: {err}")))?;
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok((bytes, files))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_sorted_with_fixed_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("worker")).unwrap();
        std::fs::create_dir_all(tmp.path().join("assets")).unwrap();
        std::fs::write(tmp.path().join("wrangler.json"), "{}").unwrap();
        std::fs::write(tmp.path().join("worker/index.js"), "export default {};").unwrap();
        std::fs::write(tmp.path().join("assets/index.html"), "<h1>x</h1>").unwrap();

        let (bytes, files) = pack(tmp.path()).unwrap();
        let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["assets/index.html", "worker/index.js", "wrangler.json"]
        );

        let decoder = flate2::read::GzDecoder::new(bytes.as_slice());
        let mut archive = tar::Archive::new(decoder);
        let entries: Vec<_> = archive
            .entries()
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let path = entry.path().unwrap().into_owned();
                let header = entry.header().clone();
                (
                    path.to_string_lossy().into_owned(),
                    header.mode().unwrap(),
                    header.mtime().unwrap(),
                    header.uid().unwrap(),
                    header.gid().unwrap(),
                )
            })
            .collect();
        assert_eq!(entries[0], ("assets/".to_owned(), 0o755, 0, 0, 0));
        assert_eq!(entries[1], ("assets/index.html".to_owned(), 0o644, 0, 0, 0));
        assert_eq!(entries[2], ("worker/".to_owned(), 0o755, 0, 0, 0));
        assert_eq!(entries[3], ("worker/index.js".to_owned(), 0o644, 0, 0, 0));
        assert_eq!(entries[4], ("wrangler.json".to_owned(), 0o644, 0, 0, 0));
    }
}
