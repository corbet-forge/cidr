//! Reader for the using repository's `.ci/release.toml`.
//!
//! The `worker` and `binary` program kinds are understood by this version. Programs of any other kind are skipped and
//! reported; unknown keys inside a `worker` or `binary` program are refused.

use std::collections::HashSet;
use std::path::{Component, Path};

use serde::Deserialize;

use crate::{Error, Result};

/// The declaration of one `worker` program.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerDecl {
    /// Package name on the forge and release name.
    pub name: String,
    /// Program kind; always `"worker"` here.
    pub kind: String,
    /// Directory holding the wrangler configuration, relative to the repo root.
    pub dir: String,
    /// Wrangler configuration file name, relative to `dir`.
    #[serde(default = "default_config")]
    pub config: String,
    /// Optional wrangler environment.
    #[serde(default)]
    pub env: Option<String>,
    /// Optional build command run in `dir` before bundling (argv, no shell).
    #[serde(default)]
    pub build: Option<Vec<String>>,
    /// How to run the repository's own wrangler.
    #[serde(default = "default_wrangler")]
    pub wrangler: Vec<String>,
    /// Where the Worker's configuration and modules come from: wrangler (the default), or the Cloudflare Build Output v1
    /// that a framework adapter writes (`source = "build-output"`), read directly without wrangler.
    #[serde(default)]
    pub source: WorkerSource,
    /// `build-output` only: the output directory, relative to `dir` (default `.cloudflare/output/v1`).
    #[serde(default = "default_output")]
    pub output: String,
    /// `build-output` only: which Worker of the output (`workers/<output_worker>`, default `default`).
    #[serde(default = "default_output_worker")]
    pub output_worker: String,
}

/// The front end that turns a Worker program into the release's flat `wrangler.json` and modules.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub enum WorkerSource {
    /// wrangler's own config reader and `wrangler deploy --dry-run` bundler.
    #[default]
    #[serde(rename = "wrangler")]
    Wrangler,
    /// The Cloudflare Build Output v1 (`config.json`, `workers/<name>/worker.config.json`, `bundle/`, `assets/`).
    #[serde(rename = "build-output")]
    BuildOutput,
}

fn default_output() -> String {
    ".cloudflare/output/v1".to_owned()
}

fn default_output_worker() -> String {
    "default".to_owned()
}

fn default_config() -> String {
    "wrangler.toml".to_owned()
}

fn default_wrangler() -> Vec<String> {
    vec!["bunx".to_owned(), "wrangler".to_owned()]
}

