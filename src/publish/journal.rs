//! The journal of a publication: one record per destination, apart from the immutable forge release.
//!
//! * Per attempt (an upload made, a stop, a deferral, a failure): an immutable file of the forge's generic package registry,
//!   `cidr-publication/<repository name>-<tag>/<destination>.<run>.json`.
//! * Per destination that is complete: one file with fixed bytes, `<destination>.complete.json`. A second start of the same release
//!   writes the same bytes (the registry answers "same") and so changes nothing.
//! * On the host: a local JSON-lines file, one line per attempt.
//! * Optionally the owner's journal repository (`releases/journal.jsonl`): one line per upload, appended through the forge's
//!   contents interface by the blob that was read.
use crate::{Error, Result};
use cidf::{Api, NewFile, PackageFile, RepoId};
use serde::Serialize;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

/// One record of a destination.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Entry {
    pub repository: String,
    pub tag: String,
    pub commit: String,
    pub destination: String,
    pub registry: String,
    pub name: String,
    pub version: String,
    /// The digest the release record expects.
    pub expected: String,
    /// What the destination showed, when it showed something.
    pub observed: Option<String>,
    /// `complete`, `stopped`, `deferred`, `failed`, `planned`, `unsupported`, `skipped`.
    pub outcome: String,
    pub detail: String,
    pub not_before: Option<u64>,
    /// An upload was made in this attempt.
    pub uploaded: bool,
    pub run: String,
    pub time: u64,
}

pub trait Sink: Send + Sync {
    /// Record an attempt (or a stop). Called for every destination that was not already complete.
    fn attempt(&self, entry: &Entry) -> Result<()>;
    /// Record that a destination is complete (fixed bytes: written once).
    fn complete(&self, entry: &Entry) -> Result<()>;
}

/// A name of a destination as a file name.
pub fn file_stem(destination: &str) -> String {
    destination
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect::<String>()
        .trim_start_matches('.')
        .to_owned()
}

pub struct Brain {
    pub repo: RepoId,
    pub path: String,
    pub author: Option<(String, String)>,
}

pub struct ForgeJournal {
    pub api: Box<dyn Api>,
    pub owner: String,
    pub version: String,
    pub local: Option<PathBuf>,
    pub brain: Option<Brain>,
    local_lock: Mutex<()>,
}

impl ForgeJournal {
    pub fn new(
        api: Box<dyn Api>,
        owner: &str,
        repository_name: &str,
        tag: &str,
        local: Option<PathBuf>,
        brain: Option<Brain>,
    ) -> ForgeJournal {
        ForgeJournal {
            api,
            owner: owner.to_owned(),
            version: format!("{repository_name}-{tag}"),
            local,
            brain,
            local_lock: Mutex::new(()),
        }
    }

    fn put(&self, file: &str, bytes: &[u8]) -> Result<()> {
        let target = PackageFile::new(
            self.owner.as_str(),
            "cidr-publication",
            self.version.as_str(),
            file,
        )?;
        self.api.package_put(&target, bytes)?;
        Ok(())
    }

    fn append_brain(&self, brain: &Brain, line: &str) -> Result<()> {
        for attempt in 1..=5 {
            let held = self.api.file(&brain.repo, &brain.path, "main")?;
            let mut text = held.unwrap_or_default();
            text.extend_from_slice(line.as_bytes());
            text.push(b'\n');
            let written = self.api.write_file(
                &brain.repo,
                &NewFile {
                    path: brain.path.clone(),
                    content: text,
                    message: "releases: one upload".to_owned(),
                    branch: Some("main".to_owned()),
                    author: brain.author.clone(),
                },
            );
            match written {
                Ok(_) => return Ok(()),
                // A concurrent change: read again.
                Err(cidf::Error::Status {
                    status: 409 | 422, ..
                }) if attempt < 5 => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Err(Error::Failed("the journal repository kept changing".into()))
    }
}

impl Sink for ForgeJournal {
    fn attempt(&self, entry: &Entry) -> Result<()> {
        let mut line = serde_json::to_string(entry)?;
        if let Some(path) = &self.local {
            let _guard = self.local_lock.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)?;
            line.push('\n');
            file.write_all(line.as_bytes())?;
            line.pop();
        }
        let mut bytes = serde_json::to_vec_pretty(entry)?;
        bytes.push(b'\n');
        let name = format!(
            "{}.{}.json",
            file_stem(&entry.destination),
            file_stem(&entry.run)
        );
        self.put(&name, &bytes)?;
        if entry.uploaded {
            if let Some(brain) = &self.brain {
                self.append_brain(brain, &line)?;
            }
        }
        Ok(())
    }

    fn complete(&self, entry: &Entry) -> Result<()> {
        // Fixed bytes: no time, no run. The same release gives the same file.
        let fixed = serde_json::json!({
            "repository": entry.repository, "tag": entry.tag, "commit": entry.commit,
            "destination": entry.destination, "name": entry.name, "version": entry.version,
            "digest": entry.expected, "outcome": "complete"
        });
        let mut bytes = serde_json::to_vec_pretty(&fixed)?;
        bytes.push(b'\n');
        self.put(
            &format!("{}.complete.json", file_stem(&entry.destination)),
            &bytes,
        )
    }
}

/// A sink that keeps what it was given (the tests').
#[derive(Default)]
pub struct Memory {
    pub attempts: Mutex<Vec<Entry>>,
    pub completes: Mutex<Vec<Entry>>,
}

impl Sink for Memory {
    fn attempt(&self, entry: &Entry) -> Result<()> {
        self.attempts.lock().unwrap().push(entry.clone());
        Ok(())
    }

    fn complete(&self, entry: &Entry) -> Result<()> {
        self.completes.lock().unwrap().push(entry.clone());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_destination_is_a_plain_file_stem() {
        assert_eq!(file_stem("npm:@team/tool"), "npm__team_tool");
        assert_eq!(file_stem(".hidden"), "hidden");
        assert_eq!(file_stem("crates.io:ctyp"), "crates.io_ctyp");
    }
}
