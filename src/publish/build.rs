//! `cidr release spool`: the build unit's command, the side of the publication that runs the repository's own code.
//!
//! The settled shape of a release that goes to registries is THREE host units, and a unit that runs repository code holds no
//! credential: `cidr release source` (the fetch unit: a read-only forge credential, never runs repository code), this command
//! (the build unit: nothing, runs the repository's code) and `cidr release publish` (the registry keys, never runs repository
//! code). For a public repository the build unit does the fetch itself, anonymously: it re-checks the gates (the signature of
//! the tag, the commit on `main`, the CI, the public release and its record) and fetches exactly the tagged commit. For a
//! private repository it takes the gated commit and the facts of the release from the fetch unit's directory (`--source`,
//! [`super::source`]) and asks the forge nothing. Either way it runs the program's own `build` command on the commit and writes
//! what the program declares as the package of each package channel (`crates`, `npm`, `pypi`, `jsr`, `aur`) into a spool directory
//! that only its own account can write. The publish unit, `cidr release publish --from <spool>`, takes the bytes of those
//! channels from nowhere else ([`super::spool`]).
//!
//! The spool is written for one tag of one repository: the package files, then `packages.json` last, so that a directory
//! without a manifest is never read as a spool. It must not exist yet or be empty: a build starts from nothing.
use super::gates::{self, Signature};
use super::source::{self, mode, write_file as write_spool_file};
use super::spool::{Manifest, SpoolConfig, MANIFEST};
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
use std::sync::Arc;
use std::time::Duration;

fn refused(message: impl Into<String>) -> Error {
    Error::Refused(message.into())
}

fn failed(message: impl Into<String>) -> Error {
    Error::Failed(message.into())
}

/// Refuse a toolchain that differs from the gated record's, naming the tool and both versions, before building.
/// A version mismatch also names which provision source the record gives the tool (when it gives one), so the
/// refusal says where the record's tool can be provided from again.
fn check_toolchain(
    recorded: &crate::release::record::Toolchain,
    source: &Path,
    build: &[String],
    runtime: &flow::BuildRuntime,
) -> Result<()> {
    // `flow::toolchain_of` runs the same probes the build step ran (with this program's build, so ccid is
    // probed exactly when the build step probed it, and inside the runtime when the build is wrapped); the
    // comparison is against the record's fields.
    let mine = flow::toolchain_of(source, build, runtime);
    for (tool, recorded_name, wanted, found) in [
        ("cargo", "cargo", &recorded.cargo, &mine.cargo),
        ("rustc", "rustc", &recorded.rustc, &mine.rustc),
        ("npm", "npm", &recorded.npm, &mine.npm),
        ("python3", "python", &recorded.python, &mine.python),
        ("ccid", "ccid", &recorded.ccid, &mine.ccid),
    ] {
        let provision = recorded.provision.get(recorded_name);
        match (wanted, found) {
            (Some(want), Some(got)) if want != got => {
                let source_text = match provision {
                    Some(source) => {
                        format!("; the record names {recorded_name} as provided from {source}")
                    }
                    None => String::new(),
                };
                return Err(refused(format!(
                    "the {tool} version on this machine is {got}, the release record says {want}: the toolchain differs, so the bytes would differ; build with {tool} {want}{source_text}"
                )));
            }
            (Some(want), None) => {
                let source_text = match provision {
                    Some(source) => {
                        format!("; the record names {recorded_name} as provided from {source}")
                    }
                    None => String::new(),
                };
                return Err(refused(format!(
                    "the release record was built with {tool} {want}, and this machine has no {tool}: the toolchain differs, so the bytes would differ{source_text}"
                )));
            }
            _ => {}
        }
    }
    Ok(())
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
    /// The fetch unit's directory (`cidr release source`): the source and the facts of the release come from it, and the forge
    /// is not asked at all (`forge` and `signer` are unused). None for a public repository read anonymously.
    pub source: Option<SpoolConfig>,
    /// The spool directory to write: absent or empty.
    pub out: PathBuf,
}