/// The declaration of one `binary` program: executables for the declared platforms, released by the release flow
/// (`cidr release`). The program declares its own `build` argv; what it leaves in `$CIDR_RELEASE_DIR` is the release.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BinaryDecl {
    /// The program's name: the product name when the repository declares several binary programs.
    pub name: String,
    /// Program kind; always `"binary"` here.
    pub kind: String,
    /// The version file: `Cargo.toml`, `package.json` or `pyproject.toml` (a path inside the repository).
    pub version: String,
    /// Every platform a full release holds, `<os>-<arch>`; `linux-x86_64` is required. The alternative to `supported`.
    #[serde(default)]
    pub platforms: Vec<String>,
    /// Every platform the program supports, in the release-platforms catalog's ids (`linux-x64`, `macos-arm64`, ...);
    /// which of them a release builds follows from the version's level and the catalog's tiers.
    #[serde(default)]
    pub supported: Vec<String>,
    /// The command (argv, no shell) of the release job; it leaves the release's files in `$CIDR_RELEASE_DIR`.
    pub build: Vec<String>,
    /// The command each platform leg runs on its label, `windows` and `macos`.
    #[serde(default)]
    pub legs: std::collections::BTreeMap<String, Vec<String>>,
    /// The command promotion runs on the complete draft to derive `manifests` (and to refuse incomplete evidence).
    #[serde(default)]
    pub seal: Option<Vec<String>>,
    /// The files `seal` derives: the only assets (besides `SHA256SUMS`) promotion may replace.
    #[serde(default)]
    pub manifests: Vec<String>,
    /// Draft-only assets: globs over plain asset names, deleted by promotion before the seal and `SHA256SUMS`.
    #[serde(default)]
    pub scratch: Vec<String>,
    /// Globs over plain asset names of the receipts: evidence that carries the identity of the run that wrote it.
    #[serde(default)]
    pub receipts: Vec<String>,
    /// The top-level keys of a receipt that name its content; every other key is the run's own and is ignored when a
    /// draft is resumed.
    #[serde(default)]
    pub receipt_identity: Vec<String>,
    /// A file of the repository whose text is the body of the release (default: one generated line).
    #[serde(default)]
    pub notes: Option<String>,
    /// The assets a user installs on each platform: platform -> one file name or a list of them. An own file name
    /// holds `{version}` for the released version (`linux-x86_64 = "prog-v{version}-x86_64-unknown-linux-musl"`); a
    /// `{ upstream = "<name>" }` entry pins an upstream bundle under its own name. Every declared platform needs at
    /// least one entry; promotion refuses a release whose plan holds a platform without all of its entries, and the
    /// release record names each file with its platform.
    #[serde(deserialize_with = "de_artifacts")]
    pub artifacts: std::collections::BTreeMap<String, Vec<ArtifactEntry>>,
    /// Where the release goes besides the forge: `crates`, `npm`, `pypi`, `jsr`, `aur`, `homebrew`, `scoop`, `typst`, `deb`.
    /// `cidr release publish` publishes these (the permit decides which are allowed).
    #[serde(default)]
    pub channels: Vec<String>,
    /// The package files of the package channels (`crates`, `npm`, `pypi`, `aur`): which file the program's `build` leaves
    /// is the package of which registry. `cidr release spool` (the build unit, no credential) copies them, with a manifest,
    /// into the spool the publication unit reads; they are never taken from the forge release.
    #[serde(default)]
    pub packages: Vec<PackageDecl>,
    /// The Homebrew formula generated from the release record (`cidr release tap homebrew`).
    #[serde(default)]
    pub homebrew: Option<HomebrewDecl>,
    /// The Scoop manifest generated from the release record (`cidr release tap scoop`).
    #[serde(default)]
    pub scoop: Option<ScoopDecl>,
    /// Whether this single binary program releases as a product (`build-<name>-<commit>`, `<name>-v<version>`); with
    /// several binary programs every program is a product and `product = false` is refused. Absent keeps the old rule:
    /// a product only when several binary programs are declared.
    #[serde(default, rename = "product")]
    pub declared_product: Option<bool>,
    /// The product name of a repository that declares several binary programs, or of a single program that declares
    /// `product = true` (set by the reader, never declared).
    #[serde(skip)]
    pub product: Option<String>,
}

/// One entry of a platform's `artifacts`: an own file name (with `{version}`) or a pinned upstream bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtifactEntry {
    /// An own file name; `{version}` stands for the released version.
    Own(String),
    /// A pinned upstream bundle, under its own name (no placeholder).
    Upstream(String),
}

impl ArtifactEntry {
    /// The name template of this entry, or the pinned name itself for an upstream bundle.
    pub fn template(&self) -> &str {
        match self {
            ArtifactEntry::Own(template) | ArtifactEntry::Upstream(template) => template,
        }
    }

    /// Whether this entry is an upstream bundle.
    pub fn is_upstream(&self) -> bool {
        matches!(self, ArtifactEntry::Upstream(_))
    }
}

/// One platform's `artifacts` value: one entry, or a list of entries.
fn de_artifacts<'de, D>(
    deserializer: D,
) -> std::result::Result<std::collections::BTreeMap<String, Vec<ArtifactEntry>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    let map = std::collections::BTreeMap::<String, toml::Value>::deserialize(deserializer)?;
    let mut out = std::collections::BTreeMap::new();
    for (platform, value) in map {
        let entries = match value {
            toml::Value::Array(list) => list
                .into_iter()
                .map(ArtifactEntry::from_value)
                .collect::<std::result::Result<Vec<_>, String>>()
                .map_err(D::Error::custom)?,
            other => vec![ArtifactEntry::from_value(other).map_err(D::Error::custom)?],
        };
        out.insert(platform, entries);
    }
    Ok(out)
}

