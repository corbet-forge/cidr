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
    // Bidirectional and zero-width format characters make text read other than it is.
    let hidden = |c: char| matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{feff}');
    let plain = !value.trim().is_empty()
        && value.trim() == value
        && !value.chars().any(|c| c.is_control() || hidden(c))
        && !value.contains(['"', '\\', '#']);
    if !plain {
        return Err(refused(format!(
            "program {program}: {section}.{key} is empty or holds a quote, a backslash, a hash, a control or a hidden format character"
        )));
    }
    if key == "homepage" && !value.starts_with("https://") {
        return Err(refused(format!(
            "program {program}: {section}.homepage must be an https:// address"
        )));
    }
    Ok(())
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
                homebrew::formula_own(record, decl, &config.name, Some(config))?,
            ))
        }
        Manager::Scoop => {
            let decl = config
                .scoop
                .as_ref()
                .ok_or_else(|| refused(format!("program {} declares no [scoop]", config.name)))?;
            Ok((
                scoop::path(decl, &config.name),
                scoop::manifest_own(record, decl, &config.name, Some(config))?,
            ))
        }
    }
}

/// The record of the public release `tag`, read back and checked against the release's own `SHA256SUMS`.
pub fn read_record(forge: &Forge, tag: &str) -> Result<Record> {
    read_release(forge, tag).map(|(record, _)| record)
}

/// The record of the public release `tag` and the bytes of the `SHA256SUMS` it was checked against: the sums are what the
/// commit status `release-sums/<tag>` binds ([`crate::release::binding`]).
pub fn read_release(forge: &Forge, tag: &str) -> Result<(Record, Vec<u8>)> {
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
    let record_bytes = get(RECORD)?;
    let record = Record::parse(&record_bytes)?;
    let sums_bytes = get(SUMS)?;
    let sums = String::from_utf8(sums_bytes.clone())
        .map_err(|_| refused(format!("{SUMS} of {tag} is not text")))?;
    let own = sums
        .lines()
        .filter_map(|line| line.split_once("  "))
        .find(|(_, name)| *name == RECORD)
        .ok_or_else(|| refused(format!("{SUMS} of {tag} does not cover {RECORD}")))?
        .0
        .to_owned();
    let held = crate::worker::pack::sha256_hex(&record_bytes);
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
    // Every address the record gives is on this forge, under this repository.
    let prefix = format!(
        "{}/{}/{}/releases/",
        forge.base(),
        forge.repo.owner,
        forge.repo.name
    );
    if !record.release_url.starts_with(&prefix)
        || record
            .assets
            .iter()
            .any(|asset| !asset.url.starts_with(&prefix))
    {
        return Err(refused(format!(
            "{RECORD} of {tag} names an address that is not on this forge and repository"
        )));
    }
    if record.tag != tag {
        return Err(refused(format!(
            "{RECORD} of {tag} says it is {}",
            record.tag
        )));
    }
    Ok((record, sums_bytes))
}

