//! Reader for the using repository's `.ci/release.toml`.
//!
//! The `worker`, `binary`, `library` and `image` program kinds are understood by this version. Programs of any other kind
//! are skipped and reported; unknown keys inside a program of an understood kind are refused.

use std::collections::{BTreeMap, HashSet};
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

/// How a binary program's release files are made: its own command, or a built-in named by a string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Build {
    Command(Vec<String>),
    /// `build = "cargo-musl"`: see [`crate::release::musl`].
    CargoMusl,
    /// The build of an `image` program: cidr's own, see [`crate::image::build`]. Never written in a table.
    Image,
}

impl Build {
    /// The declared argv; none for a built-in. A library's build is always a command.
    pub fn command(&self) -> &[String] {
        match self {
            Build::Command(argv) => argv,
            Build::CargoMusl | Build::Image => &[],
        }
    }
}

impl<'de> Deserialize<'de> for Build {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Build;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a command (a list) or the name of a built-in")
            }
            fn visit_str<E: serde::de::Error>(self, name: &str) -> std::result::Result<Build, E> {
                match name {
                    "cargo-musl" => Ok(Build::CargoMusl),
                    other => Err(E::custom(format!(
                        "build: {other:?} is not a built-in (cargo-musl); a command is a list"
                    ))),
                }
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut list: A,
            ) -> std::result::Result<Build, A::Error> {
                let mut argv = Vec::new();
                while let Some(word) = list.next_element()? {
                    argv.push(word);
                }
                Ok(Build::Command(argv))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// `[program.cargo]` of a program built by `cargo-musl`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CargoBuild {
    /// The package (default: the program's name).
    #[serde(default)]
    pub package: Option<String>,
    /// Features beyond the default ones.
    #[serde(default)]
    pub features: Vec<String>,
    /// The arguments the built program is started with once, without any variable of the job: it must end with 0, and
    /// where they are `--version` alone, print the released version. Absent: it is never started.
    #[serde(default)]
    pub probe: Option<Vec<String>>,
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
    /// The command (argv, no shell) of the release job, or the name of a built-in; it leaves the release's files in
    /// `$CIDR_RELEASE_DIR`.
    pub build: Build,
    /// `[program.cargo]`: what the built-in `cargo-musl` builds.
    #[serde(default)]
    pub cargo: Option<CargoBuild>,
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
    /// Every path of the repository that goes into the release: globs (`*`, `?`, `**`); a directory's name covers what
    /// is below it. With it, a release goes on although `main` moved, as long as none of them changed (see
    /// [`crate::release::inputs`]). Without it every file counts and a moved `main` refuses the release.
    #[serde(default)]
    pub inputs: Vec<String>,
    /// The pin files the `artifacts` entries name, kept when the names are resolved: cidr reads them, so they go into
    /// the release. Never written in the table.
    #[serde(skip)]
    pub pins: Vec<String>,
    /// The assets a user installs on each platform: platform -> one file name or a list of them. An own file name
    /// holds `{version}` for the released version (`linux-x86_64 = "prog-v{version}-x86_64-unknown-linux-musl"`); a
    /// `{ upstream = "<name>" }` entry pins an upstream bundle under its own name, and one that also names
    /// `pin = "<file>"` takes each `{key}` of its name from that shell-style pin file when the table is read, so the
    /// pin file is the one place the bundle's version lives. Every declared platform needs at least one entry;
    /// promotion refuses a release whose plan holds a platform without all of its entries, and the release record
    /// names each file with its platform.
    #[serde(deserialize_with = "de_artifacts")]
    pub artifacts: std::collections::BTreeMap<String, Vec<ArtifactEntry>>,
    /// Where the release goes besides the forge: `crates`, `npm`, `pypi`, `jsr`, `aur`, `homebrew`, `scoop`, `typst`, `deb`.
    /// `cidr release publish` publishes these (the permit decides which are allowed).
    #[serde(default)]
    pub channels: Vec<String>,
    /// The package files of the package channels (`crates`, `npm`, `pypi`, `jsr`, `aur`): which file the program's `build` leaves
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
    /// Whether this declaration was written as a `library` program (set by the reader, never declared): it has no
    /// platforms and its only files are the declared `packages`.
    #[serde(skip)]
    pub library: bool,
    /// The declaration this was written as when it is an `image` program (set by the reader, never declared): it has no
    /// platforms, its build is cidr's own and its channel is `image`.
    #[serde(skip)]
    pub image: Option<ImageDecl>,
}