/// What a run wrote.
#[derive(Debug)]
pub struct Built {
    pub commit: String,
    /// The files of the spool, relative to it, with their digests; none when the table asks for no package channel (the manifest is written all the same, naming no package).
    pub files: Vec<(String, String)>,
}

/// What the build is for: from the gated release record, or from the fetch unit's manifest.
struct Facts {
    program: String,
    version: String,
    tag: String,
    commit: String,
    /// The declared packages of the gated release (a library record), in declaration order; empty otherwise.
    packages: Vec<Package>,
    /// The toolchain of the gated release (a library record); empty for a binary or a fetched source.
    toolchain: crate::release::record::Toolchain,
    /// The names of the gated release's assets (a library record), for the conformance check.
    assets: Vec<String>,
}

/// The spool, written: the files first, then the manifest, in modes only the build account can change.
fn write_spool(out: &Path, manifest: &Manifest, files: &[(String, Vec<u8>)]) -> Result<()> {
    std::fs::create_dir_all(out)?;
    mode(out, 0o755)?;
    for (path, bytes) in files {
        write_spool_file(out, path, bytes)?;
    }
    let mut text = serde_json::to_string_pretty(manifest)?;
    text.push('\n');
    write_spool_file(out, MANIFEST, text.as_bytes())?;
    Ok(())
}

/// Exactly the commit `commit` of `branch`, checked out clean into `dest` (an empty directory), fetched anonymously.
fn fetch_source(url: &str, branch: &str, commit: &str, dest: &Path) -> Result<()> {
    source::git(None, &["init", "-q", &dest.display().to_string()], &[])?;
    let refspec = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
    source::git(
        Some(dest),
        &["fetch", "-q", "--no-tags", url, &refspec],
        &[],
    )?;
    source::git(
        Some(dest),
        &["cat-file", "-e", &format!("{commit}^{{commit}}")],
        &[],
    )
    .map_err(|_| {
        refused(format!(
            "the source {url} has no commit {commit} on {branch}"
        ))
    })?;
    source::git(
        Some(dest),
        &[
            "merge-base",
            "--is-ancestor",
            commit,
            &format!("refs/remotes/origin/{branch}"),
        ],
        &[],
    )
    .map_err(|_| refused(format!("{commit} is not on {branch} of {url}")))?;
    source::checkout(dest, commit)
}