impl ArtifactEntry {
    fn from_value(value: toml::Value) -> std::result::Result<Self, String> {
        match value {
            toml::Value::String(name) => Ok(ArtifactEntry::Own(name)),
            toml::Value::Table(table) => {
                if table.len() != 1 {
                    return Err("an artifacts entry table must hold upstream alone".to_owned());
                }
                let name = table
                    .get("upstream")
                    .and_then(toml::Value::as_str)
                    .ok_or_else(|| {
                        "an artifacts entry table must hold upstream alone".to_owned()
                    })?;
                Ok(ArtifactEntry::Upstream(name.to_owned()))
            }
            _ => Err("an artifacts entry is a file name or { upstream = \"<name>\" }".to_owned()),
        }
    }
}

impl<'de> Deserialize<'de> for ArtifactEntry {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error as _;
        ArtifactEntry::from_value(toml::Value::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

/// One package a program's build leaves for a package channel.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackageDecl {
    /// `crates`, `npm`, `pypi` or `aur`.
    pub registry: String,
    /// The package's name on the registry.
    pub name: String,
    /// The file of the build's output that is the package (the `.crate`, the npm tarball, a wheel or an sdist; the AUR's
    /// `PKGBUILD`), a plain asset name; `{version}` stands for the released version.
    pub file: String,
    /// For `aur` only: the file of the build's output that is the package's `.SRCINFO`.
    #[serde(default)]
    pub srcinfo: Option<String>,
}

/// What a Homebrew formula needs besides the release record. The assets must be bare executables (one file per
/// platform): Homebrew downloads the file and installs it under `binary`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HomebrewDecl {
    pub description: String,
    pub homepage: String,
    pub license: String,
    /// The formula's name and its file `Formula/<formula>.rb` (default: the program's name).
    #[serde(default)]
    pub formula: Option<String>,
    /// The name the executable is installed under (default: the program's name).
    #[serde(default)]
    pub binary: Option<String>,
    /// The arguments the formula's test runs the executable with; its output must contain the version.
    #[serde(default = "version_flag")]
    pub test_args: Vec<String>,
}

fn version_flag() -> Vec<String> {
    vec!["--version".to_owned()]
}

/// What a Scoop manifest needs besides the release record.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScoopDecl {
    pub description: String,
    pub homepage: String,
    pub license: String,
    /// The executable's name without `.exe` (default: the program's name).
    #[serde(default)]
    pub binary: Option<String>,
}

/// The optional `[security]` table: what the release notes say about dependencies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecurityDecl {
    /// Which dependency sentence the notes carry.
    #[serde(default)]
    pub dependencies: crate::release::security::Dependencies,
    /// Whether the release notes end with the "Security and dependencies" section (default: yes).
    #[serde(default = "yes")]
    pub notes: bool,
}

impl Default for SecurityDecl {
    fn default() -> Self {
        Self {
            dependencies: Default::default(),
            notes: true,
        }
    }
}

fn yes() -> bool {
    true
}

/// Result of looking up a program in `.ci/release.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loaded {
    /// The requested worker program.
    pub worker: WorkerDecl,
    /// One line per ignored program of another kind.
    pub skipped: Vec<String>,
}

/// The declared programs in `.ci/release.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseDecl {
    /// Declaration schema version.
    pub schema: u32,
    /// Every declared program in file order.
    pub programs: Vec<ProgramDecl>,
    /// The `[security]` table (defaults when absent).
    pub security: SecurityDecl,
}

/// One program declared in `.ci/release.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramDecl {
    /// Program name.
    pub name: String,
    /// Program kind.
    pub kind: String,
    /// Parsed worker declaration when `kind` is `"worker"`.
    pub worker: Option<WorkerDecl>,
    /// Parsed binary declaration when `kind` is `"binary"`.
    pub binary: Option<BinaryDecl>,
}

#[derive(Debug, Deserialize)]
struct RawFile {
    schema: u32,
    #[serde(default)]
    program: Vec<toml::Value>,
    #[serde(default)]
    security: SecurityDecl,
}

fn read_raw(repo_root: &Path) -> Result<RawFile> {
    let path = repo_root.join(".ci").join("release.toml");
    let text = std::fs::read_to_string(&path)
        .map_err(|err| Error::Failed(format!("cannot read {}: {err}", path.display())))?;
    parse_raw(&text)
}

