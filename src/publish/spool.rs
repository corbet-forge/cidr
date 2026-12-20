//! The package spool: the bytes of the package channels, written by the build unit and only read here.
//!
//! The package channels (crates.io, npm, PyPI, the AUR) never take their bytes from a forge release: every workflow run of a
//! repository holds a job token that can overwrite its releases, so a release asset is no source for something that goes to a
//! registry under a key. The bytes come from a local directory that the credential-less build unit (`cidr release build`)
//! wrote and only that unit's account (or root) can change. This module is the reader's side of that directory; it never
//! writes there and never runs anything from it.
//!
//! The directory holds `packages.json` and the files it names, for exactly one tag of one repository:
//!
//! ```json
//! { "schema": 1, "repository": "owner/name", "program": "prog", "version": "1.2.0", "tag": "v1.2.0", "commit": "<40 hex>",
//!   "packages": [ { "registry": "crates", "name": "thing", "file": "thing-1.2.0.crate", "sha256": "<64 hex>" } ] }
//! ```
//!
//! A `file` is a relative path of one to three plain components (the AUR's recipe of a package sits in `aur/<name>/`). The
//! reader refuses, with the reason named:
//!
//! * a path above the spool, the spool itself or any directory or file inside it that is a symlink;
//! * a node owned by anybody but root or the build unit's account, or writable by group or others (a sticky directory above
//!   the spool, such as `/tmp`, is accepted; the spool itself may not be writable by others at all);
//! * a file that is not regular or has more than one link;
//! * a file whose digest is not the manifest's, a manifest for another repository, tag, commit, program or version than the
//!   gated release, a registry that is not a package channel, a name or file that is not plain.
//!
//! The file that was checked is the file that is read (the inode is compared after the open), and a file is read at most to
//! its own size.
//!
//! The manifest is the build account's own file, so what it NAMES is never trusted: [`PackageSpool::matches_table`] requires
//! the set of `(registry, name, file)` it holds to equal what the release table, which the publish unit itself reads from the
//! forge at the gated commit, declares ([`declared_files`]). A rewritten name, a package the table does not declare or a
//! missing one refuses the run before any credential of a registry is read.
use crate::decl::BinaryDecl;
use crate::release::package_file;
use crate::release::record::{Package, Record};
use crate::worker::pack::sha256_hex;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The manifest of the spool.
pub const MANIFEST: &str = "packages.json";

/// The registries whose bytes come from a spool. `forge` is none of them: a forge package's bytes ride the spool
/// too (they are part of what was built, so the spool's byte check covers them) but are published nowhere.
pub const SPOOL_REGISTRIES: [&str; 6] = ["crates", "npm", "pypi", "jsr", "aur", "forge"];

fn refused(detail: impl Into<String>) -> Error {
    Error::Refused(format!("the package spool is refused: {}", detail.into()))
}

/// Where the spool is and whose account built it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpoolConfig {
    /// An absolute path without a symlink.
    pub dir: PathBuf,
    /// The numeric uid of the build unit's account; root's files are accepted as well.
    pub owner: u32,
    /// Further uids accepted as owners of the directories ABOVE the spool, for a host where root is not uid 0 (a user
    /// namespace or a container). Empty on a normal host.
    pub ancestors_also_owned_by: Vec<u32>,
}

/// The numeric uid for `spec`: a number, or an account name read from `/etc/passwd`.
pub fn resolve_owner(spec: &str) -> Result<u32> {
    if let Ok(uid) = spec.parse::<u32>() {
        return Ok(uid);
    }
    let passwd = std::fs::read_to_string("/etc/passwd").map_err(|e| {
        Error::Failed(format!(
            "cannot read /etc/passwd to find the account {spec:?}: {e}"
        ))
    })?;
    owner_from_passwd(&passwd, spec).ok_or_else(|| {
        Error::Refused(format!(
            "the build unit's account {spec:?} is not in /etc/passwd"
        ))
    })
}

fn owner_from_passwd(passwd: &str, name: &str) -> Option<u32> {
    passwd.lines().find_map(|line| {
        let mut fields = line.split(':');
        (fields.next()? == name).then(|| fields.nth(1)?.parse().ok())?
    })
}

/// The manifest as it is read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema: u32,
    pub repository: String,
    pub program: String,
    pub version: String,
    pub tag: String,
    pub commit: String,
    pub packages: Vec<Package>,
}

/// A checked spool: its manifest and every file the manifest names are read and checked once; [`PackageSpool::for_release`]
/// binds it to a gated release.
#[derive(Debug)]
pub struct PackageSpool {
    manifest: Manifest,
    /// The bytes of every file the manifest names, read and checked once, when the spool was opened.
    files: Vec<(String, Vec<u8>)>,
}

