//! The source hand-over between the fetch unit and the build unit.
//!
//! A unit that runs a repository's own code holds no credential, ever. A private repository cannot be read without one. So the
//! read and the build are two units: `cidr release source` (holds a read-only forge credential, runs no repository code) makes
//! the gates that need the forge, fetches exactly the gated commit and writes it as a git bundle with a small manifest into a
//! directory only its account can write; `cidr release spool --source DIR` (holds nothing) reads that directory with the same
//! ownership, mode, symlink and link checks as the package spool ([`super::spool`]), re-checks the bundle's digest and the tree
//! of the commit against the manifest, and builds.
//!
//! The directory holds `source.bundle` (a git bundle of one ref, `refs/heads/source`, the gated commit and its history) and
//! `source.json` (written last, so that a directory without it is never read):
//!
//! ```json
//! { "schema": 1, "repository": "owner/name", "program": "prog", "version": "1.2.0", "tag": "v1.2.0",
//!   "commit": "<40 hex>", "tree": "<40 hex>", "bundle_sha256": "<64 hex>" }
//! ```
use super::spool::{sys, SpoolConfig};
use crate::worker::pack::sha256_hex;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Command;

/// The manifest file of a source directory.
pub const MANIFEST: &str = "source.json";
/// The bundle file of a source directory.
pub const BUNDLE: &str = "source.bundle";
/// The ref the bundle carries.
pub const REF: &str = "refs/heads/source";

fn refused(message: impl Into<String>) -> Error {
    Error::Refused(message.into())
}

fn failed(message: impl Into<String>) -> Error {
    Error::Failed(message.into())
}

/// What the fetch unit says it fetched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceManifest {
    pub schema: u32,
    pub repository: String,
    pub program: String,
    pub version: String,
    pub tag: String,
    pub commit: String,
    /// The git tree of the commit: what the checkout of the bundle must have.
    pub tree: String,
    pub bundle_sha256: String,
}

fn hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Run `git` with nothing of the host's configuration and no prompt; the repository's own files never configure it. `extra`
/// is added to the (otherwise empty) environment of this one process.
pub(crate) fn git(dir: Option<&Path>, args: &[&str], extra: &[(String, String)]) -> Result<String> {
    let none = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let mut command = Command::new("git");
    if let Some(dir) = dir {
        command.arg("-C").arg(dir);
    }
    command
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", none)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", none)
        .env("GIT_TERMINAL_PROMPT", "0");
    for (name, value) in extra {
        command.env(name, value);
    }
    let output = command
        .output()
        .map_err(|e| failed(format!("cannot run git: {e}")))?;
    if !output.status.success() {
        return Err(failed(format!(
            "git {} failed: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Check `commit` out clean and detached in the repository `dest`, and confirm it is the HEAD.
pub(crate) fn checkout(dest: &Path, commit: &str) -> Result<()> {
    git(
        Some(dest),
        &[
            "-c",
            "advice.detachedHead=false",
            "checkout",
            "-q",
            "--force",
            "--detach",
            commit,
        ],
        &[],
    )?;
    git(Some(dest), &["clean", "-q", "-ffdx"], &[])?;
    let head = git(Some(dest), &["rev-parse", "HEAD"], &[])?;
    if head != commit {
        return Err(failed(format!("the checkout is {head}, not {commit}")));
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn mode(path: &Path, bits: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(bits))
        .map_err(|e| failed(format!("cannot set the mode of {}: {e}", path.display())))
}

#[cfg(not(unix))]
pub(crate) fn mode(_: &Path, _: u32) -> Result<()> {
    Ok(())
}

/// One file of a unit's output directory: its directories made with the mode only its account can write, the file 0644.
pub(crate) fn write_file(root: &Path, relative: &str, bytes: &[u8]) -> Result<()> {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        if parent != root {
            std::fs::create_dir_all(parent)?;
            for dir in parent.ancestors().take_while(|dir| *dir != root) {
                mode(dir, 0o755)?;
            }
        }
    }
    std::fs::write(&path, bytes)
        .map_err(|e| failed(format!("cannot write {}: {e}", path.display())))?;
    mode(&path, 0o644)
}

/// Read the fetch unit's directory and check the commit out into `dest` (a directory that does not exist yet).
///
/// Refused, with the reason: a directory, node, symlink, link or mode the spool rules refuse; a manifest that is not this
/// repository's, this tag's or (when given) this commit's; a bundle whose digest is not the manifest's; a commit the bundle
/// does not carry on [`REF`]; a tree that is not the manifest's.
pub fn read(
    config: &SpoolConfig,
    repository: &str,
    tag: &str,
    commit: Option<&str>,
    dest: &Path,
    scratch: &Path,
) -> Result<SourceManifest> {
    let refuse = |detail: String| refused(format!("the source directory is refused: {detail}"));
    sys::check_directory_chain(config)?;
    let bytes = sys::read_file(&config.dir, Path::new(MANIFEST), config.owner)?;
    let manifest: SourceManifest = serde_json::from_slice(&bytes)
        .map_err(|e| refuse(format!("{MANIFEST} is not a source manifest: {e}")))?;
    if manifest.schema != 1 {
        return Err(refuse(format!(
            "{MANIFEST} has schema {}, this cidr reads 1",
            manifest.schema
        )));
    }
    if !hex(&manifest.commit, 40) || !hex(&manifest.tree, 40) || !hex(&manifest.bundle_sha256, 64) {
        return Err(refuse(format!(
            "{MANIFEST} holds a commit, tree or digest that is not hex of the right length"
        )));
    }
    for (what, found, wanted) in [
        ("repository", manifest.repository.as_str(), repository),
        ("tag", manifest.tag.as_str(), tag),
    ] {
        if found != wanted {
            return Err(refuse(format!(
                "it was fetched for the {what} {found:?}, this run is for {wanted:?}"
            )));
        }
    }
    if let Some(wanted) = commit {
        if manifest.commit != wanted {
            return Err(refuse(format!(
                "it was fetched at {}, this run was started for {wanted}",
                manifest.commit
            )));
        }
    }
    let bundle = sys::read_file(&config.dir, Path::new(BUNDLE), config.owner)?;
    let got = sha256_hex(&bundle);
    if got != manifest.bundle_sha256 {
        return Err(refuse(format!(
            "{BUNDLE} is {got}, {MANIFEST} says {}: it was changed after the manifest was written",
            manifest.bundle_sha256
        )));
    }
    let copy = scratch.join("source.bundle");
    std::fs::write(&copy, &bundle)?;
    git(None, &["init", "-q", &dest.display().to_string()], &[])?;
    // git checks every object against its id while it unpacks the bundle: the commit it names is the content it carries.
    git(
        Some(dest),
        &[
            "fetch",
            "-q",
            "--no-tags",
            &copy.display().to_string(),
            &format!("+{REF}:{REF}"),
        ],
        &[],
    )?;
    let head = git(Some(dest), &["rev-parse", REF], &[])?;
    if head != manifest.commit {
        return Err(refuse(format!(
            "the bundle carries {head} on {REF}, {MANIFEST} says {}",
            manifest.commit
        )));
    }
    checkout(dest, &manifest.commit)?;
    let tree = git(Some(dest), &["rev-parse", "HEAD^{tree}"], &[])?;
    if tree != manifest.tree {
        return Err(refuse(format!(
            "the tree of {} is {tree}, {MANIFEST} says {}",
            manifest.commit, manifest.tree
        )));
    }
    Ok(manifest)
}