fn parse_raw(text: &str) -> Result<RawFile> {
    let raw: RawFile = toml::from_str(text)?;
    if raw.schema != 1 {
        return Err(Error::Refused(format!(
            "unsupported release.toml schema {} (expected 1)",
            raw.schema
        )));
    }
    Ok(raw)
}

/// Read `<repo_root>/.ci/release.toml` and return every declared program.
///
/// Worker programs are validated like [`load_worker`]; programs of other kinds
/// keep only their name and kind.
pub fn load(repo_root: &Path) -> Result<ReleaseDecl> {
    build(read_raw(repo_root)?)
}

/// The same from the text of a `.ci/release.toml` read as data (the publisher reads it from the forge at the released commit).
pub fn parse(text: &str) -> Result<ReleaseDecl> {
    build(parse_raw(text)?)
}

fn build(raw: RawFile) -> Result<ReleaseDecl> {
    let mut seen = HashSet::new();
    let mut programs = Vec::with_capacity(raw.program.len());
    for (index, value) in raw.program.iter().enumerate() {
        let table = value.as_table().ok_or_else(|| {
            Error::Refused(format!("program #{index} in release.toml is not a table"))
        })?;
        let name = table
            .get("name")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| {
                Error::Refused(format!(
                    "program #{index} in release.toml has no string name"
                ))
            })?;
        let kind = table
            .get("kind")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| {
                Error::Refused(format!("program {name} in release.toml has no string kind"))
            })?;
        if !seen.insert(name.to_owned()) {
            return Err(Error::Refused(format!(
                "program {name} is declared more than once in release.toml"
            )));
        }
        let binary = if kind == "binary" {
            let mut binary: BinaryDecl = value.clone().try_into().map_err(|err| {
                Error::Refused(format!(
                    "invalid binary program {name} in release.toml: {err}"
                ))
            })?;
            validate_binary(&binary)?;
            binary.product = None;
            Some(binary)
        } else {
            None
        };
        let worker = if kind == "worker" {
            let worker: WorkerDecl = value.clone().try_into().map_err(|err| {
                Error::Refused(format!(
                    "invalid worker program {name} in release.toml: {err}"
                ))
            })?;
            validate(&worker)?;
            Some(worker)
        } else {
            None
        };
        programs.push(ProgramDecl {
            name: name.to_owned(),
            kind: kind.to_owned(),
            worker,
            binary,
        });
    }
    // Several binary programs are products: each releases under its own name. A single program may declare
    // `product = true` to release as a product too; `product = false` beside several programs is refused.
    let several = programs.iter().filter(|p| p.binary.is_some()).count() > 1;
    for program in &mut programs {
        if let Some(binary) = &mut program.binary {
            if several && binary.declared_product == Some(false) {
                return Err(Error::Refused(format!(
                    "binary program {}: product = false cannot be honoured beside several binary programs: each is a product",
                    binary.name
                )));
            }
            if several || binary.declared_product == Some(true) {
                if !crate::release::plain_product(&binary.name) {
                    return Err(Error::Refused(format!(
                        "binary program {}: with several binary programs each is a product, and a product name is lowercase letters and digits, starting with a letter (not promote, windows or macos)",
                        binary.name
                    )));
                }
                binary.product = Some(binary.name.clone());
            }
        }
    }
    Ok(ReleaseDecl {
        schema: raw.schema,
        programs,
        security: raw.security,
    })
}