/// One component of a path in the spool: plain, never a dot name (the AUR's `.SRCINFO` is the one exception).
fn plain_component(part: &str) -> bool {
    part == ".SRCINFO"
        || (part
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._+@~-".contains(&b)))
}

/// A path of one to three plain components.
fn plain_path(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    (1..=3).contains(&parts.len()) && parts.iter().all(|part| plain_component(part))
}

/// Whether `name` is a plain name of a package on `registry`: only the characters that registry allows, none that is syntax
/// for a path, a URL or a shell, and a first character that cannot be read as an option.
pub fn registry_name_ok(registry: &str, name: &str) -> bool {
    let first = |pred: fn(u8) -> bool| name.bytes().next().is_some_and(pred);
    let all = |pred: fn(u8) -> bool| name.bytes().all(pred);
    match registry {
        "crates" => {
            name.len() <= 64
                && first(|b| b.is_ascii_alphabetic())
                && all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        }
        "pypi" => {
            name.len() <= 214
                && first(|b| b.is_ascii_alphanumeric())
                && all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        }
        "aur" => {
            name.len() <= 128
                && first(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                && all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"@._+-".contains(&b))
        }
        "jsr" => {
            // `@scope/name`, scope and package of lowercase letters, digits and single hyphens (JSR's own rule).
            name.len() <= 214
                && match name.strip_prefix('@') {
                    Some(rest) => rest.split_once('/').is_some_and(|(scope, package)| {
                        let part = |part: &str| {
                            !part.is_empty()
                                && part.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
                                && part.bytes().all(|b| {
                                    b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'
                                })
                                && !part.starts_with('-')
                                && !part.ends_with('-')
                                && !part.contains("--")
                        };
                        !package.contains('/') && part(scope) && part(package)
                    }),
                    None => false,
                }
        }
        "npm" => {
            // `name` or `@scope/name`, each part made of the characters npm allows.
            let part = |part: &str| {
                !part.is_empty()
                    && !part.starts_with(['.', '_'])
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._~-".contains(&b))
            };
            name.len() <= 214
                && match name.strip_prefix('@') {
                    Some(scoped) => scoped
                        .split_once('/')
                        .is_some_and(|(scope, rest)| part(scope) && part(rest)),
                    None => part(name),
                }
        }
        // A forge package has no registry name: only the empty name is plain for it.
        "forge" => name.is_empty(),
        _ => false,
    }
}

/// One file the release table says the spool holds.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Declared {
    pub registry: String,
    pub name: String,
    /// The path in the spool: the package file with the version put in; the AUR's `aur/<name>/PKGBUILD` and `.SRCINFO`.
    pub file: String,
}

impl std::fmt::Display for Declared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {:?} as {:?}", self.registry, self.name, self.file)
    }
}

/// What the table `config` declares the spool holds for the package `channels` of a release at `version`: exactly the files
/// `cidr release spool` writes for it (one file per package, the AUR's two files under `aur/<name>/`). The names are checked
/// against the shape their registry allows: a name that is not plain is refused here, whoever wrote it.
pub fn declared_files(
    config: &BinaryDecl,
    channels: &[String],
    version: &str,
) -> Result<Vec<Declared>> {
    let mut out = Vec::new();
    for package in &config.packages {
        if !channels.contains(&package.registry)
            || !SPOOL_REGISTRIES.contains(&package.registry.as_str())
        {
            continue;
        }
        if !registry_name_ok(&package.registry, &package.name) {
            return Err(refused(format!(
                "the release table names the {} package {:?}, which is not a plain name on that registry",
                package.registry, package.name
            )));
        }
        let declared = |file: String| Declared {
            registry: package.registry.clone(),
            name: package.name.clone(),
            file,
        };
        if package.registry == "aur" {
            out.push(declared(format!("aur/{}/PKGBUILD", package.name)));
            out.push(declared(format!("aur/{}/.SRCINFO", package.name)));
        } else {
            let file = package_file(&package.file, version);
            if !plain_path(&file) || file.contains('/') {
                return Err(refused(format!(
                    "the release table names the package file {file:?}, which is not a plain file name"
                )));
            }
            out.push(declared(file));
        }
    }
    out.sort();
    Ok(out)
}

