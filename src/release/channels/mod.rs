//! The channels a release is fed to after promotion, each from the release record and nothing else.
//!
//! The generators here are pure functions: the record plus the few fields a program declares give the bytes of a
//! package-manager file ([`homebrew::formula`], [`scoop::manifest`]) and nothing is built, downloaded or read from the
//! network. [`tap`] is the step that checks the record against the release's sums and writes the generated file into the
//! package-manager repository, one commit, never by hand.
pub mod homebrew;
pub mod scoop;

use super::forge::Forge;
use super::record::Record;
use super::{flow, plain_asset_name, RECORD, SUMS};
use crate::decl::{BinaryDecl, SecurityDecl};
use crate::{Error, Result};
use cidf::{FileWrite, NewFile, RepoId};
use std::path::Path;
use std::process::ExitCode;

fn refused(message: impl Into<String>) -> Error {
    Error::Refused(message.into())
}

/// A description, a home page or a licence goes into a generated file between double quotes: one line, nothing that
/// needs escaping in Ruby or JSON.
pub fn check_text(program: &str, section: &str, key: &str, value: &str) -> Result<()> {
    let plain = !value.trim().is_empty()
        && value.trim() == value
        && !value.chars().any(char::is_control)
        && !value.contains(['"', '\\', '#']);
    if plain {
        Ok(())
    } else {
        Err(refused(format!(
            "program {program}: {section}.{key} is empty or holds a quote, a backslash, a hash or a control character"
        )))
    }
}

/// The package manager a file is generated for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Manager {
    Homebrew,
    Scoop,
}

impl Manager {
    pub fn parse(name: &str) -> Result<Manager> {
        match name {
            "homebrew" => Ok(Manager::Homebrew),
            "scoop" => Ok(Manager::Scoop),
            other => Err(refused(format!(
                "{other:?} is not a package manager (homebrew or scoop)"
            ))),
        }
    }
}

/// The path and the bytes of the file `manager` keeps for the program of `record`.
pub fn generate(
    manager: Manager,
    config: &BinaryDecl,
    record: &Record,
) -> Result<(String, String)> {
    match manager {
        Manager::Homebrew => {
            let decl = config.homebrew.as_ref().ok_or_else(|| {
                refused(format!("program {} declares no [homebrew]", config.name))
            })?;
            Ok((
                homebrew::path(decl, &config.name),
                homebrew::formula(record, decl, &config.name)?,
            ))
        }
        Manager::Scoop => {
            let decl = config
                .scoop
                .as_ref()
                .ok_or_else(|| refused(format!("program {} declares no [scoop]", config.name)))?;
            Ok((
                scoop::path(decl, &config.name),
                scoop::manifest(record, decl, &config.name)?,
            ))
        }
    }
}

/// The record of the public release `tag`, read back and checked against the release's own `SHA256SUMS`.
pub fn read_record(forge: &Forge, tag: &str) -> Result<Record> {
    let release = forge
        .release(tag)?
        .ok_or_else(|| refused(format!("release {tag} is not there")))?;
    if release.draft {
        return Err(refused(format!(
            "release {tag} is a draft: only a public release feeds a channel"
        )));
    }
    let get = |name: &str| -> Result<Vec<u8>> {
        let file = release
            .file(name)
            .ok_or_else(|| refused(format!("release {tag} holds no {name}")))?;
        forge.download(file)
    };
    let record = Record::parse(&get(RECORD)?)?;
    let sums = String::from_utf8(get(SUMS)?)
        .map_err(|_| refused(format!("{SUMS} of {tag} is not text")))?;
    let own = sums
        .lines()
        .filter_map(|line| line.split_once("  "))
        .find(|(_, name)| *name == RECORD)
        .ok_or_else(|| refused(format!("{SUMS} of {tag} does not cover {RECORD}")))?
        .0
        .to_owned();
    let held = crate::worker::pack::sha256_hex(&get(RECORD)?);
    if own != held {
        return Err(refused(format!(
            "{RECORD} of {tag} is not the file {SUMS} covers"
        )));
    }
    record.check_against_sums(&sums)?;
    for asset in &record.assets {
        let file = release.file(&asset.name).ok_or_else(|| {
            refused(format!(
                "release {tag} holds no {}, which {RECORD} names",
                asset.name
            ))
        })?;
        if file.size != asset.size {
            return Err(refused(format!(
                "{} of {tag} has another size than {RECORD} says",
                asset.name
            )));
        }
    }
    if record.tag != tag {
        return Err(refused(format!(
            "{RECORD} of {tag} says it is {}",
            record.tag
        )));
    }
    Ok(record)
}

/// `cidr release tap homebrew|scoop --tap OWNER/NAME`: generate the program's formula or manifest from the record of its
/// public release and write it into the package-manager repository on the same forge (one commit, or none when the file is
/// already exactly this). The credential is `CIDR_TAP_TOKEN`, else the job token.
pub fn tap(
    repo: &Path,
    program: Option<&str>,
    manager: &str,
    tap: &str,
    branch: Option<&str>,
    path: Option<&str>,
    forge: &Forge,
) -> Result<ExitCode> {
    let manager = Manager::parse(manager)?;
    let (config, _security): (BinaryDecl, SecurityDecl) = flow::select_program(repo, program)?;
    let job = flow::Job::load(repo, program, None)?;
    let tap = RepoId::parse(tap)
        .map_err(|_| refused(format!("{tap:?} is not a repository (owner/name)")))?;
    let record = read_record(forge, &job.public_tag())?;
    if record.commit != job.sha || record.program != config.name {
        return Err(refused(format!(
            "the record of {} is for {} at {}, not for {} at {}",
            record.tag, record.program, record.commit, config.name, job.sha
        )));
    }
    let (default_path, text) = generate(manager, &config, &record)?;
    let path = path.map(str::to_owned).unwrap_or(default_path);
    if !path
        .split('/')
        .all(|part| plain_asset_name(part) || part.is_empty())
    {
        return Err(refused(format!(
            "{path:?} is not a path in the package-manager repository"
        )));
    }
    let token = std::env::var("CIDR_TAP_TOKEN")
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            [
                "CIDR_FORGE_TOKEN",
                "CCID_FORGE_TOKEN",
                "FORGEJO_TOKEN",
                "GITHUB_TOKEN",
            ]
            .into_iter()
            .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
        })
        .ok_or_else(|| refused("the tap token (CIDR_TAP_TOKEN or the job token) is required"))?;
    let api = forge.api_as(&token)?;
    let outcome = api.write_file(
        &tap,
        &NewFile {
            path: path.clone(),
            content: text.into_bytes(),
            message: format!("Update {} to {}", config.name, record.version),
            branch: branch.map(str::to_owned),
            author: None,
        },
    )?;
    println!(
        "{}/{}: {path}: {}",
        tap.owner,
        tap.name,
        match outcome {
            FileWrite::Created => "created",
            FileWrite::Updated => "updated",
            FileWrite::Unchanged => "unchanged",
        }
    );
    Ok(ExitCode::SUCCESS)
}
