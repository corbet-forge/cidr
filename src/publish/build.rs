//! `cidr release spool`: the build unit's command, the side of the publication that runs the repository's own code.
//!
//! The settled shape of a release that goes to registries is a PAIR of host units. This is the first: it holds no credential
//! of any kind (it reads the forge as anybody does, and refuses to start while a secret is in its environment), re-checks the
//! gates itself (the signature of the tag, the commit on `main`, the CI, the public release and its record), fetches exactly
//! the tagged commit, runs the program's own `build` command on it, and writes what the program declares as the package of
//! each package channel (`crates`, `npm`, `pypi`, `aur`) into a spool directory that only its own account can write. The
//! second unit, `cidr release publish --from <spool>`, holds the registry keys, never runs repository code and takes the
//! bytes of those channels from nowhere else ([`super::spool`]).
//!
//! The spool is written for one tag of one repository: the package files, then `packages.json` last, so that a directory
//! without a manifest is never read as a spool. It must not exist yet or be empty: a build starts from nothing.
use super::gates::{self, Signature};
use super::spool::{Manifest, MANIFEST};
use crate::release::flow;
use crate::release::forge::{require_tokenless, Forge};
use crate::release::record::Package;
use crate::release::{package_file, PACKAGE_CHANNELS};
use crate::worker::pack::sha256_hex;
use crate::{Error, Result};
use cidf::http::Http;
use cidf::RepoId;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

fn refused(message: impl Into<String>) -> Error {
    Error::Refused(message.into())
}

fn failed(message: impl Into<String>) -> Error {
    Error::Failed(message.into())
}

/// What one run needs.
#[derive(Debug, Clone)]
pub struct Options {
    /// The forge's web address (https).
    pub forge: String,
    pub repo: RepoId,
    pub tag: String,
    /// The commit the unit was started for, when it was.
    pub commit: Option<String>,
    pub signer: String,
    pub signature: Signature,
    pub branch: String,
    pub ci_wait: Duration,
    pub ci_poll: Duration,
    pub ci_workflow: String,
    /// Where `git` fetches the source from (default: the forge's own address of the repository).
    pub source_url: Option<String>,
    /// The spool directory to write: absent or empty.
    pub out: PathBuf,
}

/// What a run wrote.
#[derive(Debug)]
pub struct Built {
    pub commit: String,
    /// The files of the spool, relative to it, with their digests; none when the table asks for no package channel.
    pub files: Vec<(String, String)>,
}

/// Run `git` with nothing of the host's configuration and no prompt; the repository's own files never configure it.
fn git(dir: Option<&Path>, args: &[&str]) -> Result<String> {
    let none = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let mut command = Command::new("git");
    if let Some(dir) = dir {
        command.arg("-C").arg(dir);
    }
    let output = command
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", none)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", none)
        .env("GIT_TERMINAL_PROMPT", "0")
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

/// Exactly the commit `commit` of `branch`, checked out clean into `dest` (an empty directory).
fn fetch_source(url: &str, branch: &str, commit: &str, dest: &Path) -> Result<()> {
    git(None, &["init", "-q", &dest.display().to_string()])?;
    let refspec = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
    git(Some(dest), &["fetch", "-q", "--no-tags", url, &refspec])?;
    git(
        Some(dest),
        &["cat-file", "-e", &format!("{commit}^{{commit}}")],
    )
    .map_err(|_| {
        refused(format!(
            "the source {url} has no commit {commit} on {branch}"
        ))
    })?;
    git(
        Some(dest),
        &[
            "merge-base",
            "--is-ancestor",
            commit,
            &format!("refs/remotes/origin/{branch}"),
        ],
    )
    .map_err(|_| refused(format!("{commit} is not on {branch} of {url}")))?;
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
    )?;
    git(Some(dest), &["clean", "-q", "-ffdx"])?;
    let head = git(Some(dest), &["rev-parse", "HEAD"])?;
    if head != commit {
        return Err(failed(format!("the checkout is {head}, not {commit}")));
    }
    Ok(())
}

#[cfg(unix)]
fn mode(path: &Path, bits: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(bits))
        .map_err(|e| failed(format!("cannot set the mode of {}: {e}", path.display())))
}

#[cfg(not(unix))]
fn mode(_: &Path, _: u32) -> Result<()> {
    Ok(())
}