impl PackageSpool {
    /// Check the directory, every directory above it and the manifest, once.
    pub fn open(config: &SpoolConfig) -> Result<Self> {
        sys::check_directory_chain(config)?;
        let bytes = sys::read_file(&config.dir, Path::new(MANIFEST), config.owner)?;
        let manifest: Manifest = serde_json::from_slice(&bytes)
            .map_err(|e| refused(format!("{MANIFEST} is not a package manifest: {e}")))?;
        if manifest.schema != 1 {
            return Err(refused(format!(
                "{MANIFEST} has schema {}, this cidr reads 1",
                manifest.schema
            )));
        }
        let digest = |value: &str| {
            value.len() == 64
                && value
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        };
        for package in &manifest.packages {
            if !SPOOL_REGISTRIES.contains(&package.registry.as_str()) {
                return Err(refused(format!(
                    "{MANIFEST} names the registry {:?}, which is not a package channel ({})",
                    package.registry,
                    SPOOL_REGISTRIES.join(", ")
                )));
            }
            if !plain_path(&package.file) {
                return Err(refused(format!(
                    "{MANIFEST} names the file {:?}, which is not a plain relative path",
                    package.file
                )));
            }
            if !registry_name_ok(&package.registry, &package.name) || !digest(&package.sha256) {
                return Err(refused(format!(
                    "{MANIFEST} names the package {:?} of {} with a name or digest that is not valid",
                    package.name, package.file
                )));
            }
        }
        let mut seen: Vec<(&str, &str)> = Vec::new();
        for package in &manifest.packages {
            let key = (package.registry.as_str(), package.file.as_str());
            if seen.contains(&key) {
                return Err(refused(format!(
                    "{MANIFEST} names {} of {} twice",
                    package.file, package.registry
                )));
            }
            seen.push(key);
        }
        // Every file is read now, once: a refusal is a gate that stops the run before any credential is read.
        let mut files = Vec::new();
        for package in &manifest.packages {
            let bytes = sys::read_file(&config.dir, Path::new(&package.file), config.owner)?;
            let got = sha256_hex(&bytes);
            if got != package.sha256 {
                return Err(refused(format!(
                    "{} is {got}, {MANIFEST} says {}: it was changed after the manifest was written",
                    package.file, package.sha256
                )));
            }
            files.push((package.file.clone(), bytes));
        }
        Ok(PackageSpool { manifest, files })
    }

    /// The spool for the gated release `record` at `commit`: the same repository, program, version, tag and commit.
    pub fn for_release(&self, record: &Record, commit: &str) -> Result<&Self> {
        let m = &self.manifest;
        for (what, found, wanted) in [
            (
                "repository",
                m.repository.as_str(),
                record.repository.as_str(),
            ),
            ("program", &m.program, &record.program),
            ("version", &m.version, &record.version),
            ("tag", &m.tag, &record.tag),
            ("commit", &m.commit, commit),
        ] {
            if found != wanted {
                return Err(refused(format!(
                    "it was built for the {what} {found:?}, the release being published has {wanted:?}"
                )));
            }
        }
        Ok(self)
    }

    /// A library's package files are the bytes its release holds: each file the manifest names for a package registry is an
    /// asset of the record with the same SHA-256. The record's assets were built by the release run and gated with it; a
    /// spool rebuilt from the tag with other bytes (another toolchain, a build that is not reproducible) is refused here,
    /// whichever way the build unit got the source.
    pub fn same_bytes_as_record(&self, record: &Record) -> Result<&Self> {
        for package in &self.manifest.packages {
            if !["crates", "npm", "pypi", "jsr", "forge"].contains(&package.registry.as_str()) {
                continue;
            }
            let Some(asset) = record.assets.iter().find(|a| a.name == package.file) else {
                return Err(refused(format!(
                    "{} is not an asset of the release {}",
                    package.file, record.tag
                )));
            };
            if asset.sha256 != package.sha256 {
                return Err(refused(format!(
                    "{} was rebuilt with other bytes than the release {} holds (sha256 {} in the spool, {} in the release)",
                    package.file, record.tag, package.sha256, asset.sha256
                )));
            }
        }
        Ok(self)
    }

    /// The manifest names exactly the packages the release table declares (`declared`, from [`declared_files`], made by the
    /// publish unit from the table it read itself): the same registry, name and file, nothing more and nothing less. The
    /// manifest is the build account's own file; this is what keeps the names that go to a registry under a key the table's.
    pub fn matches_table(&self, declared: &[Declared]) -> Result<&Self> {
        let mut held: Vec<Declared> = self
            .manifest
            .packages
            .iter()
            .map(|p| Declared {
                registry: p.registry.clone(),
                name: p.name.clone(),
                file: p.file.clone(),
            })
            .collect();
        held.sort();
        let mut wanted = declared.to_vec();
        wanted.sort();
        let list = |items: Vec<&Declared>| {
            items
                .iter()
                .map(|d| d.to_string())
                .collect::<Vec<_>>()
                .join("; ")
        };
        let extra: Vec<&Declared> = held.iter().filter(|d| !wanted.contains(d)).collect();
        let missing: Vec<&Declared> = wanted.iter().filter(|d| !held.contains(d)).collect();
        if extra.is_empty() && missing.is_empty() {
            return Ok(self);
        }
        let mut parts = Vec::new();
        if !extra.is_empty() {
            parts.push(format!(
                "it holds what the release table does not declare: {}",
                list(extra)
            ));
        }
        if !missing.is_empty() {
            parts.push(format!(
                "it lacks what the release table declares: {}",
                list(missing)
            ));
        }
        Err(refused(format!(
            "{MANIFEST} does not match the release table at the gated commit: {}",
            parts.join("; ")
        )))
    }