/// Whether `existing` is a file this generator wrote for `repository`.
pub fn generated_for(manager: Manager, existing: &[u8], repository: &str) -> bool {
    let Ok(text) = std::str::from_utf8(existing) else {
        return false;
    };
    match manager {
        Manager::Homebrew => text
            .lines()
            .next()
            .and_then(|line| line.strip_prefix(homebrew::HEADER_START))
            .is_some_and(|rest| {
                rest == format!("{repository}; no product is compiled and nobody edits this file.")
            }),
        Manager::Scoop => serde_json::from_str::<serde_json::Value>(text)
            .ok()
            .and_then(|value| {
                value
                    .get("##")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .is_some_and(|note| note == format!("{}{repository}", scoop::GENERATED)),
    }
}

/// The platforms a program declares for `manager` that the release has no asset for.
pub fn missing_platforms(manager: Manager, config: &BinaryDecl, record: &Record) -> Vec<String> {
    config
        .declared_platforms()
        .into_iter()
        .filter(|platform| {
            let os = super::os_of(platform);
            match manager {
                Manager::Homebrew => os == "linux" || os == "macos",
                Manager::Scoop => os == "windows",
            }
        })
        .filter(|platform| record.asset_for(platform).is_none())
        .collect()
}

/// `cidr release tap homebrew|scoop --tap OWNER/NAME`: generate the program's formula or manifest from the record of its
/// public release and write it into the package-manager repository on the same forge (one commit, or none when the file is
/// already exactly this).
///
/// * The credential is `CIDR_TAP_TOKEN`, else the job token; the commit's author and committer are
///   `CIDR_TAP_AUTHOR_NAME` and `CIDR_TAP_AUTHOR_EMAIL` when both are set (else the credential's own identity).
/// * A release that lacks an asset for a platform the program declares for that manager (a patch release holds Linux only)
///   is SKIPPED, exit 0: the file would lose the other platforms' blocks. The tap is updated by releases that hold all.
/// * A file that exists and is not one this generator wrote for this repository is never replaced, unless `adopt` says the
///   owner of the package-manager repository takes it over once.
#[allow(clippy::too_many_arguments)]
pub fn tap(
    repo: &Path,
    program: Option<&str>,
    manager: &str,
    tap: &str,
    branch: Option<&str>,
    path: Option<&str>,
    adopt: bool,
    forge: &Forge,
) -> Result<ExitCode> {
    let manager = Manager::parse(manager)?;
    let (config, _security): (BinaryDecl, SecurityDecl) = flow::select_program(repo, program)?;
    let job = flow::Job::load(repo, program, None)?;
    let tap = RepoId::parse(tap)
        .map_err(|_| refused(format!("{tap:?} is not a repository (owner/name)")))?;
    // The program declares the file before anything is read.
    let declared = match manager {
        Manager::Homebrew => config.homebrew.is_some(),
        Manager::Scoop => config.scoop.is_some(),
    };
    if !declared {
        return Err(refused(format!(
            "program {} declares no [{}]",
            config.name,
            if manager == Manager::Homebrew {
                "homebrew"
            } else {
                "scoop"
            }
        )));
    }
    let record = read_record(forge, &job.public_tag())?;
    if record.commit != job.sha || record.program != config.name {
        return Err(refused(format!(
            "the record of {} is for {} at {}, not for {} at {}",
            record.tag, record.program, record.commit, config.name, job.sha
        )));
    }
    if record.version != job.plan.version.to_string() {
        return Err(refused(format!(
            "the record of {} says version {}, the version file says {}",
            record.tag, record.version, job.plan.version
        )));
    }
    let own = format!("{}/{}", forge.repo.owner, forge.repo.name);
    if record.repository != own {
        return Err(refused(format!(
            "the record of {} is for {}, not for {own}",
            record.tag, record.repository
        )));
    }
    let missing = missing_platforms(manager, &config, &record);
    if !missing.is_empty() {
        println!(
            "skipped: release {} lacks the assets of {}, which {} declares: the file would lose them; the tap is updated by a release that holds every platform",
            record.tag,
            missing.join(", "),
            config.name
        );
        return Ok(ExitCode::SUCCESS);
    }
    let (default_path, text) = generate(manager, &config, &record)?;
    let path = path.map(str::to_owned).unwrap_or(default_path);
    if !path
        .split('/')
        .all(|part| plain_asset_name(part) && !part.eq_ignore_ascii_case(".git"))
    {
        return Err(refused(format!(
            "{path:?} is not a path in the package-manager repository"
        )));
    }
    let var = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let token = var("CIDR_TAP_TOKEN")
        .or_else(|| {
            [
                "CIDR_FORGE_TOKEN",
                "CCID_FORGE_TOKEN",
                "FORGEJO_TOKEN",
                "GITHUB_TOKEN",
            ]
            .into_iter()
            .find_map(var)
        })
        .ok_or_else(|| refused("the tap token (CIDR_TAP_TOKEN or the job token) is required"))?;
    let author = match (var("CIDR_TAP_AUTHOR_NAME"), var("CIDR_TAP_AUTHOR_EMAIL")) {
        (Some(name), Some(email)) => Some((name, email)),
        (None, None) => None,
        _ => {
            return Err(refused(
                "CIDR_TAP_AUTHOR_NAME and CIDR_TAP_AUTHOR_EMAIL go together",
            ))
        }
    };
    let api = forge.api_as(&token)?;
    // Never replace a file this generator did not write for this repository.
    let rev = match branch {
        Some(branch) => Some(branch.to_owned()),
        None => api
            .repository(&tap)?
            .map(|view| view.default_branch)
            .filter(|name| !name.is_empty()),
    };
    if let Some(rev) = rev {
        if let Some(held) = api.file(&tap, &path, &rev)? {
            if !generated_for(manager, &held, &record.repository) && !adopt {
                return Err(refused(format!(
                    "{}/{}: {path} exists and is not a file cidr generated for {}: it is not replaced (the owner of the package-manager repository adopts it once with --adopt)",
                    tap.owner, tap.name, record.repository
                )));
            }
        }
    }
    let outcome = api.write_file(
        &tap,
        &NewFile {
            path: path.clone(),
            content: text.into_bytes(),
            message: format!("Update {} to {}", config.name, record.version),
            branch: branch.map(str::to_owned),
            author,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_with_hidden_characters_or_a_plain_http_home_page_is_refused() {
        assert!(check_text("p", "homebrew", "description", "A tool").is_ok());
        for bad in [
            "a\u{202e}b",
            "a\u{200b}b",
            "a\u{2066}b",
            "a\u{feff}b",
            " a",
            "a ",
            "",
            "a\nb",
            "a\"b",
            "a#b",
        ] {
            assert!(
                check_text("p", "homebrew", "description", bad).is_err(),
                "{bad:?}"
            );
        }
        assert!(check_text("p", "homebrew", "homepage", "https://x.example").is_ok());
        for bad in ["http://x.example", "javascript:alert(1)", "x.example"] {
            assert!(
                check_text("p", "homebrew", "homepage", bad).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_package_manager_never_waits_for_a_freebsd_file() {
        let config: BinaryDecl = crate::decl::parse(
            "schema = 1\n[[program]]\nname = \"cv\"\nkind = \"binary\"\nversion = \"Cargo.toml\"\nplatforms = [\"linux-x86_64\", \"freebsd-aarch64\"]\nbuild = [\"true\"]\nartifacts = { linux-x86_64 = \"cv-{version}-l\", freebsd-aarch64 = \"cv-{version}-f\" }\n",
        )
        .unwrap()
        .programs[0]
        .binary
        .clone()
        .unwrap();
        let record = Record {
            schema: 1,
            program: "cv".into(),
            product: None,
            repository: "team/cv".into(),
            version: "0.2.0".into(),
            class: "minor".into(),
            commit: "0123456789abcdef0123456789abcdef01234567".into(),
            tag: "v0.2.0".into(),
            release_url: "https://forge.example/team/cv/releases/tag/v0.2.0".into(),
            assets: Vec::new(),
            packages: Vec::new(),
            toolchain: Default::default(),
        };
        assert_eq!(
            missing_platforms(Manager::Homebrew, &config, &record),
            ["linux-x86_64"]
        );
        assert!(missing_platforms(Manager::Scoop, &config, &record).is_empty());
    }

    #[test]
    fn only_a_file_generated_for_this_repository_counts_as_generated() {
        let formula = format!(
            "{}\nclass X < Formula\nend\n",
            homebrew::header("team/tool")
        );
        assert!(generated_for(
            Manager::Homebrew,
            formula.as_bytes(),
            "team/tool"
        ));
        assert!(!generated_for(
            Manager::Homebrew,
            formula.as_bytes(),
            "team/other"
        ));
        assert!(!generated_for(
            Manager::Homebrew,
            b"class Ckg < Formula\nend\n",
            "team/tool"
        ));
        assert!(!generated_for(
            Manager::Homebrew,
            &[0xff, 0xfe],
            "team/tool"
        ));
        // The same name in a longer repository name is not this repository.
        let longer = format!("{}\n", homebrew::header("team/tool-extra"));
        assert!(!generated_for(
            Manager::Homebrew,
            longer.as_bytes(),
            "team/tool"
        ));
        let manifest = br###"{"##": "Generated by cidr from team/tool", "version": "1"}"###;
        assert!(generated_for(Manager::Scoop, manifest, "team/tool"));
        assert!(!generated_for(Manager::Scoop, manifest, "team/other"));
        assert!(!generated_for(
            Manager::Scoop,
            br#"{"version": "1"}"#,
            "team/tool"
        ));
        assert!(!generated_for(Manager::Scoop, b"not json", "team/tool"));
    }
}