/// Read `<repo_root>/.ci/release.toml` and return the named `worker` program.
///
/// Other kinds are ignored and reported in [`Loaded::skipped`]. A missing
/// program or a program of another kind is an error.
pub fn load_worker(repo_root: &Path, requested: &str) -> Result<Loaded> {
    let raw = read_raw(repo_root)?;

    let mut skipped = Vec::new();
    let mut found: Option<&toml::Value> = None;
    for (index, value) in raw.program.iter().enumerate() {
        let table = value.as_table().ok_or_else(|| {
            Error::Refused(format!("program #{index} in release.toml is not a table"))
        })?;
        let name = table
            .get("name")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| {
                Error::Refused(format!(
                    "program #{index} in release.toml has no string name"
                ))
            })?;
        let kind = table
            .get("kind")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| {
                Error::Refused(format!("program {name} in release.toml has no string kind"))
            })?;
        if name == requested {
            if found.is_some() {
                return Err(Error::Refused(format!(
                    "program {requested} is declared more than once in release.toml"
                )));
            }
            found = Some(value);
            if kind != "worker" {
                return Err(Error::Failed(format!(
                    "program {requested} has kind {kind}, not worker"
                )));
            }
            continue;
        }
        if kind != "worker" {
            skipped.push(format!("skipped: kind {kind} is not built by this version"));
        }
    }

    let value = found
        .ok_or_else(|| Error::Failed(format!("program {requested} not found in release.toml")))?;
    let worker: WorkerDecl = value.clone().try_into().map_err(|err| {
        Error::Refused(format!(
            "invalid worker program {requested} in release.toml: {err}"
        ))
    })?;
    validate(&worker)?;
    Ok(Loaded { worker, skipped })
}

fn validate(worker: &WorkerDecl) -> Result<()> {
    if worker.name.is_empty() {
        return Err(Error::Refused(
            "worker program has an empty name".to_owned(),
        ));
    }
    if worker.kind != "worker" {
        return Err(Error::Refused(format!(
            "program {} has kind {}, not worker",
            worker.name, worker.kind
        )));
    }
    check_relative(&worker.dir, "dir", true)?;
    check_relative(&worker.config, "config", false)?;
    if let Some(env) = &worker.env {
        if env.is_empty() {
            return Err(Error::Refused(format!(
                "program {} has an empty env",
                worker.name
            )));
        }
    }
    if let Some(build) = &worker.build {
        check_argv(build, "build", &worker.name)?;
    }
    check_argv(&worker.wrangler, "wrangler", &worker.name)?;
    if worker.source == WorkerSource::BuildOutput {
        check_relative(&worker.output, "output", false)?;
        // The output is not wrangler's: its keys do not apply and would be silently ignored.
        if worker.config != default_config() || worker.wrangler != default_wrangler() {
            return Err(Error::Refused(format!(
                "program {}: source = \"build-output\" reads no wrangler configuration; remove config and wrangler",
                worker.name
            )));
        }
        // A prebuilt output cannot be vouched for: the environment is baked in at build time, by the build cidr runs.
        if worker.env.is_some() && worker.build.is_none() {
            return Err(Error::Refused(format!(
                "program {}: env needs a build: the environment is baked into the output when it is built",
                worker.name
            )));
        }
        let plain = |value: &str| {
            !value.is_empty()
                && !value.starts_with('.')
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        };
        if !plain(&worker.output_worker) {
            return Err(Error::Refused(format!(
                "program {}: output_worker {:?} is not a plain name",
                worker.name, worker.output_worker
            )));
        }
        // The environment is the adapter's `CLOUDFLARE_ENV`: it picks the vars baked in at build time.
        if let Some(env) = &worker.env {
            if !env
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            {
                return Err(Error::Refused(format!(
                    "program {}: env {env:?} is not a plain environment name",
                    worker.name
                )));
            }
        }
    }
    Ok(())
}

fn validate_binary(binary: &BinaryDecl) -> Result<()> {
    crate::release::validate(binary)
}

pub(crate) fn check_argv(argv: &[String], key: &str, name: &str) -> Result<()> {
    if argv.is_empty() {
        return Err(Error::Refused(format!(
            "program {name} has an empty {key} command"
        )));
    }
    if argv.iter().any(|part| part.is_empty()) {
        return Err(Error::Refused(format!(
            "program {name} has an empty argument in {key}"
        )));
    }
    Ok(())
}

