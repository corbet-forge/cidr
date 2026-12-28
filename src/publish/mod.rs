//! `cidr release publish`: what the host unit runs after a release is public.
//!
//! The pipeline builds, tests, packages and makes the release with its assets and `release-record.json` using the job token
//! only. Its last step starts a host unit, and the unit runs this. It holds the publication credentials as files of its
//! credentials directory and runs no repository code: the release table is read as data from the forge at the tagged commit,
//! and every file that goes to a registry goes byte for byte: the package channels (crates, npm, PyPI, JSR, the AUR) from the
//! build unit's spool ([`spool`]), the binary channels (Homebrew, Scoop, Debian) from the release's assets bound by the
//! commit status `release-sums/<tag>`.
//!
//! 1. [`gates`]: the tag's signature, the commit on `main`, its CI, the release record against `SHA256SUMS` and every asset's
//!    digest: before any publication credential is read.
//!    A list of commit statuses that may be cut short is never judged. When the plan holds a channel whose bytes are the
//!    release's own assets ([`BINARY_CHANNELS`]), the commit status `release-sums/<tag>` must also agree with the
//!    `SHA256SUMS` fetched ([`crate::release::binding::check`]); when it holds a package channel ([`spool::SPOOL_REGISTRIES`]),
//!    the spool is opened and every file in it read and checked once.
//! 2. The plan: what the table asks for ([`crate::decl::BinaryDecl::channels`]) and what the [`permit`] allows; a disagreement
//!    refuses the run by name.
//! 3. Every destination ([`dest`]) concurrently, each under the rules of [`engine`]: identity instead of "exists", pacing per
//!    registry and credential ([`ledger`]), a journal per destination ([`journal`]), never a rebuild.
//! 4. A commit status `release-publish` and the exit code.
pub mod build;
pub mod chain;
pub mod dest;
pub mod engine;
pub mod fetch;
pub mod gates;
pub mod journal;
pub mod ledger;
pub mod permit;
pub mod secret;
pub mod source;
pub mod spool;

use crate::decl::{self, BinaryDecl};
use crate::release::binding;
use crate::release::channels::{generate, missing_platforms, Manager};
use crate::release::forge::Forge;
use crate::release::record::Record;
use crate::{Error, Result};
use cidf::http::Http;
use cidf::{RepoId, StatusState};
use dest::{aur, crates, deb, generic, image, jsr, npm, pypi, tap, Endpoints};
use engine::{Context, Destination, Env, Outcome};
use journal::{Brain, ForgeJournal, Sink};
use secret::{Credentials, FORGE_WRITE};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// The channels whose bytes are the release's own assets (a Homebrew formula and a Scoop manifest name their digests, the
/// Debian registry takes the file, the generic package registry takes every asset and `SHA256SUMS`, the container registry
/// takes the image's files): they require the commit status `release-sums/<tag>` to agree with the `SHA256SUMS`
/// fetched ([`crate::release::binding::check`]). The package channels (crates, npm, PyPI, the AUR) take their bytes from
/// the build unit's spool instead.
pub const BINARY_CHANNELS: [&str; 5] = ["homebrew", "scoop", "deb", "generic", "image"];

/// The Unix second now.
pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Everything one run needs besides the credentials and the transport.
#[derive(Debug, Clone)]
pub struct Options {
    /// The forge's web address (https).
    pub forge: String,
    pub repo: RepoId,
    pub tag: String,
    /// The commit the unit was started for, when it was.
    pub commit: Option<String>,
    pub signer: String,
    pub signature: gates::Signature,
    pub branch: String,
    pub permit: PathBuf,
    /// The unit's state directory: the pacing ledger and the journal on the host.
    pub state: PathBuf,
    /// The build unit's spool, where the package channels (crates, npm, PyPI, JSR, the AUR) take their bytes and a library's
    /// forge-only files theirs; none when the table asks for neither.
    pub from: Option<spool::SpoolConfig>,
    pub endpoints: Endpoints,
    /// The AUR's host keys as a `known_hosts` file the unit was given: a push over ssh is checked against it and nothing else.
    pub aur_known_hosts: Option<PathBuf>,
    pub dry_run: bool,
    pub ci_wait: Duration,
    pub ci_poll: Duration,
    pub ci_workflow: String,
    pub pace: Duration,
    pub visible_tries: u32,
    pub visible_delay: Duration,
    pub retry_after: u64,
    /// The owner's journal repository and the file in it (one line per upload), when there is one.
    pub brain: Option<(RepoId, String)>,
    /// The commit identity of the journal repository's file.
    pub identity: Option<(String, String)>,
    /// A name for this run, unique per start.
    pub run: String,
}