    /// The packages of one registry, in the manifest's order.
    pub fn packages(&self, registry: &str) -> Vec<&Package> {
        self.manifest
            .packages
            .iter()
            .filter(|p| p.registry == registry)
            .collect()
    }

    /// The bytes of one package of the manifest (read and checked against its digest when the spool was opened).
    pub fn bytes(&self, package: &Package) -> Result<Vec<u8>> {
        if !self.manifest.packages.iter().any(|p| p == package) {
            return Err(refused(format!(
                "{} is not a package of {MANIFEST}",
                package.file
            )));
        }
        self.files
            .iter()
            .find(|(file, _)| *file == package.file)
            .map(|(_, bytes)| bytes.clone())
            .ok_or_else(|| refused(format!("{} was not read", package.file)))
    }
}

#[cfg(unix)]
pub(crate) mod sys {
    use super::{refused, SpoolConfig};
    use crate::Result;
    use std::fs;
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    fn owned_ok(meta: &fs::Metadata, owner: u32) -> bool {
        meta.uid() == 0 || meta.uid() == owner
    }

    /// The spool directory and each directory above it: real directories, owned by root or the build account, not writable by
    /// group or others (a sticky directory above the spool is the one exception).
    pub fn check_directory_chain(config: &SpoolConfig) -> Result<()> {
        let dir = &config.dir;
        if !dir.is_absolute() {
            return Err(refused(format!(
                "the path {} is not absolute",
                dir.display()
            )));
        }
        let mut first = true;
        for ancestor in dir.ancestors() {
            if ancestor.as_os_str().is_empty() {
                continue;
            }
            let meta = fs::symlink_metadata(ancestor)
                .map_err(|e| refused(format!("cannot read {}: {e}", ancestor.display())))?;
            if meta.file_type().is_symlink() {
                return Err(refused(format!(
                    "{} is a symlink; give the spool's real path",
                    ancestor.display()
                )));
            }
            if !meta.is_dir() {
                return Err(refused(format!(
                    "{} is not a directory",
                    ancestor.display()
                )));
            }
            let trusted_above = !first && config.ancestors_also_owned_by.contains(&meta.uid());
            if !owned_ok(&meta, config.owner) && !trusted_above {
                return Err(refused(format!(
                    "{} is owned by uid {}, not by root or the build unit's account (uid {})",
                    ancestor.display(),
                    meta.uid(),
                    config.owner
                )));
            }
            let sticky = meta.mode() & 0o1000 != 0;
            if meta.mode() & 0o022 != 0 && (first || !sticky) {
                return Err(refused(format!(
                    "{} is writable by group or others (mode {:o})",
                    ancestor.display(),
                    meta.mode() & 0o7777
                )));
            }
            first = false;
        }
        Ok(())
    }

    fn check_directory_inside(path: &Path, owner: u32) -> Result<()> {
        let meta = fs::symlink_metadata(path)
            .map_err(|e| refused(format!("cannot read {}: {e}", path.display())))?;
        if meta.file_type().is_symlink() {
            return Err(refused(format!("{} is a symlink", path.display())));
        }
        if !meta.is_dir() {
            return Err(refused(format!("{} is not a directory", path.display())));
        }
        if !owned_ok(&meta, owner) {
            return Err(refused(format!(
                "{} is owned by uid {}, not by root or the build unit's account (uid {owner})",
                path.display(),
                meta.uid()
            )));
        }
        if meta.mode() & 0o022 != 0 {
            return Err(refused(format!(
                "{} is writable by group or others (mode {:o})",
                path.display(),
                meta.mode() & 0o7777
            )));
        }
        Ok(())
    }

    fn check_file(path: &Path, meta: &fs::Metadata, owner: u32) -> Result<()> {
        if meta.file_type().is_symlink() {
            return Err(refused(format!("{} is a symlink", path.display())));
        }
        if !meta.is_file() {
            return Err(refused(format!("{} is not a regular file", path.display())));
        }
        if !owned_ok(meta, owner) {
            return Err(refused(format!(
                "{} is owned by uid {}, not by root or the build unit's account (uid {owner})",
                path.display(),
                meta.uid()
            )));
        }
        if meta.mode() & 0o022 != 0 {
            return Err(refused(format!(
                "{} is writable by group or others (mode {:o})",
                path.display(),
                meta.mode() & 0o7777
            )));
        }
        if meta.nlink() != 1 {
            return Err(refused(format!(
                "{} has {} links; a spool file has one",
                path.display(),
                meta.nlink()
            )));
        }
        Ok(())
    }