/// One file of the spool: its directories made with the mode only its account can write, the file itself 0644.
fn write_spool_file(root: &Path, relative: &str, bytes: &[u8]) -> Result<()> {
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

/// Run the build unit once.
pub fn run(options: &Options, http: Arc<dyn Http>) -> Result<Built> {
    // The process that runs the repository's code never holds a secret: refuse to start while one is in the environment.
    require_tokenless()?;
    // The verdicts of the gates come from this address: https, or plain http to this machine alone.
    super::require_https("--forge", &options.forge, &[])?;
    if options.out.exists() && std::fs::read_dir(&options.out)?.next().is_some() {
        return Err(refused(format!(
            "{} is not empty: a build starts from nothing",
            options.out.display()
        )));
    }
    let repository = format!("{}/{}", options.repo.owner, options.repo.name);
    let forge = Forge::anonymous(&options.forge, &repository, http, Duration::from_secs(20))?;
    let gate = gates::Gates {
        signer: options.signer.clone(),
        signature: options.signature,
        branch: options.branch.clone(),
        ci_wait: options.ci_wait,
        ci_poll: options.ci_poll,
        ci_workflow: options.ci_workflow.clone(),
    };
    let verified = gates::verify(
        &forge,
        &options.tag,
        options.commit.as_deref(),
        &gate,
        &|d| std::thread::sleep(d),
    )?;
    let record = &verified.record;
    let commit = verified.commit.clone();

    let parent = options
        .out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let scratch = tempfile::Builder::new()
        .prefix("cidr-spool-")
        .tempdir_in(parent)?;
    let source = scratch.path().join("src");
    let default_url = format!("{}/{}.git", forge.base(), repository);
    let url = options.source_url.as_deref().unwrap_or(&default_url);
    fetch_source(url, &options.branch, &commit, &source)?;

    // The table of the commit (read here, from the checkout this unit made) names the program, its channels and its packages.
    let (config, _) = flow::select_program(&source, Some(&record.program))?;
    let asked: BTreeSet<&str> = config
        .channels
        .iter()
        .map(String::as_str)
        .filter(|c| PACKAGE_CHANNELS.contains(c))
        .collect();
    if asked.is_empty() {
        eprintln!(
            "cidr release spool: {} asks for no package channel: nothing to build",
            config.name
        );
        return Ok(Built {
            commit,
            files: Vec::new(),
        });
    }
    for channel in &asked {
        if !config.packages.iter().any(|p| p.registry == *channel) {
            return Err(refused(format!(
                "program {} asks for the {channel} channel and declares no package for it (packages = [{{ registry = \"{channel}\", name = ..., file = ... }}])",
                config.name
            )));
        }
    }

    // The program's own build, on exactly this commit, in a scratch directory, with the allowlisted environment and no credential.
    let built = scratch.path().join("build");
    if !flow::build_files(&source, Some(&config.name), &built)? {
        return Err(failed(format!(
            "the build command of {} failed",
            config.name
        )));
    }
    let info: serde_json::Value = serde_json::from_slice(&std::fs::read(built.join("build.json"))?)
        .map_err(|e| failed(format!("build.json is not readable: {e}")))?;
    if info["commit"] != commit || info["version"] != record.version.as_str() {
        return Err(refused(format!(
            "the build is of {} {}, the release being published is {} at {commit}",
            info["version"], info["commit"], record.version
        )));
    }

    let files_dir = built.join("files");
    let mut packages: Vec<Package> = Vec::new();
    let mut staged: Vec<(String, Vec<u8>)> = Vec::new();
    let mut take = |registry: &str, name: &str, template: &str, to: String| -> Result<()> {
        let file = package_file(template, &record.version);
        let path = files_dir.join(&file);
        let meta = std::fs::symlink_metadata(&path).map_err(|_| {
            refused(format!(
                "the build left no {file}, the {registry} package {name} the table declares"
            ))
        })?;
        if !meta.is_file() {
            return Err(refused(format!("{file} is not a regular file")));
        }
        let bytes = std::fs::read(&path)?;
        if staged.iter().any(|(path, _)| *path == to) {
            return Err(refused(format!("the spool would hold {to} twice")));
        }
        packages.push(Package {
            registry: registry.to_owned(),
            name: name.to_owned(),
            file: to.clone(),
            sha256: sha256_hex(&bytes),
        });
        staged.push((to, bytes));
        Ok(())
    };
    for package in config
        .packages
        .iter()
        .filter(|p| asked.contains(p.registry.as_str()))
    {
        if package.registry == "aur" {
            let srcinfo = package.srcinfo.as_deref().unwrap_or_default();
            take(
                "aur",
                &package.name,
                &package.file,
                format!("aur/{}/PKGBUILD", package.name),
            )?;
            take(
                "aur",
                &package.name,
                srcinfo,
                format!("aur/{}/.SRCINFO", package.name),
            )?;
        } else {
            take(
                &package.registry,
                &package.name,
                &package.file,
                package_file(&package.file, &record.version),
            )?;
        }
    }

    // The spool: files first, the manifest last.
    std::fs::create_dir_all(&options.out)?;
    mode(&options.out, 0o755)?;
    for (path, bytes) in &staged {
        write_spool_file(&options.out, path, bytes)?;
    }
    let manifest = Manifest {
        schema: 1,
        repository,
        program: record.program.clone(),
        version: record.version.clone(),
        tag: record.tag.clone(),
        commit: commit.clone(),
        packages: packages.clone(),
    };
    let mut text = serde_json::to_string_pretty(&manifest)?;
    text.push('\n');
    write_spool_file(&options.out, MANIFEST, text.as_bytes())?;
    eprintln!(
        "cidr release spool: {} package file(s) for {} written to {}",
        packages.len(),
        record.tag,
        options.out.display()
    );
    Ok(Built {
        commit,
        files: packages.into_iter().map(|p| (p.file, p.sha256)).collect(),
    })
}