/// Run the build unit once.
pub fn run(options: &Options, http: Arc<dyn Http>) -> Result<Built> {
    // The process that runs the repository's code never holds a secret: refuse to start while one is in the environment.
    require_tokenless()?;
    if options.out.exists() && std::fs::read_dir(&options.out)?.next().is_some() {
        return Err(refused(format!(
            "{} is not empty: a build starts from nothing",
            options.out.display()
        )));
    }
    let repository = format!("{}/{}", options.repo.owner, options.repo.name);
    let parent = options
        .out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let scratch = tempfile::Builder::new()
        .prefix("cidr-spool-")
        .tempdir_in(parent)?;
    let source = scratch.path().join("src");
    let facts = match &options.source {
        // A private repository: the fetch unit made the gates and fetched; this unit has no forge access at all.
        Some(config) => {
            let manifest = source::read(
                config,
                &repository,
                &options.tag,
                options.commit.as_deref(),
                &source,
                scratch.path(),
            )?;
            eprintln!(
                "cidr release spool: source of {} at {} read from {}",
                manifest.tag,
                manifest.commit,
                config.dir.display()
            );
            Facts {
                program: manifest.program,
                version: manifest.version,
                tag: manifest.tag,
                commit: manifest.commit,
                packages: Vec::new(),
                toolchain: Default::default(),
                assets: Vec::new(),
            }
        }
        // A public repository: the same gates, with the forge read anonymously, and the commit fetched here.
        None => {
            // The verdicts of the gates come from this address: https, or plain http to this machine alone.
            super::require_https("--forge", &options.forge, &[])?;
            let forge =
                Forge::anonymous(&options.forge, &repository, http, Duration::from_secs(20))?;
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
            let default_url = format!("{}/{}.git", forge.base(), repository);
            let url = options.source_url.as_deref().unwrap_or(&default_url);
            fetch_source(url, &options.branch, &verified.commit, &source)?;
            Facts {
                program: verified.record.program.clone(),
                version: verified.record.version.clone(),
                tag: verified.record.tag.clone(),
                commit: verified.commit,
                packages: verified.record.packages.clone(),
                toolchain: verified.record.toolchain.clone(),
                assets: verified
                    .record
                    .assets
                    .iter()
                    .map(|asset| asset.name.clone())
                    .collect(),
            }
        }
    };
    let commit = facts.commit.clone();
    let record = &facts;

    // The table of the commit (read here, from the checkout this unit made) names the program, its channels and its packages.
    let (config, _) = flow::select_program(&source, Some(&record.program))?;
    // A forge package is staged too, though no registry takes it: it needs no `forge` in channels, so it is
    // asked for by being declared.
    let mut asked: BTreeSet<&str> = config
        .channels
        .iter()
        .map(String::as_str)
        .filter(|c| PACKAGE_CHANNELS.contains(c))
        .collect();
    if config.packages.iter().any(|p| p.registry == "forge") {
        asked.insert("forge");
    }
    if asked.is_empty() {
        // The result is explicit, not an absence: a spool whose manifest names no package. A unit that seals the spool (and the
        // publish unit, which opens it only when a package channel is in its plan) reads the fact instead of inferring it from
        // a missing file.
        write_spool(
            &options.out,
            &Manifest {
                schema: 1,
                repository,
                program: record.program.clone(),
                version: record.version.clone(),
                tag: record.tag.clone(),
                commit: commit.clone(),
                packages: Vec::new(),
            },
            &[],
        )?;
        eprintln!(
            "cidr release spool: {} asks for no package channel: nothing to build, an empty spool for {} written to {}",
            config.name,
            record.tag,
            options.out.display()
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
    // A library: the gated record's packages and assets must be exactly what the table declares, and this machine's
    // How the build meets a declared [runtime] on this host: the unit's explicit CIDR_SPOOL_RUNTIME (never a silent
    // fallback). The checkout has no origin, so a provisioned runtime keys its state by the repository's forge URL.
    // In provisioned mode a record that names a toolchain provision needs a ccid that can provide it
    // (`runtime-toolchain`); the one `ccid capabilities` ask answers both that and the offline mode. The
    // prep step that ran `ccid runtime-provision --toolchain <record>` into `CCID_RUNTIME_PROVISIONED` is
    // the host's, not cidr's.
    let provisioned_mode = std::env::var(flow::SPOOL_RUNTIME_ENV).ok().as_deref()
        == Some("provisioned")
        && config.library
        && !record.packages.is_empty()
        && !record.toolchain.provision.is_empty();
    // The one `ccid capabilities` ask for this decision, shared by the offline-mode check in
    // `spool_runtime` and the toolchain gate below (asked only when the record names a provision).
    let capabilities = std::cell::Cell::new(
        provisioned_mode.then(|| flow::ccid_capabilities(std::env::var_os("PATH").as_deref())),
    );
    let runtime = flow::spool_runtime(
        &source,
        &format!("{}/{repository}.git", options.forge.trim_end_matches('/')),
        std::env::var(flow::SPOOL_RUNTIME_ENV).ok().as_deref(),
        std::env::var(flow::RUNTIME_PROVISIONED_ENV).ok().as_deref(),
        || {
            capabilities
                .take()
                .flatten()
                .or_else(|| flow::ccid_capabilities(std::env::var_os("PATH").as_deref()))
        },
    )?;
    if provisioned_mode {
        if let flow::BuildRuntime::Provisioned { .. } = runtime {
            // The same capabilities answer that passed the offline-mode check must also name the
            // toolchain provision; when it was not asked for the decision (the record changed nothing),
            // ask now.
            let capabilities = capabilities
                .take()
                .flatten()
                .or_else(|| flow::ccid_capabilities(std::env::var_os("PATH").as_deref()));
            flow::require_toolchain_capability(
                &record.toolchain.provision,
                capabilities.as_deref(),
            )?;
        }
    }
    // toolchain must be the record's, before anything is built.
    if config.library && !record.packages.is_empty() {
        let declared: Vec<(String, String, String)> = config
            .packages
            .iter()
            .map(|p| {
                (
                    p.registry.clone(),
                    p.name.clone(),
                    package_file(&p.file, &record.version),
                )
            })
            .collect();
        let named: Vec<(String, String, String)> = record
            .packages
            .iter()
            .map(|p| (p.registry.clone(), p.name.clone(), p.file.clone()))
            .collect();
        if declared != named {
            return Err(refused(format!(
                "the release record of {} names the packages {:?}, the table declares {:?}: the spool refuses a record the table does not declare",
                record.tag, named, declared
            )));
        }
        let mut assets = record.assets.clone();
        assets.sort();
        let mut wanted: Vec<String> = declared.iter().map(|(_, _, file)| file.clone()).collect();
        wanted.sort();
        if assets != wanted {
            return Err(refused(format!(
                "the release record of {} holds the assets {:?}, the table's package files are {:?}",
                record.tag, record.assets, wanted
            )));
        }
        check_toolchain(&record.toolchain, &source, config.build.command(), &runtime)?;
    }

    // The program's own build, on exactly this commit, in a scratch directory, with the allowlisted environment and no credential.
    let built = scratch.path().join("build");
    if !flow::build_files_with(&source, Some(&config.name), &built, runtime)? {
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
    // The packages are staged in declaration order, which for a library is the publish order.
    let ordered: Vec<&crate::decl::PackageDecl> = if config.library {
        let order = |registry: &str, name: &str, file: &str| {
            record
                .packages
                .iter()
                .position(|p| p.registry == registry && p.name == name && p.file == file)
                .unwrap_or(usize::MAX)
        };
        let mut list: Vec<&crate::decl::PackageDecl> = config
            .packages
            .iter()
            .filter(|p| asked.contains(p.registry.as_str()))
            .collect();
        list.sort_by_key(|p| {
            order(
                &p.registry,
                &p.name,
                &package_file(&p.file, &record.version),
            )
        });
        list
    } else {
        config
            .packages
            .iter()
            .filter(|p| asked.contains(p.registry.as_str()))
            .collect()
    };
    for package in ordered {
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

    // What was staged is exactly what the publish unit will require of the spool ([`super::spool::declared_files`]): a table
    // whose names it would refuse is refused here, before a spool is written that no unit could publish.
    let asked_list: Vec<String> = asked.iter().map(|c| (*c).to_owned()).collect();
    let mut declared = super::spool::declared_files(&config, &asked_list, &record.version)?;
    let mut staged_set: Vec<super::spool::Declared> = packages
        .iter()
        .map(|p| super::spool::Declared {
            registry: p.registry.clone(),
            name: p.name.clone(),
            file: p.file.clone(),
        })
        .collect();
    declared.sort();
    staged_set.sort();
    if declared != staged_set {
        return Err(failed(
            "the files the build staged are not the files the release table declares: the build unit and the publish unit disagree",
        ));
    }
    // A library's rebuilt bytes must be the gated release's bytes, file for file, or the spool refuses them.
    if config.library && !record.packages.is_empty() {
        for package in &packages {
            if let Some(expected) = record.packages.iter().find(|p| {
                p.registry == package.registry
                    && p.name == package.name
                    && (p.file == package.file
                        || (package.registry == "aur" && p.file == package.file))
            }) {
                if package.sha256 != expected.sha256 {
                    return Err(refused(format!(
                        "the rebuilt {} is {}, the gated release's record says {}: the bytes differ, so they are refused",
                        package.file, package.sha256, expected.sha256
                    )));
                }
            }
        }
    }

    // The spool: files first, the manifest last.
    let manifest = Manifest {
        schema: 1,
        repository,
        program: record.program.clone(),
        version: record.version.clone(),
        tag: record.tag.clone(),
        commit: commit.clone(),
        packages: packages.clone(),
    };
    write_spool(&options.out, &manifest, &staged)?;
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