pub(crate) fn check_relative(path: &str, key: &str, allow_dot: bool) -> Result<()> {
    if path.is_empty() {
        return Err(Error::Refused(format!("{key} must not be empty")));
    }
    let path = Path::new(path);
    if path.is_absolute() {
        return Err(Error::Refused(format!(
            "{key} must be relative to the repository root"
        )));
    }
    for component in path.components() {
        match component {
            Component::Normal(_) => {}
            Component::CurDir if allow_dot => {}
            _ => {
                return Err(Error::Refused(format!(
                    "{key} must not contain parent or root components"
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_release(root: &Path, body: &str) {
        std::fs::create_dir_all(root.join(".ci")).unwrap();
        std::fs::write(root.join(".ci/release.toml"), body).unwrap();
    }

    #[test]
    fn reads_worker_and_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        write_release(
            tmp.path(),
            r#"
schema = 1

[[program]]
name = "site"
kind = "worker"
dir = "apps/site"

[[program]]
name = "nightly"
kind = "cron"
dir = "apps/nightly"
extra = "ignored for other kinds"
"#,
        );
        let loaded = load_worker(tmp.path(), "site").unwrap();
        assert_eq!(loaded.worker.config, "wrangler.toml");
        assert_eq!(loaded.worker.env, None);
        assert_eq!(loaded.worker.build, None);
        assert_eq!(
            loaded.worker.wrangler,
            vec!["bunx".to_owned(), "wrangler".to_owned()]
        );
        assert_eq!(
            loaded.skipped,
            vec!["skipped: kind cron is not built by this version".to_owned()]
        );
    }

    #[test]
    fn loads_every_program_with_worker_declarations() {
        let tmp = tempfile::tempdir().unwrap();
        write_release(
            tmp.path(),
            r#"
schema = 1

[[program]]
name = "site"
kind = "worker"
dir = "apps/site"

[[program]]
name = "nightly"
kind = "cron"
dir = "apps/nightly"
"#,
        );
        let release = load(tmp.path()).unwrap();
        assert_eq!(release.schema, 1);
        assert_eq!(release.programs.len(), 2);
        assert_eq!(release.programs[0].name, "site");
        assert_eq!(release.programs[0].kind, "worker");
        assert_eq!(
            release.programs[0].worker,
            Some(WorkerDecl {
                name: "site".to_owned(),
                kind: "worker".to_owned(),
                dir: "apps/site".to_owned(),
                config: "wrangler.toml".to_owned(),
                env: None,
                build: None,
                wrangler: vec!["bunx".to_owned(), "wrangler".to_owned()],
                source: WorkerSource::Wrangler,
                output: ".cloudflare/output/v1".to_owned(),
                output_worker: "default".to_owned(),
            })
        );
        assert_eq!(release.programs[1].name, "nightly");
        assert_eq!(release.programs[1].kind, "cron");
        assert_eq!(release.programs[1].worker, None);
    }

    #[test]
    fn refuses_unknown_worker_key() {
        let tmp = tempfile::tempdir().unwrap();
        write_release(
            tmp.path(),
            r#"
schema = 1

[[program]]
name = "site"
kind = "worker"
dir = "apps/site"
surprise = true
"#,
        );
        let err = load_worker(tmp.path(), "site").unwrap_err();
        assert!(err.to_string().contains("surprise"), "{err}");
    }

    #[test]
    fn refuses_program_of_another_kind() {
        let tmp = tempfile::tempdir().unwrap();
        write_release(
            tmp.path(),
            r#"
schema = 1

[[program]]
name = "nightly"
kind = "cron"
dir = "apps/nightly"
"#,
        );
        let err = load_worker(tmp.path(), "nightly").unwrap_err();
        assert!(err.to_string().contains("not worker"), "{err}");
    }

    #[test]
    fn refuses_missing_program_and_bad_schema() {
        let tmp = tempfile::tempdir().unwrap();
        write_release(
            tmp.path(),
            r#"
schema = 2

[[program]]
name = "site"
kind = "worker"
dir = "apps/site"
"#,
        );
        let err = load_worker(tmp.path(), "site").unwrap_err();
        assert!(err.to_string().contains("schema"), "{err}");

        write_release(
            tmp.path(),
            r#"
schema = 1
"#,
        );
        let err = load_worker(tmp.path(), "site").unwrap_err();
        assert!(err.to_string().contains("not found"), "{err}");
    }

    const BINARY: &str = r#"
[[program]]
name = "prog"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
build = ["sh", "-c", "true"]
artifacts = { linux-x86_64 = "prog-v{version}-linux" }
"#;

    #[test]
    fn reads_a_binary_program_beside_a_worker_and_the_security_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        write_release(
            tmp.path(),
            &format!(
                "schema = 1\n{BINARY}\n[[program]]\nname = \"site\"\nkind = \"worker\"\ndir = \"apps/site\"\n"
            ),
        );
        let release = load(tmp.path()).unwrap();
        let binary = release.programs[0].binary.as_ref().unwrap();
        assert_eq!(binary.build, vec!["sh", "-c", "true"]);
        assert_eq!(
            binary.product, None,
            "a single binary program is no product"
        );
        assert!(release.programs[1].binary.is_none() && release.programs[1].worker.is_some());
        assert!(release.security.notes);
        assert_eq!(
            release.security.dependencies,
            crate::release::security::Dependencies::Renovate
        );
    }

    #[test]
    fn several_binary_programs_become_products_with_plain_names() {
        let tmp = tempfile::tempdir().unwrap();
        let second = BINARY.replace("\"prog\"", "\"tui\"");
        write_release(tmp.path(), &format!("schema = 1\n{BINARY}{second}"));
        let release = load(tmp.path()).unwrap();
        let products: Vec<_> = release
            .programs
            .iter()
            .map(|p| p.binary.as_ref().unwrap().product.clone())
            .collect();
        assert_eq!(
            products,
            vec![Some("prog".to_owned()), Some("tui".to_owned())]
        );
        let hyphen = BINARY.replace("\"prog\"", "\"cdct-tray\"");
        write_release(tmp.path(), &format!("schema = 1\n{BINARY}{hyphen}"));
        let err = load(tmp.path()).unwrap_err();
        assert!(err.to_string().contains("product name"), "{err}");
    }

    #[test]
    fn a_single_program_may_declare_itself_a_product() {
        // The three tags the old flow gave a single product program must not change.
        for (name, artifact, check, tag) in [
            (
                "cbkp",
                "cbkp-v{version}-x86_64-unknown-linux-musl",
                "cbkp-release-build",
                "cbkp-v1.2.3",
            ),
            (
                "cnfr",
                "infra-v{version}-x86_64-unknown-linux-musl",
                "cnfr-release-build",
                "cnfr-v1.2.3",
            ),
            (
                "csec",
                "vars-v{version}-x86_64-unknown-linux-musl",
                "csec-release-build",
                "csec-v1.2.3",
            ),
        ] {
            let body = |product: bool| {
                let flag = if product { "product = true\n" } else { "" };
                format!(
                    "schema = 1\n[[program]]\nname = \"{name}\"\nkind = \"binary\"\nversion = \"{name}/Cargo.toml\"\nplatforms = [\"linux-x86_64\"]\nbuild = [\"ccid\", \"check\", \"--repo\", \".\", \"--check\", \"{check}\"]\nartifacts = {{ linux-x86_64 = \"{artifact}\" }}\n{flag}"
                )
            };
            let release = parse(&body(true)).unwrap();
            let binary = release.programs[0].binary.as_ref().unwrap();
            assert_eq!(binary.product.as_deref(), Some(name), "{name}");
            assert_eq!(binary.public_tag(&"1.2.3"), tag, "{name}");
            assert_eq!(binary.draft_prefix(), format!("build-{name}-"), "{name}");
            let plain = parse(&body(false)).unwrap();
            let binary = plain.programs[0].binary.as_ref().unwrap();
            assert_eq!(binary.product, None, "{name}");
            assert_eq!(binary.public_tag(&"1.2.3"), "v1.2.3", "{name}");
            assert_eq!(binary.draft_prefix(), "build-", "{name}");
        }
        // `product = false` beside several programs cannot be honoured; a bad product name is refused as with several.
        let both = format!(
            "schema = 1\n{BINARY}product = false\n[[program]]\nname = \"tui\"\nkind = \"binary\"\nversion = \"Cargo.toml\"\nplatforms = [\"linux-x86_64\"]\nbuild = [\"true\"]\nartifacts = {{ linux-x86_64 = \"tui-v{{version}}-linux\" }}\n"
        );
        assert!(parse(&both)
            .unwrap_err()
            .to_string()
            .contains("product = false"));
        let bad_name = "schema = 1\n[[program]]\nname = \"cdct-tray\"\nkind = \"binary\"\nversion = \"Cargo.toml\"\nplatforms = [\"linux-x86_64\"]\nbuild = [\"true\"]\nproduct = true\nartifacts = { linux-x86_64 = \"tray-v{version}-linux\" }\n";
        assert!(parse(bad_name)
            .unwrap_err()
            .to_string()
            .contains("product name"));
    }

    #[test]
    fn refuses_an_unknown_binary_key_and_a_binary_without_a_build() {
        let tmp = tempfile::tempdir().unwrap();
        write_release(
            tmp.path(),
            &format!("schema = 1\n{BINARY}surprise = true\n"),
        );
        assert!(load(tmp.path())
            .unwrap_err()
            .to_string()
            .contains("surprise"));
        write_release(
            tmp.path(),
            "schema = 1\n[[program]]\nname = \"p\"\nkind = \"binary\"\nversion = \"Cargo.toml\"\nplatforms = [\"linux-x86_64\"]\nartifacts = { linux-x86_64 = \"p-v{version}\" }\n",
        );
        assert!(load(tmp.path()).unwrap_err().to_string().contains("build"));
    }

    #[test]
    fn the_security_table_is_read_and_closed() {
        let tmp = tempfile::tempdir().unwrap();
        write_release(
            tmp.path(),
            &format!(
                "schema = 1\n[security]\ndependencies = \"cargo-deny\"\nnotes = false\n{BINARY}"
            ),
        );
        let release = load(tmp.path()).unwrap();
        assert!(!release.security.notes);
        assert_eq!(
            release.security.dependencies,
            crate::release::security::Dependencies::CargoDeny
        );
        write_release(
            tmp.path(),
            &format!("schema = 1\n[security]\nknob = 1\n{BINARY}"),
        );
        assert!(load(tmp.path()).is_err());
    }

    #[test]
    fn the_declaration_names_its_front_end_and_keeps_wrangler_the_default() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".ci")).unwrap();
        let write = |text: &str| {
            std::fs::write(
                tmp.path().join(".ci/release.toml"),
                format!("schema = 1\n{text}"),
            )
            .unwrap()
        };
        write("[[program]]\nname = \"site\"\nkind = \"worker\"\ndir = \"apps/site\"\n");
        let worker = load_worker(tmp.path(), "site").unwrap().worker;
        assert_eq!(worker.source, WorkerSource::Wrangler);
        assert_eq!(
            (worker.output.as_str(), worker.output_worker.as_str()),
            (".cloudflare/output/v1", "default")
        );
        write("[[program]]\nname = \"ui\"\nkind = \"worker\"\ndir = \"ui\"\nsource = \"build-output\"\noutput = \"dist/out\"\noutput_worker = \"edge\"\nenv = \"production\"\nbuild = [\"bun\", \"run\", \"build\"]\n");
        let worker = load_worker(tmp.path(), "ui").unwrap().worker;
        assert_eq!(worker.source, WorkerSource::BuildOutput);
        assert_eq!(
            (
                worker.output.as_str(),
                worker.output_worker.as_str(),
                worker.env.as_deref()
            ),
            ("dist/out", "edge", Some("production"))
        );
        for (extra, message) in [
            ("source = \"wrangler-two\"\n", "source"),
            (
                "source = \"build-output\"\noutput = \"../elsewhere\"\n",
                "output",
            ),
            ("source = \"build-output\"\noutput = \"/abs\"\n", "output"),
            (
                "source = \"build-output\"\noutput_worker = \"../x\"\n",
                "output_worker",
            ),
            (
                "source = \"build-output\"\nenv = \"prod uction\"\nbuild = [\"true\"]\n",
                "environment name",
            ),
            (
                "source = \"build-output\"\nenv = \"production\"\n",
                "env needs a build",
            ),
            (
                "source = \"build-output\"\nconfig = \"wrangler.jsonc\"\n",
                "reads no wrangler configuration",
            ),
            (
                "source = \"build-output\"\nwrangler = [\"npx\", \"wrangler\"]\n",
                "reads no wrangler configuration",
            ),
            (
                "source = \"build-output\"\nenv = \"prod;id\"\nbuild = [\"true\"]\n",
                "environment name",
            ),
        ] {
            write(&format!(
                "[[program]]\nname = \"ui\"\nkind = \"worker\"\ndir = \"ui\"\n{extra}"
            ));
            let error = load_worker(tmp.path(), "ui").unwrap_err().to_string();
            assert!(error.contains(message), "{extra}: {error}");
        }
    }
}