/// What a run did, destination by destination.
#[derive(Debug)]
pub struct Report {
    pub commit: String,
    pub outcomes: Vec<(String, Outcome)>,
}

/// The exit codes of the unit.
pub const EXIT_DONE: u8 = 0;
/// A refusal, a stop or a failure: a person looks.
pub const EXIT_REFUSED: u8 = 1;
/// A destination asked to be tried later (a rate limit, a registry that has not served the upload yet): start the unit again
/// after its `not_before`; nothing is uploaded a second time.
pub const EXIT_DEFERRED: u8 = 75;

impl Report {
    pub fn exit_code(&self) -> u8 {
        let mut code = EXIT_DONE;
        for (_, outcome) in &self.outcomes {
            match outcome {
                Outcome::Stopped(_) | Outcome::Failed(_) => return EXIT_REFUSED,
                Outcome::Deferred { .. } => code = EXIT_DEFERRED,
                _ => {}
            }
        }
        code
    }

    pub fn lines(&self) -> Vec<String> {
        self.outcomes
            .iter()
            .map(|(id, outcome)| {
                let detail = match outcome {
                    Outcome::Complete { observed: true, .. } => {
                        "already there, same bytes".to_owned()
                    }
                    Outcome::Complete { .. } => "published".to_owned(),
                    Outcome::Deferred { not_before, reason } => {
                        format!("{reason} (not before {not_before})")
                    }
                    Outcome::Stopped(m)
                    | Outcome::Failed(m)
                    | Outcome::Planned(m)
                    | Outcome::Unsupported(m)
                    | Outcome::Skipped(m) => m.clone(),
                };
                format!("{id}\t{}\t{detail}", outcome.label())
            })
            .collect()
    }
}

fn refused(message: impl Into<String>) -> Error {
    Error::Refused(message.into())
}

/// An address the unit sends a credential or fetches a verdict from: https, or plain http to this machine alone (the tests'
/// fakes), or one of the `also` schemes (the AUR's ssh). A mistyped `http://` must never carry a token in clear.
pub fn require_https(what: &str, address: &str, also: &[&str]) -> Result<()> {
    if also.iter().any(|scheme| address.starts_with(scheme)) {
        return Ok(());
    }
    let refuse = || {
        refused(format!(
            "{what} {address:?} is not an https address (plain http is accepted for this machine only)"
        ))
    };
    if let Some(rest) = address.strip_prefix("https://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        return if authority.is_empty() || authority.contains(['@', ' ']) {
            Err(refuse())
        } else {
            Ok(())
        };
    }
    let Some(rest) = address.strip_prefix("http://") else {
        return Err(refuse());
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = match authority.strip_prefix('[') {
        Some(inner) => inner.split(']').next().unwrap_or(""),
        None => authority.rsplit_once(':').map_or(authority, |(h, _)| h),
    };
    let loopback = host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    if loopback && !authority.contains('@') {
        Ok(())
    } else {
        Err(refuse())
    }
}

impl Options {
    /// The addresses of the run, before any credential is read.
    pub fn check_addresses(&self) -> Result<()> {
        require_https("--forge", &self.forge, &[])?;
        let e = &self.endpoints;
        for (name, address) in [
            ("--endpoint crates-index", &e.crates_index),
            ("--endpoint crates-api", &e.crates_api),
            ("--endpoint npm", &e.npm),
            ("--endpoint jsr", &e.jsr),
            ("--endpoint jsr-registry", &e.jsr_registry),
            ("--endpoint pypi", &e.pypi),
            ("--endpoint pypi-upload", &e.pypi_upload),
            ("--endpoint aur-rpc", &e.aur_rpc),
            ("--endpoint aur-read", &e.aur_read),
        ] {
            require_https(name, address, &[])?;
        }
        require_https("--endpoint aur-push", &e.aur_push, &["ssh://"])
    }
}

/// A planned channel: a destination to publish, or the outcome it has already.
enum Planned<'a> {
    Destination(Box<dyn Destination + 'a>),
    Done(String, Outcome),
}