    /// The bytes of `relative` under `dir`: every directory on the way and the file are checked, and the file that was checked
    /// is the file that is read.
    pub fn read_file(dir: &Path, relative: &Path, owner: u32) -> Result<Vec<u8>> {
        let mut path = dir.to_path_buf();
        let parts: Vec<_> = relative.components().collect();
        for (index, part) in parts.iter().enumerate() {
            path.push(part);
            if index + 1 < parts.len() {
                check_directory_inside(&path, owner)?;
            }
        }
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| refused(format!("cannot read {}: {e}", path.display())))?;
        check_file(&path, &meta, owner)?;
        let mut opened = fs::File::open(&path)
            .map_err(|e| refused(format!("cannot open {}: {e}", path.display())))?;
        let again = opened
            .metadata()
            .map_err(|e| refused(format!("cannot read {}: {e}", path.display())))?;
        if (again.dev(), again.ino()) != (meta.dev(), meta.ino()) {
            return Err(refused(format!(
                "{} changed while it was opened",
                path.display()
            )));
        }
        check_file(&path, &again, owner)?;
        let size = again.len();
        let mut bytes = Vec::new();
        (&mut opened)
            .take(size + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| refused(format!("cannot read {}: {e}", path.display())))?;
        if bytes.len() as u64 != size {
            return Err(refused(format!(
                "{} changed size while it was read",
                path.display()
            )));
        }
        Ok(bytes)
    }
}

#[cfg(not(unix))]
pub(crate) mod sys {
    use super::{refused, SpoolConfig};
    use crate::Result;
    use std::path::Path;

    pub fn check_directory_chain(_: &SpoolConfig) -> Result<()> {
        Err(refused(
            "the ownership of its files can be judged on a unix host only",
        ))
    }