/// The declaration of one `image` program: released files put on a named base, released as a container image and pushed
/// to the forge's registry. The reader turns it into a [`BinaryDecl`], as it does a library.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageDecl {
    /// The image's name on the registry, `<owner>/<name>`.
    pub name: String,
    /// Program kind; always `"image"` here.
    pub kind: String,
    /// The version file, as a binary program's: the version is the image's tag.
    pub version: String,
    /// The image the files are put on: `<host>/<repository>@sha256:<hex>`.
    pub base: String,
    /// The processor the image is for: `linux-x86_64` or `linux-arm64`.
    #[serde(default = "default_platform")]
    pub platform: String,
    /// What a container starts, as an argv list; no shell reads it.
    pub command: Vec<String>,
    /// Who the container runs as, `user` or `user:group`.
    pub user: String,
    /// The released files that go into the image.
    pub files: Vec<ImageFile>,
    /// `"owner"`: the forge shows an image to everybody who may see its OWNER, also when the repository is private. Only
    /// a private repository has to say it, see [`crate::image::check_visibility`].
    #[serde(default)]
    pub visibility: Option<String>,
    /// A file of the repository whose text is the body of the release, as a binary program's `notes`.
    #[serde(default)]
    pub notes: Option<String>,
    /// Every path of the repository that goes into the release, as a binary program's `inputs`.
    #[serde(default)]
    pub inputs: Vec<String>,
    /// As a binary program's `product`.
    #[serde(default, rename = "product")]
    pub declared_product: Option<bool>,
}

/// One released file of an image.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageFile {
    /// Where the released file is read; `{version}` stands for `version` below. A file on the release's own forge may
    /// belong to a private repository the runner's read credential sees; any other is read without a login.
    pub url: String,
    /// The released version of the file.
    pub version: String,
    /// What its bytes must hash to, 64 lower-case hex digits.
    pub sha256: String,
    /// Its absolute path inside the image; of an unpacked archive the directory its files go below.
    pub path: String,
    /// Mode 0755 when true, else 0644.
    #[serde(default)]
    pub executable: bool,
    /// The file is a `.tar.gz` whose files (not itself) go into the image, each with the mode the archive gives it.
    #[serde(default)]
    pub unpack: bool,
}

fn default_platform() -> String {
    "linux-x86_64".to_owned()
}

/// The declaration without platforms, artifacts, legs or packages that a `library` and an `image` are read into, so that
/// the release flow and publication need no second shape.
fn without_platforms(name: &str, version: &str, build: Build) -> BinaryDecl {
    BinaryDecl {
        name: name.to_owned(),
        kind: "binary".to_owned(),
        version: version.to_owned(),
        platforms: Vec::new(),
        supported: Vec::new(),
        build,
        cargo: None,
        legs: Default::default(),
        seal: None,
        manifests: Vec::new(),
        scratch: Vec::new(),
        receipts: Vec::new(),
        receipt_identity: Vec::new(),
        notes: None,
        inputs: Vec::new(),
        pins: Vec::new(),
        artifacts: Default::default(),
        channels: Vec::new(),
        packages: Vec::new(),
        homebrew: None,
        scoop: None,
        declared_product: None,
        product: None,
        library: false,
        image: None,
    }
}

fn of_library(library: &LibraryDecl) -> BinaryDecl {
    BinaryDecl {
        // The toolchain file is a draft-only asset: it rides from build to promote and leaves before the sums.
        scratch: vec![crate::release::TOOLCHAIN_FILE.to_owned()],
        notes: library.notes.clone(),
        inputs: library.inputs.clone(),
        channels: library.channels.clone(),
        packages: library.packages.clone(),
        declared_product: library.declared_product,
        library: true,
        ..without_platforms(
            &library.name,
            &library.version,
            Build::Command(library.build.clone()),
        )
    }
}

fn of_image(image: ImageDecl) -> BinaryDecl {
    BinaryDecl {
        notes: image.notes.clone(),
        inputs: image.inputs.clone(),
        // The forge's registry is where an image goes: the table does not say it, the permit still has to allow it.
        channels: vec!["image".to_owned()],
        declared_product: image.declared_product,
        ..without_platforms(&image.name, &image.version, Build::Image)
    }
    .with_image(image)
}

/// The declaration of one `library` program: one build, and the package files it leaves are the release. The reader
/// turns it into a [`BinaryDecl`] with [`BinaryDecl::library`] set, empty platforms and no artifacts, so that the
/// release flow, the spool and publication read one shape.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibraryDecl {
    /// The program's name: the product name when the repository declares several library programs.
    pub name: String,
    /// Program kind; always `"library"` here.
    pub kind: String,
    /// The version file: `Cargo.toml`, `package.json` or `pyproject.toml` (a path inside the repository).
    pub version: String,
    /// The command (argv, no shell); it leaves the package files in `$CIDR_RELEASE_DIR`.
    pub build: Vec<String>,
    /// Where the release goes besides the forge: `crates`, `npm`, `pypi`, `jsr`, `aur`, `typst` and any other channel
    /// the channel rules allow for packages. `cidr release publish` publishes these in `packages` order.
    #[serde(default)]
    pub channels: Vec<String>,
    /// The package files of the package channels, in publish order: which file the program's `build` leaves is the
    /// package of which registry. A channel with no package is refused, except what already goes without one.
    #[serde(default)]
    pub packages: Vec<PackageDecl>,
    /// A file of the repository whose text is the body of the release (default: one generated line).
    #[serde(default)]
    pub notes: Option<String>,
    /// Every path of the repository that goes into the release, as a binary program's `inputs`.
    #[serde(default)]
    pub inputs: Vec<String>,
    /// Whether this single library program releases as a product (`build-<name>-<commit>`, `<name>-v<version>`); with
    /// several library programs every program is a product and `product = false` is refused. Absent keeps the old rule:
    /// a product only when several library programs are declared.
    #[serde(default, rename = "product")]
    pub declared_product: Option<bool>,
}