fn packages<'r>(record: &'r Record, registry: &str) -> Vec<&'r crate::release::record::Package> {
    record
        .packages
        .iter()
        .filter(|p| p.registry == registry)
        .collect()
}

/// The destinations of one channel, made from the verified record and the verified asset bytes.
#[allow(clippy::too_many_arguments)]
fn plan_channel<'a>(
    channel: &str,
    forge: &'a Forge,
    options: &Options,
    http: &Arc<dyn Http>,
    record: &Record,
    config: &BinaryDecl,
    entry: &permit::Entry,
    work: &std::path::Path,
    spool: Option<&spool::PackageSpool>,
    sums: &[u8],
    forge_token: &str,
) -> Vec<Planned<'a>> {
    let fail = |text: String| vec![Planned::Done(channel.to_owned(), Outcome::Failed(text))];
    let endpoints = options.endpoints.clone();
    let fetch = |file: &str| gates::fetch_verified(forge, &record.tag, record, file);
    match channel {
        "crates" | "npm" | "pypi" | "jsr" | "deb" => {
            // The package channels take their bytes from the build unit's spool and from nothing else; the Debian registry
            // takes the release's own file (a binary channel: the binding above vouches for the sums it was checked against).
            let package_channel = channel != "deb";
            let list: Vec<&crate::release::record::Package> = if package_channel {
                let Some(spool) = spool else {
                    return fail(format!("the {channel} channel has no package spool"));
                };
                spool.packages(channel)
            } else {
                packages(record, "deb")
            };
            if list.is_empty() {
                return fail(if package_channel {
                    format!("the table asks for {channel} and the package spool holds no {channel} package")
                } else {
                    "the table asks for deb and the release record names no deb package".to_owned()
                });
            }
            if channel == "deb" {
                // The deb channel installs exactly one file per platform it publishes: a platform declared with
                // several own entries cannot be picked (upstream bundles are never installed by it either).
                for platform in config.declared_platforms() {
                    // Debian packages are linux platforms (amd64, arm64, ...): those are the ones deb publishes.
                    if !platform.starts_with("linux-") {
                        continue;
                    }
                    let own = config.own_artifact_names(&platform, &record.version);
                    if own.len() > 1 {
                        let deb_files: Vec<&str> = list
                            .iter()
                            .map(|p| p.file.as_str())
                            .filter(|f| own.iter().any(|n| n == f))
                            .collect();
                        if !deb_files.is_empty() {
                            return fail(format!(
                                "program {}: the deb channel installs exactly one file per platform, but {platform} declares {} own entries: deb cannot pick one",
                                config.name,
                                own.len()
                            ));
                        }
                    }
                }
            }
            let mut out = Vec::new();
            for package in list {
                let bytes = match (package_channel, spool) {
                    (true, Some(spool)) => spool.bytes(package),
                    _ => fetch(&package.file),
                };
                let bytes = match bytes {
                    Ok(bytes) => bytes,
                    Err(error) => return fail(format!("{}: {error}", package.file)),
                };
                let destination: Box<dyn Destination + 'a> = match channel {
                    "crates" => Box::new(crates::Crates {
                        http: http.clone(),
                        endpoints: endpoints.clone(),
                        name: package.name.clone(),
                        version: record.version.clone(),
                        bytes,
                    }),
                    "npm" => Box::new(npm::Npm {
                        http: http.clone(),
                        endpoints: endpoints.clone(),
                        name: package.name.clone(),
                        version: record.version.clone(),
                        bytes,
                    }),
                    "jsr" => Box::new(jsr::Jsr {
                        http: http.clone(),
                        endpoints: endpoints.clone(),
                        name: package.name.clone(),
                        version: record.version.clone(),
                        bytes,
                    }),
                    "pypi" => Box::new(pypi::Pypi {
                        http: http.clone(),
                        endpoints: endpoints.clone(),
                        name: package.name.clone(),
                        version: record.version.clone(),
                        file: package.file.clone(),
                        bytes,
                    }),
                    _ => {
                        let Some(spec) = &entry.deb else {
                            return fail("the permit names no [deb] distribution and component".into());
                        };
                        let (name, version, architecture) = match deb::parse_file_name(&package.file) {
                            Ok(parts) => parts,
                            Err(error) => return fail(error.to_string()),
                        };
                        Box::new(deb::Deb {
                            http: http.clone(),
                            forge: options.forge.clone(),
                            owner: options.repo.owner.clone(),
                            distribution: spec.distribution.clone(),
                            component: spec.component.clone(),
                            name,
                            version,
                            architecture,
                            file: package.file.clone(),
                            bytes,
                        })
                    }
                };
                out.push(Planned::Destination(destination));
            }
            out
        }
        "generic" => {
            // Every asset of the release, then SHA256SUMS. Each file is its own destination: one that fails does not hold back
            // the others, so a reader checks each file it takes against the sums.
            let mut files: Vec<(&str, Result<Vec<u8>>)> = record
                .assets
                .iter()
                .map(|asset| (asset.name.as_str(), fetch(&asset.name)))
                .collect();
            files.push((crate::release::SUMS, Ok(sums.to_vec())));
            let mut out = Vec::new();
            for (file, bytes) in files {
                let made = bytes.and_then(|bytes| {
                    generic::Generic::new(
                        http.clone(),
                        &options.forge,
                        &options.repo.owner,
                        &config.name,
                        &record.version,
                        file,
                        bytes,
                    )
                });
                match made {
                    Ok(destination) => out.push(Planned::Destination(Box::new(destination))),
                    Err(error) => return fail(format!("{file}: {error}")),
                }
            }
            out
        }
        "image" => {
            let Some(declared) = &config.image else {
                return fail(format!("program {} is not an image program", config.name));
            };
            let made = (|| {
                image::Image::new(
                    http.clone(),
                    &options.forge,
                    &options.repo.owner,
                    forge_token,
                    &crate::image::Base::parse(&declared.base)?,
                    &config.name,
                    &record.version,
                    [
                        fetch(crate::image::CONFIG)?,
                        fetch(crate::image::LAYER)?,
                        fetch(crate::image::MANIFEST)?,
                    ],
                )
            })();
            match made {
                Ok(destination) => vec![Planned::Destination(Box::new(destination))],
                Err(error) => fail(error.to_string()),
            }
        }
        "aur" => {
            match &options.aur_known_hosts {
                Some(path) => {
                    if let Err(error) = aur::check_known_hosts(path) {
                        return fail(error.to_string());
                    }
                }
                None if aur::pushes_over_ssh(&endpoints.aur_push) => {
                    return fail("the unit names no known_hosts file for the AUR (--aur-known-hosts): the push over ssh would trust any host".into());
                }
                None => {}
            }
            let Some(spool) = spool else {
                return fail("the aur channel has no package spool".into());
            };
            let list = spool.packages("aur");
            let names: Vec<&str> = {
                let mut names: Vec<&str> = list.iter().map(|p| p.name.as_str()).collect();
                names.sort_unstable();
                names.dedup();
                names
            };
            if names.is_empty() {
                return fail("the table asks for aur and the package spool holds no aur package".into());
            }
            let Some(spec) = &entry.aur else {
                return fail("the permit names no [aur] author and sources".into());
            };
            let mut out = Vec::new();
            for name in names {
                // The recipe is `PKGBUILD` and `.SRCINFO` of the package: the last component of the manifest's path.
                let get = |file: &str| -> Result<Vec<u8>> {
                    let package = list
                        .iter()
                        .find(|p| p.name == name && p.file.rsplit('/').next() == Some(file))
                        .ok_or_else(|| {
                            refused(format!(
                                "the package spool holds no {file} for the AUR package {name}"
                            ))
                        })?;
                    spool.bytes(package)
                };
                let (pkgbuild, srcinfo) = match (get("PKGBUILD"), get(".SRCINFO")) {
                    (Ok(a), Ok(b)) => (a, b),
                    (Err(e), _) | (_, Err(e)) => return fail(e.to_string()),
                };
                let text = String::from_utf8_lossy(&srcinfo);
                let field = |key: &str| {
                    text.lines()
                        .find_map(|line| line.strip_prefix(&format!("\t{key} = ")))
                        .map(str::to_owned)
                        .unwrap_or_default()
                };
                let version = format!("{}-{}", field("pkgver"), field("pkgrel"));
                if field("pkgver") != record.version {
                    return fail(format!(
                        "the AUR recipe of {name} is pkgver {}, the release is {}",
                        field("pkgver"),
                        record.version
                    ));
                }
                let tag_exists = matches!(forge.tag_commit(&format!("v{}", field("pkgver"))), Ok(Some(_)));
                if let Err(error) = aur::check_recipe(
                    name,
                    &version,
                    &srcinfo,
                    spec.sources.get(name).map(String::as_str),
                    tag_exists,
                ) {
                    return fail(error.to_string());
                }
                out.push(Planned::Destination(Box::new(aur::Aur {
                    http: http.clone(),
                    endpoints: endpoints.clone(),
                    name: name.to_owned(),
                    version,
                    pkgbuild,
                    srcinfo,
                    work: work.join(format!("aur-{name}")),
                    author: (spec.author_name.clone(), spec.author_email.clone()),
                    release: format!("{} of {}", record.tag, options.repo),
                    known_hosts: options.aur_known_hosts.clone(),
                })));
            }
            out
        }
        "homebrew" | "scoop" => {
            let manager = if channel == "homebrew" { Manager::Homebrew } else { Manager::Scoop };
            let Some(spec) = (if channel == "homebrew" { &entry.homebrew } else { &entry.scoop }) else {
                return fail(format!("the permit names no [{channel}] tap"));
            };
            let missing = missing_platforms(manager, config, record);
            if !missing.is_empty() {
                return vec![Planned::Done(
                    format!("{channel}:{}", config.name),
                    Outcome::Skipped(format!(
                        "release {} lacks the assets of {}, which {} declares: the file would lose them",
                        record.tag,
                        missing.join(", "),
                        config.name
                    )),
                )];
            }
            let (path, text) = match generate(manager, config, record) {
                Ok(parts) => parts,
                Err(error) => return fail(error.to_string()),
            };
            let author = match (&spec.author_name, &spec.author_email) {
                (Some(n), Some(e)) => Some((n.clone(), e.clone())),
                _ => None,
            };
            vec![Planned::Destination(Box::new(tap::Tap {
                forge,
                manager,
                tap: RepoId::parse(&spec.tap).expect("the permit was checked"),
                branch: spec.branch.clone(),
                path,
                text,
                repository: record.repository.clone(),
                program: config.name.clone(),
                version: record.version.clone(),
                author,
                adopt: spec.adopt,
            }))]
        }
        other => vec![Planned::Done(
            format!("{other}:{}", config.name),
            Outcome::Unsupported(format!(
                "the {other} channel has no publisher in this cidr yet (a repair item): nothing is published to it"
            )),
        )],
    }
}