    pub fn read_file(_: &Path, _: &Path, _: u32) -> Result<Vec<u8>> {
        Err(refused(
            "the ownership of its files can be judged on a unix host only",
        ))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

    fn me() -> u32 {
        fs::metadata("/proc/self").unwrap().uid()
    }

    fn put(dir: &Path, name: &str, bytes: &[u8]) {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        for parent in path.ancestors().skip(1).take_while(|p| *p != dir) {
            fs::set_permissions(parent, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(&path, bytes).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    }

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    fn manifest(files: &[(&str, &str, &[u8])]) -> String {
        manifest_named(files)
    }

    fn manifest_named(files: &[(&str, &str, &[u8])]) -> String {
        let packages: Vec<String> = files
            .iter()
            .map(|(registry, file, bytes)| {
                let name = if *registry == "forge" { "" } else { "thing" };
                format!(
                    r#"{{"registry":"{registry}","name":"{name}","file":"{file}","sha256":"{}"}}"#,
                    sha256_hex(bytes)
                )
            })
            .collect();
        format!(
            r#"{{"schema":1,"repository":"o/r","program":"prog","version":"1.2.0","tag":"v1.2.0","commit":"{COMMIT}","packages":[{}]}}"#,
            packages.join(",")
        )
    }

    /// A spool in a private, tight directory owned by the test's own uid.
    fn built(files: &[(&str, &str, &[u8])]) -> (tempfile::TempDir, SpoolConfig) {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let dir = root.path().join("spool");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        for (_, file, bytes) in files {
            put(&dir, file, bytes);
        }
        put(&dir, MANIFEST, manifest(files).as_bytes());
        // On a host where root is not uid 0 (this build may run in a user namespace) the directories above the test's own
        // are root's under another number: the setting that exists for exactly that.
        let dir = dir.canonicalize().unwrap();
        let above = dir
            .ancestors()
            .skip(1)
            .filter(|a| !a.as_os_str().is_empty())
            .map(|a| fs::metadata(a).unwrap().uid())
            .collect();
        let config = SpoolConfig {
            dir,
            owner: me(),
            ancestors_also_owned_by: above,
        };
        (root, config)
    }

    fn record() -> Record {
        Record {
            schema: 1,
            program: "prog".into(),
            product: None,
            repository: "o/r".into(),
            version: "1.2.0".into(),
            class: "minor".into(),
            commit: COMMIT.into(),
            tag: "v1.2.0".into(),
            release_url: "https://forge.example/o/r/releases/tag/v1.2.0".into(),
            assets: Vec::new(),
            packages: Vec::new(),
            toolchain: Default::default(),
        }
    }

    #[test]
    fn a_spool_the_build_account_owns_gives_its_files_checked_against_the_manifest() {
        let (_root, config) = built(&[
            ("crates", "thing-1.2.0.crate", b"crate bytes"),
            ("aur", "aur/thing/PKGBUILD", b"pkgbuild"),
            ("aur", "aur/thing/.SRCINFO", b"srcinfo"),
        ]);
        let spool = PackageSpool::open(&config).unwrap();
        let spool = spool.for_release(&record(), COMMIT).unwrap();
        let crates = spool.packages("crates");
        assert_eq!(crates.len(), 1);
        assert_eq!(spool.bytes(crates[0]).unwrap(), b"crate bytes");
        let aur = spool.packages("aur");
        assert_eq!(aur.len(), 2);
        assert_eq!(spool.bytes(aur[1]).unwrap(), b"srcinfo");
        assert!(spool.packages("npm").is_empty());
    }

    #[test]
    fn a_library_spool_must_hold_the_bytes_of_the_release() {
        let (_root, config) = built(&[
            ("crates", "thing-1.2.0.crate", b"crate bytes"),
            ("aur", "aur/thing/PKGBUILD", b"pkgbuild"),
        ]);
        let spool = PackageSpool::open(&config).unwrap();
        let asset = |sha256: String| crate::release::record::Asset {
            name: "thing-1.2.0.crate".into(),
            platform: None,
            size: 11,
            sha256,
            url: "https://forge.example/o/r/releases/download/v1.2.0/thing-1.2.0.crate".into(),
        };
        let mut r = record();
        r.assets = vec![asset(sha256_hex(b"crate bytes"))];
        spool.same_bytes_as_record(&r).unwrap();
        r.assets = vec![asset(sha256_hex(b"other bytes"))];
        let error = spool.same_bytes_as_record(&r).unwrap_err().to_string();
        assert!(error.contains("rebuilt with other bytes"), "{error}");
        r.assets = Vec::new();
        let error = spool.same_bytes_as_record(&r).unwrap_err().to_string();
        assert!(
            error.contains("is not an asset of the release v1.2.0"),
            "{error}"
        );
    }

    #[test]
    fn a_forge_packages_bytes_are_checked_against_the_record_too() {
        // A forge-only file is part of what was built: the spool holds it (with no registry name) and its bytes
        // must be the release's, like every other package's.
        let (_root, config) = built(&[("forge", "thing-1.2.0-py3-none-any.whl", b"wheel bytes")]);
        let spool = PackageSpool::open(&config).unwrap();
        assert_eq!(spool.packages("forge").len(), 1);
        assert_eq!(spool.packages("forge")[0].name, "");
        let asset = |sha256: String| crate::release::record::Asset {
            name: "thing-1.2.0-py3-none-any.whl".into(),
            platform: None,
            size: 11,
            sha256,
            url: "https://forge.example/o/r/releases/download/v1.2.0/thing-1.2.0-py3-none-any.whl"
                .into(),
        };
        let mut r = record();
        r.assets = vec![asset(sha256_hex(b"wheel bytes"))];
        spool.same_bytes_as_record(&r).unwrap();
        r.assets = vec![asset(sha256_hex(b"other bytes"))];
        let error = spool.same_bytes_as_record(&r).unwrap_err().to_string();
        assert!(error.contains("rebuilt with other bytes"), "{error}");
    }

    #[test]
    fn a_spool_built_for_another_release_is_refused_by_the_field_that_differs() {
        let (_root, config) = built(&[("crates", "thing-1.2.0.crate", b"x")]);
        let spool = PackageSpool::open(&config).unwrap();
        for (change, what) in [
            (
                Box::new(|r: &mut Record| r.tag = "v1.2.1".into()) as Box<dyn Fn(&mut Record)>,
                "tag",
            ),
            (Box::new(|r| r.version = "1.2.1".into()), "version"),
            (Box::new(|r| r.program = "other".into()), "program"),
            (Box::new(|r| r.repository = "o/other".into()), "repository"),
        ] {
            let mut r = record();
            change(&mut r);
            let error = spool.for_release(&r, COMMIT).unwrap_err().to_string();
            assert!(error.contains(&format!("the {what}")), "{what}: {error}");
        }
        let error = spool
            .for_release(&record(), &"f".repeat(40))
            .unwrap_err()
            .to_string();
        assert!(error.contains("the commit"), "{error}");
    }

    #[test]
    fn a_file_changed_after_the_manifest_was_written_is_refused_when_the_spool_is_opened() {
        let (_root, config) = built(&[("crates", "thing-1.2.0.crate", b"original")]);
        put(&config.dir, "thing-1.2.0.crate", b"replaced");
        let error = PackageSpool::open(&config).unwrap_err().to_string();
        assert!(error.contains("changed after the manifest"), "{error}");
        // A package the manifest does not list is no package of the spool.
        let (_root, config) = built(&[("crates", "thing-1.2.0.crate", b"original")]);
        let spool = PackageSpool::open(&config).unwrap();
        let mut stranger = spool.packages("crates")[0].clone();
        stranger.name = "other".into();
        assert!(spool
            .bytes(&stranger)
            .unwrap_err()
            .to_string()
            .contains("is not a package of"));
    }

    fn refusal(config: &SpoolConfig) -> String {
        PackageSpool::open(config).unwrap_err().to_string()
    }

    #[test]
    fn symlinks_foreign_owners_loose_modes_and_extra_links_are_refused_anywhere() {
        // A symlinked file.
        let (_root, config) = built(&[("crates", "thing-1.2.0.crate", b"x")]);
        let target = config.dir.join("elsewhere");
        fs::write(&target, b"x").unwrap();
        fs::remove_file(config.dir.join("thing-1.2.0.crate")).unwrap();
        symlink(&target, config.dir.join("thing-1.2.0.crate")).unwrap();
        assert!(refusal(&config).contains("is a symlink"));

        // A file anybody in the group can write.
        let (_root, config) = built(&[("crates", "thing-1.2.0.crate", b"x")]);
        fs::set_permissions(
            config.dir.join("thing-1.2.0.crate"),
            fs::Permissions::from_mode(0o664),
        )
        .unwrap();
        assert!(refusal(&config).contains("writable by group or others"));

        // A second link to the file.
        let (_root, config) = built(&[("crates", "thing-1.2.0.crate", b"x")]);
        fs::hard_link(
            config.dir.join("thing-1.2.0.crate"),
            config.dir.join("twin"),
        )
        .unwrap();
        assert!(refusal(&config).contains("2 links"));

        // A directory inside the spool that others may write, and one that is a symlink.
        let (_root, config) = built(&[("aur", "aur/thing/PKGBUILD", b"x")]);
        fs::set_permissions(
            config.dir.join("aur/thing"),
            fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        assert!(refusal(&config).contains("writable by group or others"));
        fs::set_permissions(
            config.dir.join("aur/thing"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        fs::rename(config.dir.join("aur/thing"), config.dir.join("aur/real")).unwrap();
        symlink(config.dir.join("aur/real"), config.dir.join("aur/thing")).unwrap();
        assert!(refusal(&config).contains("is a symlink"));

        // A spool that others can write, one owned by neither root nor the build account, and one that is a symlink.
        let (_root, mut config) = built(&[("crates", "thing-1.2.0.crate", b"x")]);
        fs::set_permissions(&config.dir, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(refusal(&config).contains("writable by group or others"));
        fs::set_permissions(&config.dir, fs::Permissions::from_mode(0o755)).unwrap();
        if me() != 0 {
            let mine = config.owner;
            config.owner = me().wrapping_add(1);
            assert!(refusal(&config).contains("not by root or the build unit's account"));
            config.owner = mine;
        }
        let link = config.dir.with_file_name("link");
        symlink(&config.dir, &link).unwrap();
        let through = SpoolConfig {
            dir: link,
            ..config.clone()
        };
        assert!(refusal(&through).contains("is a symlink"));
    }

    #[test]
    fn a_manifest_that_names_what_is_no_package_channel_or_no_plain_path_is_refused() {
        for (registry, file, message) in [
            ("deb", "x.deb", "not a package channel"),
            ("crates", "../x.crate", "not a plain relative path"),
            ("crates", "/etc/passwd", "not a plain relative path"),
            ("crates", ".hidden", "not a plain relative path"),
            ("crates", "a/b/c/d", "not a plain relative path"),
            ("crates", "a b", "not a plain relative path"),
        ] {
            let (_root, config) = built(&[]);
            put(
                &config.dir,
                MANIFEST,
                manifest(&[(registry, file, b"x")]).as_bytes(),
            );
            let error = PackageSpool::open(&config).unwrap_err().to_string();
            assert!(error.contains(message), "{file}: {error}");
        }
        let (_root, config) = built(&[]);
        put(&config.dir, MANIFEST, b"{\"schema\":2}");
        assert!(PackageSpool::open(&config).is_err());
        put(&config.dir, MANIFEST, b"not json");
        assert!(PackageSpool::open(&config).is_err());
        let (_root, config) = built(&[("crates", "a.crate", b"x"), ("crates", "a.crate", b"x")]);
        assert!(PackageSpool::open(&config)
            .unwrap_err()
            .to_string()
            .contains("twice"));
    }

    #[test]
    fn a_registry_name_is_plain_or_it_is_refused() {
        for (registry, name, ok) in [
            ("crates", "thing", true),
            ("crates", "my_thing-2", true),
            ("crates", "a/b", false),
            ("crates", "../thing", false),
            ("crates", "-flag", false),
            ("crates", "", false),
            ("npm", "thing", true),
            ("jsr", "@team/thing", true),
            ("jsr", "thing", false),
            ("jsr", "@Team/thing", false),
            ("jsr", "@team/thing-gt", true),
            ("jsr", "@team/-thing", false),
            ("deb", "thing", false),
            ("npm", "@scope/thing", true),
            ("npm", "@scope/../x", false),
            ("npm", "@scope", false),
            ("npm", "a/b", false),
            ("npm", ".hidden", false),
            ("pypi", "thing.core-2", true),
            ("pypi", "-r", false),
            ("pypi", "a b", false),
            ("aur", "thing-git", true),
            ("aur", "a/../b", false),
            ("aur", "-x", false),
            ("aur", ".x", false),
            ("aur", "Upper", false),
            ("deb", "thing", false),
            ("forge", "", true),
            ("forge", "thing", false),
        ] {
            assert_eq!(registry_name_ok(registry, name), ok, "{registry} {name:?}");
        }
    }

    fn table(packages: &str, channels: &str) -> BinaryDecl {
        let text = format!(
            "schema = 1\n[[program]]\nname = \"prog\"\nkind = \"binary\"\nversion = \"Cargo.toml\"\nplatforms = [\"linux-x86_64\"]\nartifacts = {{ linux-x86_64 = \"prog-v{{version}}-linux\" }}\nbuild = [\"true\"]\nchannels = [{channels}]\npackages = [{packages}]\n"
        );
        crate::decl::parse(&text).unwrap().programs[0]
            .binary
            .clone()
            .unwrap()
    }

    #[test]
    fn the_table_declares_the_files_the_build_unit_writes() {
        let config = table(
            "{ registry = \"crates\", name = \"thing\", file = \"thing-{version}.crate\" }, { registry = \"aur\", name = \"thing-bin\", file = \"PKGBUILD\", srcinfo = \"SRCINFO\" }, { registry = \"npm\", name = \"@s/thing\", file = \"s-thing-{version}.tgz\" }",
            "\"crates\", \"aur\", \"npm\"",
        );
        let all: Vec<String> = ["crates", "aur"].map(str::to_owned).to_vec();
        let list = declared_files(&config, &all, "1.2.0").unwrap();
        let shown: Vec<String> = list.iter().map(|d| d.to_string()).collect();
        // Sorted; the npm package is not among the channels given, so the spool does not hold it.
        assert_eq!(
            shown,
            [
                r#"aur "thing-bin" as "aur/thing-bin/.SRCINFO""#,
                r#"aur "thing-bin" as "aur/thing-bin/PKGBUILD""#,
                r#"crates "thing" as "thing-1.2.0.crate""#,
            ]
        );
    }

    #[test]
    fn a_table_name_that_is_not_plain_for_its_registry_is_refused_here_too() {
        let config = table(
            "{ registry = \"aur\", name = \"a/../b\", file = \"PKGBUILD\", srcinfo = \"SRCINFO\" }",
            "\"aur\"",
        );
        let error = declared_files(&config, &["aur".to_owned()], "1.2.0")
            .unwrap_err()
            .to_string();
        assert!(error.contains("not a plain name"), "{error}");
    }

    #[test]
    fn a_manifest_equal_to_the_table_passes_and_any_difference_names_itself() {
        let (_root, config) = built(&[("crates", "thing-1.2.0.crate", b"x")]);
        let spool = PackageSpool::open(&config).unwrap();
        let declared = |name: &str, file: &str| Declared {
            registry: "crates".into(),
            name: name.into(),
            file: file.into(),
        };
        spool
            .matches_table(&[declared("thing", "thing-1.2.0.crate")])
            .unwrap();
        for (wanted, text) in [
            (vec![declared("other", "thing-1.2.0.crate")], "\"other\""),
            (
                vec![declared("thing", "thing-1.2.1.crate")],
                "thing-1.2.1.crate",
            ),
            (vec![], "does not declare"),
            (
                vec![
                    declared("thing", "thing-1.2.0.crate"),
                    declared("more", "more-1.2.0.crate"),
                ],
                "more-1.2.0.crate",
            ),
        ] {
            let error = spool.matches_table(&wanted).unwrap_err().to_string();
            assert!(error.contains(text), "{text}: {error}");
        }
    }

    #[test]
    fn an_account_name_is_found_in_a_passwd_file() {
        let passwd = "root:x:0:0::/root:/bin/sh\nrelease-build:x:991:991::/var/empty:/bin/false\n";
        assert_eq!(owner_from_passwd(passwd, "release-build"), Some(991));
        assert_eq!(owner_from_passwd(passwd, "nobody"), None);
        assert_eq!(resolve_owner("1234").unwrap(), 1234);
    }
}