/// One entry of a platform's `artifacts`: an own file name (with `{version}`) or a pinned upstream bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtifactEntry {
    /// An own file name; `{version}` stands for the released version.
    Own(String),
    /// A pinned upstream bundle. `name` holds no placeholder once the table has been read: a `{key}` it held was
    /// replaced from the pin file `pin` names (relative to the repository root) at read time, and `pin` is then
    /// spent (`None`). An entry declared without `pin` keeps its plain name throughout.
    Upstream {
        /// The bundle's name (before resolution, a template with `{key}` placeholders).
        name: String,
        /// The pin file the placeholders come from, until the table is read and they are replaced.
        pin: Option<String>,
    },
}

impl BinaryDecl {
    /// The kind the table wrote, for messages.
    fn kind_word(&self) -> &'static str {
        if self.library {
            "library"
        } else if self.image.is_some() {
            "image"
        } else {
            "binary"
        }
    }

    /// Whether the release has platforms: a library and an image have none, and no leg.
    pub fn has_platforms(&self) -> bool {
        !self.library && self.image.is_none()
    }

    fn with_image(mut self, image: ImageDecl) -> Self {
        self.image = Some(image);
        self
    }
}

impl ArtifactEntry {
    /// The name template of this entry, or the pinned (once read, resolved) name of an upstream bundle.
    pub fn template(&self) -> &str {
        match self {
            ArtifactEntry::Own(template) => template,
            ArtifactEntry::Upstream { name, .. } => name,
        }
    }