/// Run one publication.
pub fn run(options: &Options, creds: &Credentials, http: Arc<dyn Http>) -> Result<Report> {
    // Before any credential is read: no address that would carry a token in clear.
    options.check_addresses()?;
    // The forge's own credential comes first: the gates, the journal and the status need it; it publishes nothing.
    let forge_token = creds.read(FORGE_WRITE)?;
    let forge = Forge::with_http(
        &options.forge,
        &format!("{}/{}", options.repo.owner, options.repo.name),
        forge_token.expose(),
        None,
        http.clone(),
        Duration::from_secs(20),
    )?;
    let permit_text = std::fs::read_to_string(&options.permit).map_err(|e| {
        Error::Failed(format!(
            "cannot read the permit {}: {e}",
            options.permit.display()
        ))
    })?;
    let permit = permit::Permit::parse(&permit_text)?;
    let repository = format!("{}/{}", options.repo.owner, options.repo.name);
    let entry = permit
        .entry(&repository)
        .ok_or_else(|| refused(format!("{repository} is not in the publication permit")))?
        .clone();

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
    let record = verified.record;

    // The release table, read as data at the tagged commit. A pin file it names is read from the same commit, so
    // the upstream name this unit resolves is the one that commit pinned (this unit holds no checkout).
    let declared = forge
        .api
        .file(&forge.repo, ".ci/release.toml", &verified.commit)?
        .ok_or_else(|| {
            refused(format!(
                "{} holds no .ci/release.toml at {}",
                repository, verified.commit
            ))
        })?;
    let api = &forge.api;
    let commit = &verified.commit;
    let release = decl::parse_with(&String::from_utf8_lossy(&declared), &|pin| match api.file(
        &forge.repo,
        pin,
        commit,
    )? {
        Some(bytes) => Ok(Some(String::from_utf8(bytes).map_err(|error| {
            refused(format!(
                "the pin file {pin:?} at {commit} is not text: {error}"
            ))
        })?)),
        None => Ok(None),
    })?;
    let config = release
        .programs
        .iter()
        .filter_map(|p| p.binary.as_ref())
        .find(|b| b.name == record.program)
        .ok_or_else(|| {
            refused(format!(
                "the release table declares no binary program {}",
                record.program
            ))
        })?
        .clone();
    // Asked again here: the repository may have become private since its release was made.
    if let Some(image) = &config.image {
        let private = forge
            .api
            .repository(&forge.repo)?
            .is_none_or(|repository| repository.private);
        crate::image::check_visibility(image, private)?;
    }
    // A library record must name exactly the table's packages, in declaration order, and hold exactly their files.
    if config.library {
        let declared: Vec<(String, String, String)> = config
            .packages
            .iter()
            .map(|p| {
                (
                    p.registry.clone(),
                    p.name.clone(),
                    crate::release::package_file(&p.file, &record.version),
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
                "the release record of {} names the packages {:?}, the table declares {:?}: a library record the table does not declare is refused",
                record.tag, named, declared
            )));
        }
        let mut assets: Vec<String> = record.assets.iter().map(|a| a.name.clone()).collect();
        assets.sort();
        let mut wanted: Vec<String> = declared.iter().map(|(_, _, file)| file.clone()).collect();
        wanted.sort();
        if assets != wanted {
            return Err(refused(format!(
                "the release record of {} holds the assets {:?}, the table's package files are {:?}",
                record.tag, assets, wanted
            )));
        }
    }
    // The version that goes to a registry is the one in the name of the tag the owner signed (the gate above), by the
    // table's own rule for a tag, and the product is the table's.
    record.bound_to_table(&config)?;
    let channels = permit::effective(&entry, &config.channels)?;
    // A forge-only package has no channel in the plan (its registry is none), but its bytes are part of what was
    // built: the spool's byte check covers them too, so a forge package alone still opens the spool.
    let has_forge = config.library
        && config
            .packages
            .iter()
            .any(|package| package.registry == "forge");
    // The package channels take their bytes from the build unit's spool and nothing else: a release asset is no source for
    // what goes to a registry under a key. The spool is checked now, before any credential of theirs is read.
    let spool = if has_forge
        || channels
            .iter()
            .any(|channel| spool::SPOOL_REGISTRIES.contains(&channel.as_str()))
    {
        let from = options.from.as_ref().ok_or_else(|| {
            refused(
                "the table asks for a package channel (crates, npm, pypi, jsr, aur) or a forge-only package: its bytes come only from the build unit's spool; give --from DIR and --build-owner ACCOUNT",
            )
        })?;
        let opened = spool::PackageSpool::open(from)?;
        opened.for_release(&record, &verified.commit)?;
        // The manifest is the build account's own file: the packages it names are the table's, read above by this unit, or the
        // run is refused here, before any credential of a registry is read.
        let mut package_channels: Vec<String> = channels
            .iter()
            .filter(|c| spool::SPOOL_REGISTRIES.contains(&c.as_str()))
            .cloned()
            .collect();
        if has_forge && !package_channels.iter().any(|c| c == "forge") {
            package_channels.push("forge".to_owned());
        }
        opened.matches_table(&spool::declared_files(
            &config,
            &package_channels,
            &record.version,
        )?)?;
        if config.library {
            opened.same_bytes_as_record(&record)?;
        }
        eprintln!(
            "cidr release publish: gate spool: {} is the build unit's, for {}",
            from.dir.display(),
            record.tag
        );
        Some(opened)
    } else {
        None
    };
    // The channels whose bytes are assets of the release, which any job of the repository can write, take them only when the
    // status of the release's own tag binds exactly the SHA256SUMS fetched: before any credential of theirs is read.
    if channels
        .iter()
        .any(|channel| BINARY_CHANNELS.contains(&channel.as_str()))
    {
        binding::check(
            forge.api.as_ref(),
            &forge.repo,
            &verified.commit,
            &record.tag,
            &verified.sums,
        )?;
        eprintln!(
            "cidr release publish: gate binding: {} agrees with the SHA256SUMS fetched",
            binding::context(&record.tag)?
        );
    }

    std::fs::create_dir_all(&options.state)?;
    let work = tempfile::Builder::new()
        .prefix("publish-")
        .tempdir_in(&options.state)?;
    // A library publishes its packages in the order `packages` lists them (dependency order comes from the table);
    // a binary keeps the channel order the permit plan gives.
    let planned_channels: Vec<String> = if config.library {
        let mut order: Vec<String> = Vec::new();
        for package in &config.packages {
            if channels.contains(&package.registry) && !order.contains(&package.registry) {
                order.push(package.registry.clone());
            }
        }
        for channel in &channels {
            if !order.contains(channel) {
                order.push(channel.clone());
            }
        }
        order
    } else {
        channels.clone()
    };
    let mut planned: Vec<Planned<'_>> = Vec::new();
    for channel in &planned_channels {
        planned.extend(plan_channel(
            channel,
            &forge,
            options,
            &http,
            &record,
            &config,
            &entry,
            work.path(),
            spool.as_ref(),
            &verified.sums,
            forge_token.expose(),
        ));
    }
    // A forge-only package is planned like any other, in declaration order, but it is published nowhere: its
    // bytes are already on the forge release (the spool checked them against the record above). It is journaled
    // as what it is and no credential is read for it.
    if config.library {
        for package in &config.packages {
            if package.registry != "forge" {
                continue;
            }
            let file = crate::release::package_file(&package.file, &record.version);
            let detail = format!(
                "{file} is attached to the forge release {} only, not published to any registry: forge only, not published",
                record.tag
            );
            let outcome = Outcome::Skipped(detail);
            planned.push(Planned::Done(format!("forge:{file}"), outcome));
        }
    }
    if config.library {
        // Within a channel, destinations follow the record's (the table's) declaration order too.
        let rank = |id: &str| -> (usize, String) {
            let name = id.split(':').nth(1).unwrap_or("");
            // A forge-only destination names its file, not a registry name (it has none).
            let pos = record
                .packages
                .iter()
                .position(|p| p.name == name || p.file == name)
                .unwrap_or(usize::MAX);
            (pos, id.to_owned())
        };
        planned.sort_by_key(|planned| match planned {
            Planned::Destination(destination) => rank(&destination.id()),
            Planned::Done(id, _) => rank(id),
        });
    }

    let journal_api = forge.api_as(forge_token.expose())?;
    let brain = options.brain.as_ref().map(|(repo, path)| Brain {
        repo: repo.clone(),
        path: path.clone(),
        author: options.identity.clone(),
    });
    let sink = ForgeJournal::new(
        journal_api,
        &options.repo.owner,
        &options.repo.name,
        &record.tag,
        Some(options.state.join("journal.jsonl")),
        brain,
    );
    let ledger = ledger::Ledger::new(&options.state.join("ledger"))?;
    let context = Context {
        repository: repository.clone(),
        tag: record.tag.clone(),
        commit: verified.commit.clone(),
    };
    let now = unix_now;
    let env = Env {
        creds,
        ledger: &ledger,
        sink: &sink as &dyn Sink,
        dry_run: options.dry_run,
        visible_tries: options.visible_tries,
        visible_delay: options.visible_delay,
        pace: options.pace,
        retry_after: options.retry_after,
        now: &now,
        run: &options.run,
        context: &context,
    };

    // A library's packages go one after another, in declaration order: a package that did not complete stops the
    // later ones of this program (the journal records each, and the later ones are left alone, unrecorded).
    if config.library {
        let order: Vec<String> = planned
            .iter()
            .map(|planned| match planned {
                Planned::Destination(destination) => destination.id(),
                Planned::Done(id, _) => id.clone(),
            })
            .collect();
        let index = |id: &str| {
            order
                .iter()
                .position(|candidate| candidate == id)
                .unwrap_or(usize::MAX)
        };
        let mut outcomes: Vec<(String, Outcome)> = Vec::new();
        for planned_item in &planned {
            match planned_item {
                Planned::Done(id, outcome) => {
                    if !options.dry_run {
                        let _ = sink.attempt(&journal::Entry {
                            repository: context.repository.clone(),
                            tag: context.tag.clone(),
                            commit: context.commit.clone(),
                            destination: id.clone(),
                            registry: id.split(':').next().unwrap_or("").to_owned(),
                            name: id.clone(),
                            version: String::new(),
                            expected: String::new(),
                            observed: None,
                            outcome: outcome.label().to_owned(),
                            detail: format!("{outcome:?}"),
                            not_before: None,
                            uploaded: false,
                            run: options.run.clone(),
                            time: unix_now(),
                        });
                    }
                    outcomes.push((id.clone(), outcome.clone()));
                }
                Planned::Destination(destination) => {
                    let outcome = engine::publish(destination.as_ref(), &env);
                    let id = destination.id();
                    outcomes.push((id, outcome));
                }
            }
            let stopped = outcomes.iter().any(|(_, outcome)| {
                matches!(
                    outcome,
                    Outcome::Stopped(_) | Outcome::Failed(_) | Outcome::Deferred { .. }
                )
            });
            if stopped {
                // The later packages of this program are not attempted at all.
                let _ = index;
                break;
            }
        }
        let report = Report {
            commit: verified.commit.clone(),
            outcomes,
        };
        if !options.dry_run {
            let (state, text) = match report.exit_code() {
                EXIT_DONE => (StatusState::Success, "release-publish: done".to_owned()),
                EXIT_DEFERRED => (
                    StatusState::Pending,
                    "release-publish: a destination asks to be tried later".to_owned(),
                ),
                _ => (
                    StatusState::Failure,
                    "release-publish: a destination stopped or failed (see the journal)".to_owned(),
                ),
            };
            let _ = forge.api.set_status(
                &forge.repo,
                &verified.commit,
                &cidf::NewStatus {
                    state,
                    context: "release-publish".to_owned(),
                    description: text,
                    target_url: None,
                },
            );
        }
        return Ok(report);
    }

    // Every destination at once: independent registries never wait for each other (the ledger orders those that share one).
    let outcomes: Vec<(String, Outcome)> = std::thread::scope(|scope| {
        let handles: Vec<_> = planned
            .iter()
            .map(|planned| match planned {
                Planned::Done(id, outcome) => {
                    let outcome = outcome.clone();
                    let id = id.clone();
                    let env = &env;
                    let sink: &dyn Sink = env.sink;
                    let dry = env.dry_run;
                    scope.spawn(move || {
                        // A channel that was not planned still leaves its record, but never in a dry run: that posts nothing.
                        if !dry {
                            let _ = sink.attempt(&journal::Entry {
                                repository: env.context.repository.clone(),
                                tag: env.context.tag.clone(),
                                commit: env.context.commit.clone(),
                                destination: id.clone(),
                                registry: id.split(':').next().unwrap_or("").to_owned(),
                                name: id.clone(),
                                version: String::new(),
                                expected: String::new(),
                                observed: None,
                                outcome: outcome.label().to_owned(),
                                detail: format!("{outcome:?}"),
                                not_before: None,
                                uploaded: false,
                                run: env.run.to_owned(),
                                time: unix_now(),
                            });
                        }
                        (id, outcome)
                    })
                }
                Planned::Destination(destination) => {
                    let env = &env;
                    scope.spawn(move || {
                        (destination.id(), engine::publish(destination.as_ref(), env))
                    })
                }
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle.join().unwrap_or_else(|_| {
                    (
                        "a destination".into(),
                        Outcome::Failed("a destination panicked".into()),
                    )
                })
            })
            .collect()
    });

    let report = Report {
        commit: verified.commit.clone(),
        outcomes,
    };
    if !options.dry_run {
        let (state, text) = match report.exit_code() {
            EXIT_DONE => (StatusState::Success, "release-publish: done".to_owned()),
            EXIT_DEFERRED => (
                StatusState::Pending,
                "release-publish: a destination asks to be tried later".to_owned(),
            ),
            _ => (
                StatusState::Failure,
                "release-publish: a destination stopped or failed (see the journal)".to_owned(),
            ),
        };
        let _ = forge.api.set_status(
            &forge.repo,
            &verified.commit,
            &cidf::NewStatus {
                state,
                context: "release-publish".to_owned(),
                description: text,
                target_url: None,
            },
        );
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::require_https;

    #[test]
    fn only_https_ssh_for_the_aur_and_http_to_this_machine_pass() {
        for ok in [
            "https://forge.example",
            "https://forge.example:8443/base",
            "http://127.0.0.1:8080",
            "http://localhost/x",
            "http://[::1]:9",
        ] {
            require_https("--forge", ok, &[]).unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
        require_https("--endpoint aur-push", "ssh://aur@aur.example", &["ssh://"]).unwrap();
        for bad in [
            "http://forge.example",
            "http://localhost.evil.example",
            "http://127.0.0.1.evil.example",
            "http://127.0.0.1@evil.example",
            "https://user@forge.example",
            "https:/forge.example",
            "forge.example",
            "ssh://aur@aur.example",
            "file:///tmp/x",
            "https://",
            "",
        ] {
            assert!(require_https("--forge", bad, &[]).is_err(), "{bad:?}");
        }
    }
}