    /// Whether this entry is an upstream bundle.
    pub fn is_upstream(&self) -> bool {
        matches!(self, ArtifactEntry::Upstream { .. })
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
                // `upstream` alone, or `upstream` with its `pin`: a table of no other keys.
                if !table.contains_key("upstream")
                    || table.keys().any(|key| key != "upstream" && key != "pin")
                {
                    return Err(
                        "an artifacts entry table must hold upstream, and pin alone besides it"
                            .to_owned(),
                    );
                }
                let name = table
                    .get("upstream")
                    .and_then(toml::Value::as_str)
                    .ok_or_else(|| {
                        "an artifacts entry table must hold upstream alone (and pin beside it)"
                            .to_owned()
                    })?;
                let pin = match table.get("pin") {
                    None => None,
                    Some(toml::Value::String(pin)) => Some(pin.clone()),
                    Some(_) => {
                        return Err("an artifacts entry's pin must be a file name".to_owned());
                    }
                };
                Ok(ArtifactEntry::Upstream {
                    name: name.to_owned(),
                    pin,
                })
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
    /// `crates`, `npm`, `pypi`, `jsr`, `aur`, or `forge` (a library only: the file is attached to the forge release and
    /// published to no registry).
    pub registry: String,
    /// The package's name on the registry. Omitted (empty) for `forge`, which has no registry name; required and
    /// plain for every other registry.
    #[serde(default)]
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
    /// Parsed library declaration when `kind` is `"library"` (a binary declaration with no platforms).
    pub library: Option<LibraryDecl>,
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
/// keep only their name and kind. An upstream entry that names a `pin` is resolved here, once, against the pin file
/// relative to `repo_root`, so every later step sees the bundle's resolved name.
pub fn load(repo_root: &Path) -> Result<ReleaseDecl> {
    build(read_raw(repo_root)?, Some(repo_root))
}

/// The same from the text of a `.ci/release.toml` read as data (the publisher reads it from the forge at the released commit).
///
/// A `pin` entry cannot be resolved from text alone: without a repository (or a reader, see [`parse_with`]) it is
/// refused, naming the pin file.
pub fn parse(text: &str) -> Result<ReleaseDecl> {
    build(parse_raw(text)?, None)
}

/// [`parse`] with the pin files read through `read_pin` (the pin path, relative to the repository root): the publisher
/// fetches each pin file from the forge at the released commit, so the name it resolves is the one that commit pinned.
pub fn parse_with(
    text: &str,
    read_pin: &dyn Fn(&str) -> Result<Option<String>>,
) -> Result<ReleaseDecl> {
    build_with_pins(parse_raw(text)?, read_pin)
}

/// [`build`] reading its pin files from a checkout at `repo_root`.
fn build(raw: RawFile, repo_root: Option<&Path>) -> Result<ReleaseDecl> {
    build_with_pins(raw, &|pin| {
        let Some(repo_root) = repo_root else {
            return Err(Error::Refused(format!(
                "the upstream pin {pin:?} cannot be read: this table was read as data, without a checkout (parse_with reads the pin from the forge at the released commit)"
            )));
        };
        let path = repo_root.join(pin);
        match std::fs::read_to_string(&path) {
            Ok(text) => Ok(Some(text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(Error::Failed(format!(
                "cannot read the pin file {}: {error}",
                path.display()
            ))),
        }
    })
}

/// Check a `pin` path: relative to the repository root, holding no `..`. Refused naming the pin file.
fn check_pin(pin: &str, program: &str, platform: &str) -> Result<()> {
    let refused = |why: &str| {
        Err(Error::Refused(format!(
            "program {program}: artifacts.{platform}: the pin {pin:?} {why}"
        )))
    };
    if pin.is_empty() {
        return refused("is empty");
    }
    let path = Path::new(pin);
    if path.is_absolute() {
        return refused("is absolute: a pin file is relative to the repository root");
    }
    for component in path.components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            _ => {
                return refused("holds .. or a root component: it must stay inside the repository");
            }
        }
    }
    Ok(())
}

/// The values of a pin file, parsed by cidl's `pinfile`: the one strict parser
/// the release tools share (see that crate for the rules).
fn parse_pin_file(text: &str, pin: &str) -> Result<pinfile::Pin> {
    pinfile::parse(pin, text).map_err(|error| Error::Refused(error.to_string()))
}

/// Resolve every upstream entry that names a `pin` against its pin file, through `read_pin`: each `{key}` of the
/// upstream name is replaced by that key's value from the pin file (`{version}` is the pin's `version` key, never
/// the released version). The parse and the resolution are cidl's `pinfile` (see that crate for the rules).
/// Refused here, naming the file and the key: a pin that is absolute, holds `..` or is missing, and a `{` in an
/// upstream name without `pin`. An entry without `pin` and without placeholders is unchanged.
fn resolve_upstreams(
    binary: &mut BinaryDecl,
    read_pin: &dyn Fn(&str) -> Result<Option<String>>,
) -> Result<()> {
    let program = binary.name.clone();
    // One read per pin file, however many entries (or platforms) name it.
    let mut texts: BTreeMap<String, Option<String>> = BTreeMap::new();
    for (platform, entries) in &mut binary.artifacts {
        for entry in entries {
            let ArtifactEntry::Upstream { name, pin } = entry else {
                continue;
            };
            let Some(pin) = pin.clone() else {
                if name.contains('{') {
                    return Err(Error::Refused(format!(
                        "program {program}: artifacts.{platform}: the upstream name {name:?} holds a placeholder but names no pin: an upstream entry without pin holds no placeholder (name the pin file whose keys fill it, e.g. {{ upstream = \"<name-with-{{key}}>\", pin = \"<file>\" }})"
                    )));
                }
                continue;
            };
            check_pin(&pin, &program, platform)?;
            let text = match texts.entry(pin.clone()) {
                std::collections::btree_map::Entry::Occupied(held) => held.into_mut(),
                std::collections::btree_map::Entry::Vacant(slot) => slot.insert(read_pin(&pin)?),
            };
            let Some(text) = text.as_deref() else {
                return Err(Error::Refused(format!(
                    "program {program}: artifacts.{platform}: the pin file {pin:?} is missing: the upstream name {name:?} takes its placeholders from it"
                )));
            };
            let pin_values = parse_pin_file(text, &pin)?;
            // pinfile names the file in its own errors; cidr's program and platform context is kept in front of
            // it only where the parser did not already name the file and the key.
            let refuse = |error: pinfile::Error| {
                Error::Refused(format!("program {program}: artifacts.{platform}: {error}"))
            };
            *name = pin_values.resolve(name).map_err(refuse)?;
        }
    }
    binary.pins = texts.into_keys().collect();
    // Resolved: the pin is spent, so no later step re-reads (or re-checks) the file.
    for entries in binary.artifacts.values_mut() {
        for entry in entries {
            if let ArtifactEntry::Upstream { pin, .. } = entry {
                *pin = None;
            }
        }
    }
    Ok(())
}

fn build_with_pins(
    raw: RawFile,
    read_pin: &dyn Fn(&str) -> Result<Option<String>>,
) -> Result<ReleaseDecl> {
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
            // Resolved once, here, before validation: every step after this one (the build-dir check, upload, the
            // record assets, `cidr release platforms`) sees the bundle's resolved name.
            resolve_upstreams(&mut binary, read_pin)?;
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
        let library = if kind == "library" {
            let library: LibraryDecl = value.clone().try_into().map_err(|err| {
                // `deny_unknown_fields` names the key: a binary-only key (platforms, artifacts, ...) is refused here.
                Error::Refused(format!(
                    "invalid library program {name} in release.toml: {err}"
                ))
            })?;
            validate_library(&library)?;
            Some(library)
        } else {
            None
        };
        let image = if kind == "image" {
            let image: ImageDecl = value.clone().try_into().map_err(|err| {
                Error::Refused(format!(
                    "invalid image program {name} in release.toml: {err}"
                ))
            })?;
            crate::image::validate(&image)?;
            let image = of_image(image);
            validate_binary(&image)?;
            Some(image)
        } else {
            None
        };
        // A library or an image becomes a binary declaration with no platforms: the release flow and publication then
        // need no second shape. The library text itself is kept for the refusals above.
        let binary = library.as_ref().map(of_library).or(image).or(binary);
        programs.push(ProgramDecl {
            name: name.to_owned(),
            kind: kind.to_owned(),
            worker,
            binary,
            library,
        });
    }
    // Several binary programs are products: each releases under its own name. A single program may declare
    // `product = true` to release as a product too; `product = false` beside several programs is refused. A library
    // counts with the binaries here: both share the tag space `v<version>`.
    let several = programs.iter().filter(|p| p.binary.is_some()).count() > 1;
    for program in &mut programs {
        if let Some(binary) = &mut program.binary {
            let what = binary.kind_word();
            if several && binary.declared_product == Some(false) {
                return Err(Error::Refused(format!(
                    "{what} program {}: product = false cannot be honoured beside several such programs: each is a product",
                    binary.name
                )));
            }
            if several || binary.declared_product == Some(true) {
                if !crate::release::plain_product(&binary.name) {
                    return Err(Error::Refused(format!(
                        "{what} program {}: with several such programs each is a product, and a product name is lowercase letters and digits joined by single hyphens, starting with a letter (not promote, windows or macos)",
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
/// The whole table is loaded and validated exactly as [`load`] validates it — the same code path
/// `release preflight` takes through `select_program` — so a bad program of another kind (a malformed
/// product name beside several binary programs, say) refuses here too, before anything is built, with
/// the same message preflight gives. Programs of other kinds are otherwise ignored and reported in
/// [`Loaded::skipped`]. A missing program or a program of another kind is an error.
pub fn load_worker(repo_root: &Path, requested: &str) -> Result<Loaded> {
    let release = load(repo_root)?;

    let mut skipped = Vec::new();
    let mut found: Option<&WorkerDecl> = None;
    for program in &release.programs {
        if program.name == requested {
            match &program.worker {
                Some(worker) => found = Some(worker),
                None => {
                    return Err(Error::Failed(format!(
                        "program {requested} has kind {}, not worker",
                        program.kind
                    )))
                }
            }
            continue;
        }
        if program.kind != "worker" {
            skipped.push(format!(
                "skipped: kind {} is not built by this version",
                program.kind
            ));
        }
    }

    let worker = found
        .ok_or_else(|| Error::Failed(format!("program {requested} not found in release.toml")))?;
    Ok(Loaded {
        worker: worker.clone(),
        skipped,
    })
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

/// The library rules the release flow's own validation cannot see (it reads the synthesized declaration).
fn validate_library(library: &LibraryDecl) -> Result<()> {
    let name = &library.name;
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        || name.starts_with('.')
    {
        return Err(Error::Refused(format!(
            "library program {name:?} is not a program name (letters, digits, `.`, `_` and `-`)"
        )));
    }
    if library.packages.is_empty() {
        return Err(Error::Refused(format!(
            "library program {name} declares no packages: packages names the files its build leaves for the registries and the forge release: an empty packages list is refused"
        )));
    }
    // The synthesized binary declaration is validated by the same channel and package rules as a binary's.
    crate::release::validate_library(&of_library(library))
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

    #[test]
    fn load_worker_refuses_a_bad_binary_sibling_as_preflight_does() {
        // The whole table is validated through the one shared loader: a malformed product name in a
        // binary program beside the worker refuses `load_worker` with preflight's message, before
        // anything is built, while a plain sibling loads and is reported skipped.
        let tmp = tempfile::tempdir().unwrap();
        write_release(
            tmp.path(),
            &format!(
                "schema = 1\n{BINARY}[[program]]\nname = \"bad_name\"\nkind = \"binary\"\nversion = \"Cargo.toml\"\nplatforms = [\"linux-x86_64\"]\nbuild = [\"true\"]\nartifacts = {{ linux-x86_64 = \"x-v{{version}}-linux\" }}\n[[program]]\nname = \"site\"\nkind = \"worker\"\ndir = \"apps/site\"\n"
            ),
        );
        let err = load_worker(tmp.path(), "site").unwrap_err();
        assert!(err.to_string().contains("product name"), "{err}");
        assert!(err.to_string().contains("bad_name"), "{err}");
        // Preflight's loader gives the same refusal for the same text (via `load`).
        let preflight_path = load(tmp.path()).unwrap_err();
        assert_eq!(err.to_string(), preflight_path.to_string());

        write_release(
            tmp.path(),
            &format!(
                "schema = 1\n{BINARY}[[program]]\nname = \"plain\"\nkind = \"binary\"\nversion = \"Cargo.toml\"\nplatforms = [\"linux-x86_64\"]\nbuild = [\"true\"]\nartifacts = {{ linux-x86_64 = \"x-v{{version}}-linux\" }}\n[[program]]\nname = \"site\"\nkind = \"worker\"\ndir = \"apps/site\"\n"
            ),
        );
        let loaded = load_worker(tmp.path(), "site").unwrap();
        assert_eq!(loaded.worker.name, "site");
        assert_eq!(
            loaded.skipped,
            vec![
                "skipped: kind binary is not built by this version".to_owned(),
                "skipped: kind binary is not built by this version".to_owned(),
            ]
        );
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
        assert_eq!(binary.build.command(), ["sh", "-c", "true"]);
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
        let malformed = BINARY.replace("\"prog\"", "\"cdct_tray\"");
        write_release(tmp.path(), &format!("schema = 1\n{BINARY}{malformed}"));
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
        let bad_name = "schema = 1\n[[program]]\nname = \"cdct_tray\"\nkind = \"binary\"\nversion = \"Cargo.toml\"\nplatforms = [\"linux-x86_64\"]\nbuild = [\"true\"]\nproduct = true\nartifacts = { linux-x86_64 = \"tray-v{version}-linux\" }\n";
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

    const LIBRARY: &str = r#"
[[program]]
name = "lib"
kind = "library"
version = "Cargo.toml"
build = ["sh", "-c", "true"]
channels = ["crates", "jsr"]
packages = [{ registry = "crates", name = "lib", file = "lib-{version}.crate" }, { registry = "jsr", name = "@team/lib", file = "team-lib-{version}.jsr.tar.gz" }]
"#;

    #[test]
    fn reads_a_library_program_as_a_binary_without_platforms() {
        let release = parse(&format!("schema = 1\n{LIBRARY}")).unwrap();
        let library = release.programs[0].library.as_ref().unwrap();
        assert_eq!(library.kind, "library");
        let binary = release.programs[0].binary.as_ref().unwrap();
        assert!(binary.library);
        assert!(
            binary.platforms.is_empty() && binary.artifacts.is_empty() && binary.legs.is_empty()
        );
        assert_eq!(binary.public_tag(&"1.2.3"), "v1.2.3");
        assert_eq!(binary.draft_prefix(), "build-");
        // A library beside a binary shares the tag space: both are products.
        let both = format!("schema = 1\n{LIBRARY}{BINARY}");
        let release = parse(&both).unwrap();
        assert_eq!(
            release.programs[0]
                .binary
                .as_ref()
                .unwrap()
                .product
                .as_deref(),
            Some("lib")
        );
        assert_eq!(
            release.programs[1]
                .binary
                .as_ref()
                .unwrap()
                .product
                .as_deref(),
            Some("prog")
        );
    }

    #[test]
    fn refuses_every_library_refusal() {
        let refused = |extra: &str, needle: &str| {
            let text = format!("schema = 1\n{LIBRARY}{extra}");
            let error = parse(&text).unwrap_err().to_string();
            assert!(error.contains(needle), "{extra}: {error}");
        };
        for (extra, needle) in [
            ("platforms = [\"linux-x86_64\"]\n", "platforms"),
            ("supported = [\"linux-x64\"]\n", "supported"),
            ("artifacts = { linux-x86_64 = \"x\" }\n", "artifacts"),
            ("legs = { macos = [\"m\"] }\n", "legs"),
            ("seal = [\"s\"]\n", "seal"),
            ("manifests = [\"m.json\"]\n", "manifests"),
            ("homebrew = { description = \"D\", homepage = \"https://x.example\", license = \"MIT\" }\n", "homebrew"),
            ("scoop = { description = \"D\", homepage = \"https://x.example\", license = \"MIT\" }\n", "scoop"),
            ("surprise = true\n", "surprise"),
        ] {
            refused(extra, needle);
        }
        // An empty packages list, a channel with no package, and a package for a channel not listed.
        let empty = LIBRARY.replace(
            "packages = [{ registry = \"crates\", name = \"lib\", file = \"lib-{version}.crate\" }, { registry = \"jsr\", name = \"@team/lib\", file = \"team-lib-{version}.jsr.tar.gz\" }]\n",
            "",
        );
        assert!(parse(&format!("schema = 1\n{empty}"))
            .unwrap_err()
            .to_string()
            .contains("no packages"));
        let orphan = LIBRARY
            .replace(
                "channels = [\"crates\", \"jsr\"]",
                "channels = [\"crates\", \"npm\"]",
            )
            .replace(
                ", { registry = \"jsr\", name = \"@team/lib\", file = \"team-lib-{version}.jsr.tar.gz\" }",
                "",
            );
        assert!(parse(&format!("schema = 1\n{orphan}"))
            .unwrap_err()
            .to_string()
            .contains("no package"));
        let stray = LIBRARY.replace("channels = [\"crates\", \"jsr\"]", "channels = [\"jsr\"]");
        let error = parse(&format!("schema = 1\n{stray}"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("does not name crates"), "{error}");
        // A forge-only package: attached to the forge release, published nowhere. It needs no `forge` in
        // channels, and it has no registry name: naming one is refused.
        let forge_wheel = LIBRARY.replace(
            "packages = [{ registry = \"crates\", name = \"lib\", file = \"lib-{version}.crate\" }, { registry = \"jsr\", name = \"@team/lib\", file = \"team-lib-{version}.jsr.tar.gz\" }]",
            "packages = [{ registry = \"crates\", name = \"lib\", file = \"lib-{version}.crate\" }, { registry = \"jsr\", name = \"@team/lib\", file = \"team-lib-{version}.jsr.tar.gz\" }, { registry = \"forge\", file = \"lib-{version}-py3-none-any.whl\" }]",
        );
        assert!(parse(&format!("schema = 1\n{forge_wheel}")).is_ok());
        let forge_named = LIBRARY.replace(
            "packages = [{ registry = \"crates\", name = \"lib\", file = \"lib-{version}.crate\" }, { registry = \"jsr\", name = \"@team/lib\", file = \"team-lib-{version}.jsr.tar.gz\" }]",
            "packages = [{ registry = \"crates\", name = \"lib\", file = \"lib-{version}.crate\" }, { registry = \"jsr\", name = \"@team/lib\", file = \"team-lib-{version}.jsr.tar.gz\" }, { registry = \"forge\", name = \"lib\", file = \"lib-{version}-py3-none-any.whl\" }]",
        );
        let error = parse(&format!("schema = 1\n{forge_named}"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("no registry name"), "{error}");
        // jsr is a package channel like the others: without a package it is refused, naming the package line to add.
        let jsr_only = "schema = 1\n[[program]]\nname = \"lib\"\nkind = \"library\"\nversion = \"Cargo.toml\"\nbuild = [\"true\"]\nchannels = [\"jsr\", \"crates\"]\npackages = [{ registry = \"crates\", name = \"lib\", file = \"lib-{version}.crate\" }]\n";
        let error = parse(jsr_only).unwrap_err().to_string();
        assert!(
            error.contains("no package") && error.contains("registry = \"jsr\""),
            "{error}"
        );
        // A library without a build is refused by the same rule as a binary's.
        let no_build = "schema = 1\n[[program]]\nname = \"lib\"\nkind = \"library\"\nversion = \"Cargo.toml\"\nchannels = [\"crates\"]\npackages = [{ registry = \"crates\", name = \"lib\", file = \"lib-{version}.crate\" }]\n";
        assert!(parse(no_build).unwrap_err().to_string().contains("build"));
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

    const PINNED: &str = r#"
[[program]]
name = "cswd"
kind = "binary"
version = "Cargo.toml"
platforms = ["linux-x86_64"]
build = ["true"]
artifacts = { linux-x86_64 = ["cswd-v{version}-linux-x86_64", { upstream = "seaweedfs-cw-{version}-{patch_level}-linux-amd64.tar.gz", pin = "patches/seaweedfs.pin" }] }
"#;

    const PIN: &str = "# the bundle this release ships beside its own binary\nversion=4.51\npatch_level=\"cw2\"\n";

    fn write_pin(root: &Path, text: &str) {
        std::fs::create_dir_all(root.join("patches")).unwrap();
        std::fs::write(root.join("patches/seaweedfs.pin"), text).unwrap();
    }

    fn pinned() -> BinaryDecl {
        let tmp = tempfile::tempdir().unwrap();
        write_release(tmp.path(), &format!("schema = 1\n{PINNED}"));
        write_pin(tmp.path(), PIN);
        load(tmp.path()).unwrap().programs[0]
            .binary
            .clone()
            .unwrap()
    }

    #[test]
    fn an_upstream_name_takes_its_version_from_its_pin_file() {
        // `{version}` is the pin's version key, not the released version.
        let binary = pinned();
        assert_eq!(
            binary.artifact_names("linux-x86_64", "9.9.9"),
            Some(vec![
                "cswd-v9.9.9-linux-x86_64".to_owned(),
                "seaweedfs-cw-4.51-cw2-linux-amd64.tar.gz".to_owned(),
            ])
        );
        // Changing the pin changes the name: the pin file is the one source.
        let tmp = tempfile::tempdir().unwrap();
        write_release(tmp.path(), &format!("schema = 1\n{PINNED}"));
        write_pin(tmp.path(), "version=4.52\npatch_level=cw3\n");
        let binary = load(tmp.path()).unwrap().programs[0]
            .binary
            .clone()
            .unwrap();
        assert_eq!(
            binary.artifact_names("linux-x86_64", "9.9.9").unwrap()[1],
            "seaweedfs-cw-4.52-cw3-linux-amd64.tar.gz"
        );
        // An upstream entry without a pin is unchanged.
        let plain = "schema = 1\n[[program]]\nname = \"cswd\"\nkind = \"binary\"\nversion = \"Cargo.toml\"\nplatforms = [\"linux-x86_64\"]\nbuild = [\"true\"]\nartifacts = { linux-x86_64 = { upstream = \"seaweedfs-cw-4.51-cw2-linux-amd64.tar.gz\" } }\n";
        let binary = load_or_parse_plain(plain);
        assert_eq!(
            binary.artifact_names("linux-x86_64", "9.9.9"),
            Some(vec!["seaweedfs-cw-4.51-cw2-linux-amd64.tar.gz".to_owned()])
        );
    }

    fn load_or_parse_plain(text: &str) -> BinaryDecl {
        parse(text).unwrap().programs[0].binary.clone().unwrap()
    }

    #[test]
    fn a_pin_entry_read_as_data_is_refused_without_a_reader() {
        let error = parse(&format!("schema = 1\n{PINNED}"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("patches/seaweedfs.pin"), "{error}");
        // With a reader (the publisher's, at the released commit) the same table resolves.
        let release = parse_with(&format!("schema = 1\n{PINNED}"), &|pin| {
            assert_eq!(pin, "patches/seaweedfs.pin");
            Ok(Some(PIN.to_owned()))
        })
        .unwrap();
        let binary = release.programs[0].binary.as_ref().unwrap();
        assert_eq!(
            binary.artifact_names("linux-x86_64", "0.0.1").unwrap()[1],
            "seaweedfs-cw-4.51-cw2-linux-amd64.tar.gz"
        );
    }

    #[test]
    fn every_pin_refusal_names_the_file_and_the_key() {
        let load_with = |pin: Option<&str>, body: &str| -> String {
            let tmp = tempfile::tempdir().unwrap();
            write_release(tmp.path(), body);
            if let Some(text) = pin {
                write_pin(tmp.path(), text);
            }
            load(tmp.path()).unwrap_err().to_string()
        };
        let table = |artifacts: &str| {
            format!(
                "schema = 1\n[[program]]\nname = \"cswd\"\nkind = \"binary\"\nversion = \"Cargo.toml\"\nplatforms = [\"linux-x86_64\"]\nbuild = [\"true\"]\nartifacts = {{ linux-x86_64 = {artifacts} }}\n"
            )
        };
        // A `{key}` the pin file lacks.
        let error = load_with(
            Some(PIN),
            &table("{ upstream = \"seaweedfs-cw-{version}-{tier}-linux-amd64.tar.gz\", pin = \"patches/seaweedfs.pin\" }"),
        );
        assert!(
            error.contains("patches/seaweedfs.pin") && error.contains("tier"),
            "{error}"
        );
        // A pin that is missing.
        let error = load_with(
            None,
            &table("{ upstream = \"seaweedfs-cw-{version}-linux-amd64.tar.gz\", pin = \"patches/seaweedfs.pin\" }"),
        );
        assert!(
            error.contains("patches/seaweedfs.pin") && error.contains("missing"),
            "{error}"
        );
        // A pin that is absolute, and one that holds `..`.
        for pin in [
            "/etc/seaweedfs.pin",
            "../seaweedfs.pin",
            "patches/../seaweedfs.pin",
        ] {
            let error = load_with(
                Some(PIN),
                &table(&format!("{{ upstream = \"seaweedfs-cw-{{version}}-linux-amd64.tar.gz\", pin = \"{pin}\" }}")),
            );
            assert!(error.contains(pin), "{pin}: {error}");
        }
        // A `{` in an upstream name without `pin` (today's rule).
        let error = load_with(
            None,
            &table("{ upstream = \"seaweedfs-cw-{version}-linux-amd64.tar.gz\" }"),
        );
        assert!(
            error.contains("no pin") && error.contains("{version}"),
            "{error}"
        );
        // The entry table holds no key besides upstream and pin.
        for bad in [
            "{ upstream = \"x.tar.gz\", pin = \"patches/seaweedfs.pin\", extra = 1 }",
            "{ pin = \"patches/seaweedfs.pin\" }",
            "{ upstream = 1, pin = \"patches/seaweedfs.pin\" }",
        ] {
            let error = load_with(Some(PIN), &table(bad));
            assert!(error.contains("upstream"), "{bad}: {error}");
        }
        // A pin file line that is not key=value, and a key written twice.
        let error = load_with(
            Some("version 4.51\n"),
            &table("{ upstream = \"seaweedfs-cw-{version}-linux-amd64.tar.gz\", pin = \"patches/seaweedfs.pin\" }"),
        );
        assert!(
            error.contains("patches/seaweedfs.pin") && error.contains("version 4.51"),
            "{error}"
        );
        let error = load_with(
            Some("version=4.51\nversion=4.52\n"),
            &table("{ upstream = \"seaweedfs-cw-{version}-linux-amd64.tar.gz\", pin = \"patches/seaweedfs.pin\" }"),
        );
        assert!(error.contains("twice"), "{error}");
    }

    #[test]
    fn every_pinfile_bad_example_is_refused_through_load_with_the_parsers_message() {
        for (case, text, upstream) in pinfile::BAD_EXAMPLES {
            // The parser's own verdict first (parse, then resolve), so the message below can be compared to it.
            let parser_message = pinfile::parse("patches/seaweedfs.pin", text)
                .and_then(|pin| pin.resolve(upstream).map(|_| ()))
                .unwrap_err()
                .to_string();
            let tmp = tempfile::tempdir().unwrap();
            write_release(
                tmp.path(),
                &format!(
                    "schema = 1\n[[program]]\nname = \"cswd\"\nkind = \"binary\"\nversion = \"Cargo.toml\"\nplatforms = [\"linux-x86_64\"]\nbuild = [\"true\"]\nartifacts = {{ linux-x86_64 = [{{ upstream = {:?}, pin = \"patches/seaweedfs.pin\" }}] }}\n",
                    upstream
                ),
            );
            write_pin(tmp.path(), text);
            let error = load(tmp.path()).unwrap_err().to_string();
            assert!(
                error.contains(&parser_message),
                "{case}: load said {error:?}, the parser said {parser_message:?}"
            );
        }
        let (text, upstream) = pinfile::GOOD_EXAMPLE;
        let tmp = tempfile::tempdir().unwrap();
        write_release(
            tmp.path(),
            &format!(
                "schema = 1\n[[program]]\nname = \"cswd\"\nkind = \"binary\"\nversion = \"Cargo.toml\"\nplatforms = [\"linux-x86_64\"]\nbuild = [\"true\"]\nartifacts = {{ linux-x86_64 = [{{ upstream = {:?}, pin = \"patches/seaweedfs.pin\" }}] }}\n",
                upstream
            ),
        );
        write_pin(tmp.path(), text);
        let binary = load(tmp.path()).unwrap().programs[0]
            .binary
            .clone()
            .unwrap();
        assert_eq!(
            binary.artifact_names("linux-x86_64", "9.9.9"),
            Some(vec!["seaweedfs-cw-4.51-cw2-linux-amd64.tar.gz".to_owned()])
        );
    }
}
