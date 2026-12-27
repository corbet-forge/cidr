//! `cidr release`: the release flow every repository shares.
//!
//! One release is the work of steps on a forge's runners. A step that runs the repository's own code holds no token; a
//! step that talks to the forge is cidr's own code:
//!
//! ```text
//! preflight (token)
//! build --out DIR            (NO token: the program's build command, allowlisted environment)
//! upload --from DIR          (token: checks the sums of DIR, makes the draft build-<commit>, uploads, resumes)
//! leg fetch <os>             (token: the draft's files to DIR/in)
//! leg run <os>               (NO token: the leg command; it reads DIR/in and leaves its files in DIR/out)
//! leg put <os>               (token: DIR/out into the draft, then the leg's marker leg-<os>.done)
//! stage --work DIR           (token: every declared leg delivered? the draft downloaded)
//! seal --work DIR            (NO token: the seal command on the download)
//! promote --work DIR         (token: manifests, SHA256SUMS last, the draft renamed to the public tag, then the status
//!                             `release-sums` on the commit: the digest of the SHA256SUMS, written once, see [`binding`])
//! ```
//!
//! * The token exists only in the steps that run cidr's own code. A child of the same user can read its parent's initial
//!   environment, so the steps that run repository code refuse to start while a token is set
//!   ([`forge::require_tokenless`]) and give their command an allowlisted environment ([`flow::allowed_environment`]).
//!   The checkout must not keep the job's credential either (`persist-credentials: false`).
//! * Promotion is refused until every declared leg has left its marker in the draft.
//! * The version is read from the repository's version file, the platform set follows from it ([`version`]), and nothing
//!   else is a knob. The declaration is a `binary` program of `.ci/release.toml` ([`crate::decl::BinaryDecl`]).

pub mod binding;
pub mod changes;
pub mod channels;
pub mod flow;
pub mod forge;
mod glob;
pub mod inputs;
mod lock;
pub mod musl;
mod paths;
pub mod record;
pub mod security;
pub mod settle;
pub mod tiers;
pub mod version;

use crate::decl::{ArtifactEntry, BinaryDecl, Build};
use crate::{Error, Result};
pub use cidf::draft::{plain_asset_name, SUMS};

/// What a release program is made of.
pub type Config = BinaryDecl;

/// The only platform every release holds.
pub const BASE_PLATFORM: &str = "linux-x86_64";
/// The legs a release can have, in the order they run.
pub const LEGS: [&str; 2] = ["windows", "macos"];
/// The draft of a commit is `build-<commit>`; the public release is `v<version>`.
pub const DRAFT_PREFIX: &str = "build-";

fn refused(message: impl Into<String>) -> Error {
    Error::Refused(message.into())
}

/// The channels a release can go to besides the forge.
pub const CHANNELS: [&str; 11] = [
    "crates", "npm", "pypi", "jsr", "aur", "homebrew", "scoop", "typst", "deb", "generic", "image",
];

/// The name of the machine-readable record of a release, written by `promote` into the release.
pub const RECORD: &str = "release-record.json";
/// The draft-only file a library build leaves beside its packages: the toolchain that built them. `promote` reads it
/// into the record and deletes it from the draft before the sums, like a scratch file; it is never an asset.
pub const TOOLCHAIN_FILE: &str = "toolchain.json";

/// The asset a platform's template names for `version`.
pub fn artifact_name(template: &str, version: &str) -> String {
    template.replace("{version}", version)
}

/// The file an `artifacts` entry names for `version` (an upstream bundle keeps its resolved name: the pin file it
/// named, if any, was read and its placeholders filled when the table was read, see [`crate::decl`]).
pub fn entry_name(entry: &ArtifactEntry, version: &str) -> String {
    match entry {
        ArtifactEntry::Own(template) => artifact_name(template, version),
        ArtifactEntry::Upstream { name, .. } => name.clone(),
    }
}

/// A declared command is checked as every command is. A built-in takes a `Cargo.toml`, `linux-x86_64` alone and one own
/// file of it; `[program.cargo]` belongs to a built-in.
fn check_build(config: &Config) -> Result<()> {
    let name = &config.name;
    let refuse = |why: &str| {
        Err(refused(format!(
            "program {name}: build = \"cargo-musl\" {why}"
        )))
    };
    match &config.build {
        // Only the reader sets it, for an `image` program; that program's own rules are `crate::image::validate`.
        Build::Image => Ok(()),
        Build::Command(argv) => {
            if config.cargo.is_some() {
                return Err(refused(format!(
                    "program {name}: [program.cargo] goes with a built-in build, not with a command"
                )));
            }
            crate::decl::check_argv(argv, "build", name)
        }
        Build::CargoMusl => {
            if !config.version.ends_with("Cargo.toml") {
                return refuse("builds the manifest `version` names: it must be a Cargo.toml");
            }
            if config
                .declared_platforms()
                .iter()
                .any(|platform| platform != musl::PLATFORM)
            {
                return refuse("builds linux-x86_64 only for now");
            }
            let entries = config.artifacts.get(musl::PLATFORM);
            if !matches!(entries.map(Vec::as_slice), Some([ArtifactEntry::Own(_)])) {
                return refuse("makes one file: artifacts.linux-x86_64 names one, of its own");
            }
            let cargo = config.cargo.clone().unwrap_or_default();
            let plain = |word: &str| {
                !word.is_empty()
                    && !word.starts_with('-')
                    && word
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"_-+./".contains(&byte))
            };
            if cargo
                .package
                .iter()
                .chain(&cargo.features)
                .any(|word| !plain(word))
            {
                return refuse("takes plain package and feature names in [program.cargo]");
            }
            Ok(())
        }
    }
}

/// The product names that would make a leg's name ambiguous.
const RESERVED_PRODUCTS: [&str; 3] = ["promote", "windows", "macos"];

/// The shape of a product name: words of lowercase letters and digits joined by single hyphens, starting with a letter.
pub fn product_shape(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_lowercase())
        && name.split('-').all(|word| {
            !word.is_empty()
                && word
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// A product's tag `<product>-v<version>` cut into the product and what follows it (`v<version>...`), at the LAST `-v`
/// followed by a digit: a product may hold hyphens (`git-lfs`) and may itself end in `-v1`. `None` when there is no such
/// cut or what stands before it has not the shape of a product name. What follows is the caller's to judge.
pub fn split_public_tag(tag: &str) -> Option<(&str, &str)> {
    let at = tag
        .as_bytes()
        .windows(3)
        .rposition(|w| w[0] == b'-' && w[1] == b'v' && w[2].is_ascii_digit())?;
    let (product, rest) = (&tag[..at], &tag[at + 1..]);
    product_shape(product).then_some((product, rest))
}

/// A product name: [`product_shape`], short enough, and not a word of the release's steps.
pub fn plain_product(name: &str) -> bool {
    name.len() <= 24 && product_shape(name) && !RESERVED_PRODUCTS.contains(&name)
}

/// What one version of one program releases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub version: version::Version,
    pub class: version::Class,
    /// The platforms this release holds.
    pub platforms: Vec<String>,
    /// The legs this release runs, in order.
    pub legs: Vec<&'static str>,
}

pub(crate) fn os_of(platform: &str) -> &str {
    platform.split('-').next().unwrap_or("")
}

fn plain_platform(platform: &str) -> bool {
    let mut parts = platform.splitn(2, '-');
    let (os, arch) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    ["linux", "freebsd", "windows", "macos"].contains(&os)
        && !arch.is_empty()
        && arch
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// The declaration's own rules.
pub fn validate(config: &Config) -> Result<()> {
    // A library is validated by the rules below with its empty platforms and no artifacts; its channels and
    // packages carry the extra library rules ([`validate_library`]).
    if config.kind != "binary" {
        return Err(refused(format!(
            "program {} has kind {}, not binary",
            config.name, config.kind
        )));
    }
    let name = &config.name;
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        || name.starts_with('.')
    {
        return Err(refused(format!(
            "{name:?} is not a program name (letters, digits, `.`, `_` and `-`)"
        )));
    }
    version::check_file(&config.version)?;
    inputs::check_declared(&config.inputs, name)?;
    check_build(config)?;
    if let Some(seal) = &config.seal {
        crate::decl::check_argv(seal, "seal", name)?;
    }
    for (os, argv) in &config.legs {
        crate::decl::check_argv(argv, &format!("legs.{os}"), name)?;
    }
    if config.seal.is_none() != config.manifests.is_empty() {
        return Err(refused(format!(
            "program {name}: seal and manifests go together: seal derives the manifests, and the manifests are what seal may replace"
        )));
    }
    for manifest in &config.manifests {
        if !plain_asset_name(manifest) || manifest == SUMS || manifest == RECORD {
            return Err(refused(format!(
                "program {name}: manifests: {manifest:?} is not a plain asset name (and {SUMS} is written by cidr)"
            )));
        }
    }
    if config.receipts.is_empty() != config.receipt_identity.is_empty() {
        return Err(refused(format!(
            "program {name}: receipts and receipt_identity go together: the receipts to compare and the keys that name their content"
        )));
    }
    for glob in &config.receipts {
        if glob.is_empty() || glob.contains('/') {
            return Err(refused(format!(
                "program {name}: receipts: {glob:?} is not a glob over plain asset names"
            )));
        }
    }
    for glob in &config.scratch {
        if glob.is_empty() || glob.contains('/') {
            return Err(refused(format!(
                "program {name}: scratch: {glob:?} is not a glob over plain asset names"
            )));
        }
        for held in config
            .manifests
            .iter()
            .map(String::as_str)
            .chain([SUMS, RECORD])
        {
            if config.is_scratch(held) {
                return Err(refused(format!(
                    "program {name}: scratch: {glob:?} matches {held:?}, which is a manifest or {SUMS} and ships"
                )));
            }
        }
    }
    if !config.supported.is_empty() && !config.platforms.is_empty() {
        return Err(refused(format!(
            "program {name} declares platforms or supported, not both: supported is the tiered form"
        )));
    }
    let all = config.declared_platforms();
    if all.is_empty() && config.has_platforms() {
        return Err(refused(format!(
            "program {name} declares no platform (platforms or supported)"
        )));
    }
    if config.supported.is_empty()
        && config.has_platforms()
        && !all.iter().any(|p| p == BASE_PLATFORM)
    {
        return Err(refused(format!(
            "program {name}: platforms must list {BASE_PLATFORM}: every release holds it"
        )));
    }
    let mut seen = Vec::new();
    for platform in &all {
        if !plain_platform(platform) || seen.contains(&platform) {
            return Err(refused(format!(
                "program {name}: platforms: {platform:?} is not a platform (<linux|freebsd|windows|macos>-<arch>) or is listed twice"
            )));
        }
        seen.push(platform);
    }
    for leg in config.legs.keys() {
        if !LEGS.contains(&leg.as_str()) {
            return Err(refused(format!(
                "program {name}: legs: {leg:?} is not a leg (windows or macos)"
            )));
        }
    }
    for os in LEGS {
        let platforms = all.iter().any(|p| os_of(p) == os);
        match (platforms, config.legs.get(os)) {
            (true, None) => {
                return Err(refused(format!(
                    "program {name}: platforms holds a {os} platform: legs.{os} names the command that tests it on the {os} label"
                )))
            }
            (false, Some(_)) => {
                return Err(refused(format!(
                    "program {name}: legs.{os} is declared but no platform of {os} is listed"
                )))
            }
            _ => {}
        }
    }
    if let Some(notes) = &config.notes {
        version::check_relative(notes)?;
    }
    validate_artifacts(config, &all)?;
    validate_channels(config)?;
    Ok(())
}

/// The library rules: the synthesized declaration must hold no platform machinery and every channel that takes a
/// file must name one; only what already goes without a package (`forge`, `typst`) may stand without one.
pub fn validate_library(config: &Config) -> Result<()> {
    let name = &config.name;
    if !config.library {
        return Err(refused(format!("program {name} is not a library program")));
    }
    if !config.platforms.is_empty()
        || !config.supported.is_empty()
        || !config.artifacts.is_empty()
        || !config.legs.is_empty()
        || config.seal.is_some()
        || !config.manifests.is_empty()
        || config.homebrew.is_some()
        || config.scoop.is_some()
    {
        return Err(refused(format!(
            "library program {name}: platforms, supported, artifacts, legs, seal, manifests, homebrew and scoop are refused: a library has no platforms, its only files are its packages"
        )));
    }
    if config.packages.is_empty() {
        return Err(refused(format!(
            "library program {name} declares no packages: packages names the files its build leaves for the registries and the forge release"
        )));
    }
    validate(config)?;
    // Every channel that takes its bytes from a package file needs one, jsr like the others; a channel that already
    // goes without a package (forge, typst) needs none.
    for channel in &config.channels {
        let needs = !matches!(channel.as_str(), "forge" | "typst");
        if needs && !config.packages.iter().any(|p| &p.registry == channel) {
            return Err(refused(format!(
                "library program {name}: channels names {channel} and no package is declared for it: a channel with no package is refused; add a package line like `{{ registry = \"{channel}\", name = ..., file = ... }}` to `packages`"
            )));
        }
    }
    Ok(())
}

/// The channels a program asks for: known names, each with what it needs declared.
fn validate_channels(config: &Config) -> Result<()> {
    let name = &config.name;
    let mut seen: Vec<&str> = Vec::new();
    for channel in &config.channels {
        if channel != "forge" && !CHANNELS.contains(&channel.as_str()) {
            return Err(refused(format!(
                "program {name}: channels names {channel:?}, which is not a channel (forge, {})",
                CHANNELS.join(", ")
            )));
        }
        if seen.contains(&channel.as_str()) {
            return Err(refused(format!(
                "program {name}: channels names {channel} twice"
            )));
        }
        seen.push(channel);
    }
    // An image is all an image program releases, and nothing else can fill the registry of images.
    let image_alone = config.channels == ["image"];
    if config.image.is_some() != image_alone || (!image_alone && seen.contains(&"image")) {
        return Err(refused(format!(
            "program {name}: the channel image belongs to an image program (kind = \"image\"), and it is that program's only one"
        )));
    }
    if config.channels.iter().any(|c| c == "homebrew") && config.homebrew.is_none() {
        return Err(refused(format!(
            "program {name}: channels names homebrew and the program declares no [homebrew]"
        )));
    }
    if config.channels.iter().any(|c| c == "scoop") && config.scoop.is_none() {
        return Err(refused(format!(
            "program {name}: channels names scoop and the program declares no [scoop]"
        )));
    }
    validate_packages(config)
}

/// The registries whose package a build leaves as a file (the channels that take their bytes from the spool).
pub const PACKAGE_CHANNELS: [&str; 5] = ["crates", "npm", "pypi", "jsr", "aur"];

/// The file of a package with the version put in (`{version}` -> the version).
pub fn package_file(template: &str, version: &str) -> String {
    template.replace("{version}", version)
}

/// The packages a program declares: for a package channel it asks for, plain names, and nothing twice.
fn validate_packages(config: &Config) -> Result<()> {
    let name = &config.name;
    let mut seen: Vec<(&str, &str, &str)> = Vec::new();
    for package in &config.packages {
        let registry = package.registry.as_str();
        // `forge` is no registry: a library attaches the file to its forge release and publishes it nowhere. It
        // needs no `forge` in channels (the forge release always exists), and it has no registry name to name, so
        // a `name` on it is refused rather than silently ignored.
        if registry == "forge" {
            if !config.library {
                return Err(refused(format!(
                    "program {name}: packages names a forge package, but only a library program attaches a file to the forge release only"
                )));
            }
            if !package.name.is_empty() {
                return Err(refused(format!(
                    "program {name}: the forge package {:?} names a registry name, but a forge package has no registry name: omit name",
                    package.name
                )));
            }
        } else {
            if !PACKAGE_CHANNELS.contains(&registry) {
                return Err(refused(format!(
                    "program {name}: packages names the registry {registry:?}, which takes no package file ({})",
                    PACKAGE_CHANNELS.join(", ")
                )));
            }
            if !config.channels.iter().any(|c| c == registry) {
                return Err(refused(format!(
                    "program {name}: packages names a {registry} package and channels does not name {registry}"
                )));
            }
            let plain_name = !package.name.is_empty()
                && package.name.len() <= 214
                && package
                    .name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-@/+".contains(&b));
            if !plain_name {
                return Err(refused(format!(
                    "program {name}: {:?} is not a package name",
                    package.name
                )));
            }
        }
        for file in std::iter::once(&package.file).chain(package.srcinfo.as_ref()) {
            // The version stands for a plain version in a plain name.
            if !plain_asset_name(&package_file(file, "0.0.0")) {
                return Err(refused(format!(
                    "program {name}: the package file {file:?} is not a plain asset name"
                )));
            }
        }
        match (registry, &package.srcinfo) {
            ("aur", None) => {
                return Err(refused(format!(
                    "program {name}: the aur package {} names no srcinfo file",
                    package.name
                )))
            }
            ("aur", Some(_)) | (_, None) => {}
            (_, Some(_)) => {
                return Err(refused(format!(
                    "program {name}: only an aur package has a srcinfo file ({registry} {})",
                    package.name
                )))
            }
        }
        let key = (registry, package.name.as_str(), package.file.as_str());
        if seen.contains(&key) {
            return Err(refused(format!(
                "program {name}: packages names the {registry} package {} twice",
                package.name
            )));
        }
        seen.push(key);
    }
    Ok(())
}

/// Every declared platform has the assets a user installs there, under names nothing else in the release can have.
fn validate_artifacts(config: &Config, platforms: &[String]) -> Result<()> {
    let name = &config.name;
    for platform in platforms {
        if !config.artifacts.contains_key(platform) {
            return Err(refused(format!(
                "program {name}: artifacts names no asset for the platform {platform}: every declared platform has the file a user installs there"
            )));
        }
    }
    let mut seen: Vec<String> = Vec::new();
    for (platform, entries) in &config.artifacts {
        if !platforms.contains(platform) {
            return Err(refused(format!(
                "program {name}: artifacts names {platform}, which is not a declared platform"
            )));
        }
        if entries.is_empty() {
            return Err(refused(format!(
                "program {name}: artifacts.{platform} is an empty list: every declared platform has at least one entry"
            )));
        }
        for entry in entries {
            let template = entry.template();
            match entry {
                ArtifactEntry::Own(template) => {
                    if !template.contains("{version}") {
                        return Err(refused(format!(
                            "program {name}: artifacts.{platform}: {template:?} must hold {{version}}: an own file name carries the released version (a pinned upstream bundle is {{ upstream = \"<name>\" }})"
                        )));
                    }
                    let rest = template.replace("{version}", "");
                    if rest.contains(['{', '}']) {
                        return Err(refused(format!(
                            "program {name}: artifacts.{platform}: {template:?} may hold {{version}} and no other placeholder"
                        )));
                    }
                }
                ArtifactEntry::Upstream { name: template, .. } => {
                    // The reader resolves a pinned name before validation runs, so a `{` still here is a table
                    // built without the reader (as in tests): today's refusal. A resolved name holds no `{` and
                    // reaches the plain-name check below as any other file.
                    if template.contains('{') {
                        return Err(refused(format!(
                            "program {name}: artifacts.{platform}: the upstream name {template:?} holds a placeholder but names no pin: an upstream entry without pin holds no placeholder"
                        )));
                    }
                }
            }
            let file = entry_name(entry, "0.0.0");
            if !plain_asset_name(&file) || file == SUMS || file == RECORD || flow::is_marker(&file)
            {
                return Err(refused(format!(
                    "program {name}: artifacts.{platform}: {template:?} is not a plain asset name cidr does not keep for itself"
                )));
            }
            if seen.contains(&file) {
                return Err(refused(format!(
                    "program {name}: artifacts.{platform}: {template:?} names the same asset as another entry"
                )));
            }
            seen.push(file);
        }
    }
    let plain = |value: &str| {
        !value.is_empty()
            && !value.starts_with(['.', '-'])
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-+@".contains(&b))
    };
    let holds = |os: &[&str]| {
        platforms
            .iter()
            .any(|platform| os.contains(&os_of(platform)))
    };
    if let Some(brew) = &config.homebrew {
        if !holds(&["linux", "macos"]) {
            return Err(refused(format!(
                "program {name}: [homebrew] needs a linux or macos platform"
            )));
        }
        for (key, value) in [("formula", &brew.formula), ("binary", &brew.binary)] {
            if value.as_deref().is_some_and(|value| !plain(value)) {
                return Err(refused(format!(
                    "program {name}: homebrew.{key} is not a plain name"
                )));
            }
        }
        // Each argument goes into a string `brew test` runs through a shell: letters, digits and `._=:/+-` only.
        if brew.test_args.iter().any(|arg| {
            arg.is_empty()
                || !arg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._=:/+-".contains(&b))
        }) {
            return Err(refused(format!(
                "program {name}: homebrew.test_args may hold only letters, digits and ._=:/+- in each argument (the test runs through a shell)"
            )));
        }
        for (key, value) in [
            ("description", &brew.description),
            ("homepage", &brew.homepage),
            ("license", &brew.license),
        ] {
            channels::check_text(name, "homebrew", key, value)?;
        }
    }
    if let Some(scoop) = &config.scoop {
        if !holds(&["windows"]) {
            return Err(refused(format!(
                "program {name}: [scoop] needs a windows platform"
            )));
        }
        // Scoop app names: lowercase letters, digits, `-`, `_` and `.`.
        if scoop.binary.as_deref().is_some_and(|value| {
            value.starts_with(['.', '-'])
                || value.is_empty()
                || !value
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
        }) {
            return Err(refused(format!(
                "program {name}: scoop.binary is not a plain name"
            )));
        }
        for (key, value) in [
            ("description", &scoop.description),
            ("homepage", &scoop.homepage),
            ("license", &scoop.license),
        ] {
            channels::check_text(name, "scoop", key, value)?;
        }
    }
    Ok(())
}

impl Config {
    /// The files `platform` holds for `version`, in declaration order (own entries with the version put in, upstream
    /// entries under their pinned name).
    pub fn artifact_names(&self, platform: &str, version: &str) -> Option<Vec<String>> {
        let entries = self.artifacts.get(platform)?;
        Some(
            entries
                .iter()
                .map(|entry| entry_name(entry, version))
                .collect(),
        )
    }

    /// Whether any entry of `platform` is an upstream bundle.
    pub fn platform_has_upstream(&self, platform: &str) -> bool {
        self.artifacts
            .get(platform)
            .is_some_and(|entries| entries.iter().any(ArtifactEntry::is_upstream))
    }

    /// The number of own (non-upstream) entries of `platform`.
    pub fn own_artifact_count(&self, platform: &str) -> usize {
        self.artifacts.get(platform).map_or(0, |entries| {
            entries.iter().filter(|e| !e.is_upstream()).count()
        })
    }

    /// The names of the own entries of `platform` for `version` (upstream bundles excluded).
    pub fn own_artifact_names(&self, platform: &str, version: &str) -> Vec<String> {
        self.artifacts
            .get(platform)
            .map_or_else(Vec::new, |entries| {
                entries
                    .iter()
                    .filter(|e| !e.is_upstream())
                    .map(|entry| entry_name(entry, version))
                    .collect()
            })
    }

    /// The prefix of the draft tag: `build-<commit>` or, for a product, `build-<product>-<commit>`.
    pub fn draft_prefix(&self) -> String {
        match &self.product {
            None => DRAFT_PREFIX.to_owned(),
            Some(product) => format!("{DRAFT_PREFIX}{product}-"),
        }
    }

    /// The tag of the public release: `v<version>` or, for a product, `<product>-v<version>`.
    pub fn public_tag(&self, version: &dyn std::fmt::Display) -> String {
        match &self.product {
            None => format!("v{version}"),
            Some(product) => format!("{product}-v{version}"),
        }
    }

    /// Every platform a full release can hold: `platforms`, or `supported` mapped to the platform vocabulary.
    pub fn declared_platforms(&self) -> Vec<String> {
        if self.supported.is_empty() {
            self.platforms.clone()
        } else {
            self.supported
                .iter()
                .map(|id| tiers::to_platform(id))
                .collect()
        }
    }

    /// Whether `name` is a draft-only asset.
    pub fn is_scratch(&self, name: &str) -> bool {
        self.scratch
            .iter()
            .any(|pattern| glob::glob_match(pattern, name))
    }

    /// Whether `name` is a receipt.
    pub fn is_receipt(&self, name: &str) -> bool {
        self.receipts
            .iter()
            .any(|pattern| glob::glob_match(pattern, name))
    }

    /// What `version` releases. A program with `supported` follows the release-platforms catalog (`tiers`); one with
    /// `platforms` keeps the older rule (a patch is `linux-x86_64` alone, every other version all platforms).
    pub fn plan(&self, version: version::Version, tiers: Option<&tiers::Tiers>) -> Result<Plan> {
        // A library and an image hold no platform and run no leg: one build, its files are the release.
        if !self.has_platforms() {
            return Ok(Plan {
                class: version.class(),
                version,
                platforms: Vec::new(),
                legs: Vec::new(),
            });
        }
        let platforms = if !self.supported.is_empty() {
            let tiers = tiers.ok_or_else(|| {
                refused("a program that declares `supported` needs the release-platforms catalog")
            })?;
            tiers.select(version.class(), &self.declared_platforms())
        } else if version.full_set() {
            self.platforms.clone()
        } else {
            vec![BASE_PLATFORM.to_owned()]
        };
        let legs = LEGS
            .into_iter()
            .filter(|os| platforms.iter().any(|p| os_of(p) == *os))
            .collect();
        Ok(Plan {
            class: version.class(),
            version,
            platforms,
            legs,
        })
    }

    /// [`Config::plan`] with the catalog loaded when the program needs it.
    pub fn plan_here(&self, version: version::Version) -> Result<Plan> {
        let tiers = if self.supported.is_empty() {
            None
        } else {
            Some(tiers::Tiers::from_env()?)
        };
        self.plan(version, tiers.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A program as the tests declare it; `artifacts` is made from the platforms unless the text names it.
    fn config(extra: &str) -> Config {
        let text = format!(
            "name = \"prog\"\nkind = \"binary\"\nversion = \"Cargo.toml\"\nbuild = [\"b\"]\n{extra}"
        );
        let mut value: toml::Value = toml::from_str(&text).unwrap();
        let table = value.as_table_mut().unwrap();
        if !table.contains_key("artifacts") {
            let listed = |key: &str| -> Vec<String> {
                table
                    .get(key)
                    .and_then(toml::Value::as_array)
                    .map(|list| {
                        list.iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default()
            };
            let mut platforms = listed("platforms");
            platforms.extend(listed("supported").iter().map(|id| tiers::to_platform(id)));
            let artifacts: toml::map::Map<String, toml::Value> = platforms
                .into_iter()
                .map(|p| {
                    (
                        p.clone(),
                        toml::Value::String(format!("prog-v{{version}}-{p}")),
                    )
                })
                .collect();
            table.insert("artifacts".into(), toml::Value::Table(artifacts));
        }
        value.try_into().unwrap()
    }

    const FULL: &str = "platforms = [\"linux-x86_64\", \"linux-aarch64\", \"macos-x86_64\", \"macos-arm64\", \"windows-x86_64\"]\n\
        legs = { windows = [\"w\"], macos = [\"m\"] }\n";

    fn binary() -> Config {
        config(FULL)
    }

    #[test]
    fn a_patch_holds_linux_alone_and_runs_no_leg() {
        let config = binary();
        let plan = config
            .plan(version::Version::parse("0.1.1").unwrap(), None)
            .unwrap();
        assert_eq!(plan.platforms, vec![BASE_PLATFORM]);
        assert!(plan.legs.is_empty());
        assert_eq!(plan.class, version::Class::Patch);
    }

    #[test]
    fn a_minor_and_a_major_hold_every_platform_and_both_legs() {
        let config = binary();
        for text in ["0.1.0", "1.0.0", "3.2.0"] {
            let plan = config
                .plan(version::Version::parse(text).unwrap(), None)
                .unwrap();
            assert_eq!(plan.platforms.len(), 5, "{text}");
            assert_eq!(plan.legs, vec!["windows", "macos"], "{text}");
        }
    }

    #[test]
    fn a_product_names_its_draft_and_its_public_tag() {
        let mut cli = binary();
        assert_eq!(cli.draft_prefix(), "build-");
        assert_eq!(cli.public_tag(&"0.3.0"), "v0.3.0");
        cli.product = Some("cli".into());
        assert_eq!(cli.draft_prefix(), "build-cli-");
        assert_eq!(cli.public_tag(&"0.3.0"), "cli-v0.3.0");
        assert!(!plain_product("windows") && !plain_product("Cli") && plain_product("cli2"));
        assert!(!plain_product("promote") && !plain_product("macos") && !plain_product("2cli"));
        assert!(plain_product("cdct-tray") && plain_product("git-lfs"));
        for bad in [
            "cdct-",
            "-tray",
            "cdct--tray",
            "cdct_tray",
            "2-cli",
            "../x",
            "a/b",
            "a..b",
            "",
        ] {
            assert!(!plain_product(bad), "{bad}");
        }
    }

    #[test]
    fn a_tag_is_cut_at_its_last_version_and_only_after_a_product_name() {
        for (tag, product, rest) in [
            ("tray-v1.2.3-rc.1", "tray", "v1.2.3-rc.1"),
            ("cdct-tray-v1.0.0", "cdct-tray", "v1.0.0"),
            ("git-lfs-v3.8.1", "git-lfs", "v3.8.1"),
            ("a-v1-v2.0.0", "a-v1", "v2.0.0"),
            ("a-b-v1.0.0", "a-b", "v1.0.0"),
        ] {
            assert_eq!(split_public_tag(tag), Some((product, rest)), "{tag}");
        }
        for tag in [
            "-v1.0.0",
            "v1.0.0",
            "tray-v",
            "tray-v-1.0.0",
            "a-v1.0.0-v2.0.0",
            "../x-v1.0.0",
            "a/b-v1.0.0",
            "a..b-v1.0.0",
            "a--b-v1.0.0",
        ] {
            assert_eq!(split_public_tag(tag), None, "{tag}");
        }
    }

    #[test]
    fn a_tiered_program_follows_the_catalog() {
        let tiers = tiers::Tiers::parse(
            "schema = 1\n[tier.vip]\nreleases = [\"patch\", \"minor\", \"major\"]\nplatforms = [\"linux-x64\", \"macos-arm64\"]\n[tier.major]\nreleases = [\"minor\", \"major\"]\nplatforms = [\"windows-x64\"]\n",
        )
        .unwrap();
        let c = config("supported = [\"linux-x64\", \"macos-arm64\", \"windows-x64\"]\nlegs = { windows = [\"w\"], macos = [\"m\"] }\n");
        let patch = c
            .plan(version::Version::parse("0.2.1").unwrap(), Some(&tiers))
            .unwrap();
        assert_eq!(patch.platforms, vec!["linux-x86_64", "macos-arm64"]);
        assert_eq!(patch.legs, vec!["macos"]);
        let minor = c
            .plan(version::Version::parse("0.3.0").unwrap(), Some(&tiers))
            .unwrap();
        assert_eq!(minor.legs, vec!["windows", "macos"]);
        assert!(c
            .plan(version::Version::parse("0.3.0").unwrap(), None)
            .is_err());
        validate(&c).unwrap();
    }

    #[test]
    fn a_tiered_program_without_a_platform_of_the_level_releases_its_highest_tier() {
        let tiers = tiers::Tiers::parse(
            "schema = 1\n[tier.vip]\nreleases = [\"patch\", \"minor\", \"major\"]\nplatforms = [\"linux-x64\"]\n[tier.major]\nreleases = [\"major\"]\nplatforms = [\"macos-arm64\"]\n[tier.minor]\nreleases = [\"major\"]\n",
        )
        .unwrap();
        let plan = |config: &Config, version: &str| {
            config
                .plan(version::Version::parse(version).unwrap(), Some(&tiers))
                .unwrap()
        };
        let freebsd = config("supported = [\"freebsd-aarch64\"]\n");
        for version in ["0.2.1", "0.3.0", "1.0.0"] {
            let plan = plan(&freebsd, version);
            assert_eq!(plan.platforms, vec!["freebsd-aarch64"], "{version}");
            assert!(plan.legs.is_empty(), "{version}");
        }
        // The leg follows the selection: macOS stands higher than the unlisted platform, so it alone is built.
        let both = config(
            "supported = [\"freebsd-aarch64\", \"macos-arm64\"]\nlegs = { macos = [\"m\"] }\n",
        );
        for version in ["0.2.1", "0.3.0"] {
            let plan = plan(&both, version);
            assert_eq!(plan.platforms, vec!["macos-arm64"], "{version}");
            assert_eq!(plan.legs, vec!["macos"], "{version}");
        }
        assert_eq!(plan(&both, "1.0.0").platforms.len(), 2);
    }

    #[test]
    fn unknown_keys_are_refused() {
        assert!(toml::from_str::<Config>(
            "name = \"p\"\nkind = \"binary\"\nversion = \"Cargo.toml\"\nbuild = [\"b\"]\nartifacts = {}\nknob = 1\n"
        )
        .is_err());
        // The build command is the program's own: a declaration without one is refused too.
        assert!(toml::from_str::<Config>(
            "name = \"p\"\nkind = \"binary\"\nversion = \"Cargo.toml\"\n"
        )
        .is_err());
    }

    #[test]
    fn receipts_and_their_identity_keys_go_together() {
        let ok = config(&format!(
            "{FULL}receipts = [\"*.receipt.json\"]\nreceipt_identity = [\"source\"]\n"
        ));
        assert!(ok.is_receipt("cv-windows.receipt.json"));
        assert!(!ok.is_receipt("manifest.json"));
        validate(&ok).unwrap();
        let alone = config(&format!("{FULL}receipts = [\"*.json\"]\n"));
        assert!(validate(&alone)
            .unwrap_err()
            .to_string()
            .contains("go together"));
        let keys_alone = config(&format!("{FULL}receipt_identity = [\"source\"]\n"));
        assert!(validate(&keys_alone).is_err());
    }

    #[test]
    fn scratch_globs_parse_and_match_plain_names() {
        let c = config(&format!("{FULL}scratch = [\"macos-tests-*\"]\n"));
        assert!(c.is_scratch("macos-tests-x86_64.tar.gz"));
        assert!(!c.is_scratch("prog-macos-x86_64"));
        validate(&c).unwrap();
    }

    #[test]
    fn a_scratch_glob_may_not_match_a_manifest_or_the_sums() {
        let text = |scratch: &str| {
            config(&format!(
                "{FULL}seal = [\"s\"]\nmanifests = [\"m.json\"]\nscratch = [{scratch}]\n"
            ))
        };
        for bad in ["\"m.*\"", "\"SHA256*\"", "\"*\"", "\"a/b\""] {
            assert!(validate(&text(bad)).is_err(), "{bad}");
        }
        assert!(validate(&text("\"tests-*\"")).is_ok());
    }

    #[test]
    fn seal_and_manifests_go_together() {
        assert!(validate(&config(&format!("{FULL}seal = [\"s\"]\n"))).is_err());
        assert!(validate(&config(&format!("{FULL}manifests = [\"m.json\"]\n"))).is_err());
        assert!(validate(&config(&format!(
            "{FULL}seal = [\"s\"]\nmanifests = [\"m.json\"]\n"
        )))
        .is_ok());
        for bad in ["SHA256SUMS", ".hidden", "a/b"] {
            let c = config(&format!("{FULL}seal = [\"s\"]\nmanifests = [\"{bad}\"]\n"));
            assert!(validate(&c).is_err(), "{bad}");
        }
    }

    #[test]
    fn platforms_and_legs_must_agree() {
        assert!(validate(&binary()).is_ok());
        // a platform without its leg, a leg without its platform
        let no_leg = config("platforms = [\"linux-x86_64\", \"macos-arm64\"]\n");
        assert!(validate(&no_leg)
            .unwrap_err()
            .to_string()
            .contains("legs.macos"));
        let stray = config("platforms = [\"linux-x86_64\"]\nlegs = { macos = [\"m\"] }\n");
        assert!(validate(&stray)
            .unwrap_err()
            .to_string()
            .contains("no platform of macos"));
        // linux-x86_64 is required, both forms are not allowed, odd platforms and repeats are refused
        assert!(validate(&config("platforms = [\"linux-aarch64\"]\n")).is_err());
        assert!(validate(&config(
            "platforms = [\"linux-x86_64\"]\nsupported = [\"linux-x64\"]\n"
        ))
        .is_err());
        assert!(validate(&config(
            "platforms = [\"linux-x86_64\", \"linux-x86_64\"]\n"
        ))
        .is_err());
        assert!(validate(&config(
            "platforms = [\"linux-x86_64\", \"netbsd-x86_64\"]\n"
        ))
        .is_err());
        // FreeBSD is a platform without a leg: the build step makes its files
        assert!(validate(&config(
            "platforms = [\"linux-x86_64\", \"freebsd-x86_64\", \"freebsd-aarch64\"]\n"
        ))
        .is_ok());
        let leg = config(
            "platforms = [\"linux-x86_64\", \"freebsd-x86_64\"]\nlegs = { freebsd = [\"x\"] }\n",
        );
        assert!(validate(&leg).is_err());
        assert!(validate(&config("")).is_err());
        let odd = config("platforms = [\"linux-x86_64\"]\nlegs = { bsd = [\"x\"] }\n");
        assert!(validate(&odd).is_err());
    }

    #[test]
    fn packages_are_plain_files_of_a_package_channel_the_program_asks_for() {
        let ok = config(&format!(
            "{FULL}channels = [\"crates\", \"aur\"]\npackages = [{{ registry = \"crates\", name = \"thing\", file = \"thing-{{version}}.crate\" }}, {{ registry = \"aur\", name = \"thing\", file = \"thing.PKGBUILD\", srcinfo = \"thing.SRCINFO\" }}]\n"
        ));
        validate(&ok).unwrap();
        for bad in [
            "channels = [\"crates\"]\npackages = [{ registry = \"npm\", name = \"t\", file = \"t.tgz\" }]\n",
            "channels = [\"homebrew\"]\npackages = [{ registry = \"homebrew\", name = \"t\", file = \"t\" }]\n",
            "channels = [\"crates\"]\npackages = [{ registry = \"crates\", name = \"t\", file = \"../t.crate\" }]\n",
            "channels = [\"crates\"]\npackages = [{ registry = \"crates\", name = \"t\", file = \".hidden\" }]\n",
            "channels = [\"crates\"]\npackages = [{ registry = \"crates\", name = \"a b\", file = \"t.crate\" }]\n",
            "channels = [\"crates\"]\npackages = [{ registry = \"crates\", name = \"t\", file = \"t.crate\", srcinfo = \"x\" }]\n",
            "channels = [\"aur\"]\npackages = [{ registry = \"aur\", name = \"t\", file = \"PKGBUILD\" }]\n",
            "channels = [\"crates\"]\npackages = [{ registry = \"crates\", name = \"t\", file = \"t.crate\" }, { registry = \"crates\", name = \"t\", file = \"t.crate\" }]\n",
        ] {
            assert!(validate(&config(&format!("{FULL}{bad}"))).is_err(), "{bad}");
        }
        // A forge package is a library's only: a binary naming one is refused, and a forge package that names a
        // registry name is refused too (it has none to name).
        for bad in [
            "packages = [{ registry = \"forge\", file = \"t-{version}.whl\" }]\n",
            "packages = [{ registry = \"forge\", name = \"t\", file = \"t-{version}.whl\" }]\n",
            "packages = [{ registry = \"forge\", file = \"t-{version}.whl\", srcinfo = \"x\" }]\n",
        ] {
            assert!(validate(&config(&format!("{FULL}{bad}"))).is_err(), "{bad}");
        }
        assert_eq!(package_file("t-{version}.crate", "1.2.0"), "t-1.2.0.crate");
    }

    #[test]
    fn channels_are_known_names_each_with_what_it_needs() {
        let ok = config(&format!(
            "{FULL}channels = [\"forge\", \"crates\", \"npm\"]\n"
        ));
        validate(&ok).unwrap();
        for bad in [
            "channels = [\"cargo\"]\n",
            "channels = [\"crates\", \"crates\"]\n",
            "channels = [\"homebrew\"]\n",
            "channels = [\"scoop\"]\n",
        ] {
            assert!(validate(&config(&format!("{FULL}{bad}"))).is_err(), "{bad}");
        }
    }

    #[test]
    fn several_files_per_platform_and_upstream_entries_are_checked() {
        let ok = config(
            "platforms = [\"linux-x86_64\"]\nartifacts = { linux-x86_64 = [\"cimx-v{version}-x86_64-unknown-linux-musl\", \"immich-mount-v{version}-x86_64-unknown-linux-musl\", { upstream = \"seaweedfs-cw-4.51-cw2-linux-amd64.tar.gz\" }] }\n",
        );
        validate(&ok).unwrap();
        assert_eq!(
            ok.artifact_names("linux-x86_64", "1.2.3"),
            Some(vec![
                "cimx-v1.2.3-x86_64-unknown-linux-musl".to_owned(),
                "immich-mount-v1.2.3-x86_64-unknown-linux-musl".to_owned(),
                "seaweedfs-cw-4.51-cw2-linux-amd64.tar.gz".to_owned(),
            ])
        );
        for bad in [
            "platforms = [\"linux-x86_64\"]\nartifacts = { linux-x86_64 = [] }\n",
            "platforms = [\"linux-x86_64\"]\nartifacts = { linux-x86_64 = \"prog-linux\" }\n",
            "platforms = [\"linux-x86_64\"]\nartifacts = { linux-x86_64 = [\"prog-v{version}-linux\", \"prog-v{version}-linux\"] }\n",
            "platforms = [\"linux-x86_64\"]\nartifacts = { linux-x86_64 = [{ upstream = \"bundle-{version}.tar.gz\" }] }\n",
            "platforms = [\"linux-x86_64\", \"macos-arm64\"]\nlegs = { macos = [\"m\"] }\nartifacts = { linux-x86_64 = \"same-v{version}\", macos-arm64 = \"same-v{version}\" }\n",
        ] {
            assert!(validate(&config(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_pinned_upstream_name_is_checked_as_a_plain_name_once_resolved() {
        // In the real flow the reader resolves the pinned name (see decl.rs) before validate runs; here the
        // resolved entry is built directly. A pin value that leaves the name unplain is refused, and a plain
        // resolved name passes and is what every later step names.
        let resolved = |name: &str| {
            let mut c = config(
                "platforms = [\"linux-x86_64\"]\nartifacts = { linux-x86_64 = [{ upstream = \"seaweedfs-cw-{version}-linux-amd64.tar.gz\", pin = \"patches/seaweedfs.pin\" }] }\n",
            );
            for entries in c.artifacts.values_mut() {
                for entry in entries {
                    *entry = ArtifactEntry::Upstream {
                        name: name.to_owned(),
                        pin: None,
                    };
                }
            }
            c
        };
        assert!(validate(&resolved("seaweedfs-cw-4.51/linux-amd64.tar.gz")).is_err());
        assert!(validate(&resolved("SHA256SUMS")).is_err());
        let ok = resolved("seaweedfs-cw-4.51-cw2-linux-amd64.tar.gz");
        validate(&ok).unwrap();
        assert_eq!(
            ok.artifact_names("linux-x86_64", "1.2.3"),
            Some(vec!["seaweedfs-cw-4.51-cw2-linux-amd64.tar.gz".to_owned()])
        );
        // Still carrying its pin (never read): the placeholder refusal names it.
        let pinned = config(
            "platforms = [\"linux-x86_64\"]\nartifacts = { linux-x86_64 = [{ upstream = \"seaweedfs-cw-{version}-linux-amd64.tar.gz\", pin = \"patches/seaweedfs.pin\" }] }\n",
        );
        assert!(validate(&pinned)
            .unwrap_err()
            .to_string()
            .contains("no pin"));
    }

    #[test]
    fn names_version_files_notes_and_commands_are_checked() {
        assert!(validate(&config(&format!("{FULL}notes = \"CHANGELOG.md\"\n"))).is_ok());
        assert!(validate(&config(&format!("{FULL}notes = \"../x\"\n"))).is_err());
        let mut c = binary();
        c.version = "VERSION".into();
        assert!(validate(&c).is_err());
        let mut c = binary();
        c.name = "a b".into();
        assert!(validate(&c).is_err());
        let mut c = binary();
        c.build = Build::Command(vec![]);
        assert!(validate(&c).is_err());
        let mut c = binary();
        c.build = Build::Command(vec!["".into()]);
        assert!(validate(&c).is_err());
    }

    #[test]
    fn a_built_in_build_is_a_string_with_its_own_table() {
        let declare = |platforms: &str, rest: &str| {
            toml::from_str::<Config>(&format!(
                "name = \"p\"\nkind = \"binary\"\nversion = \"Cargo.toml\"\nbuild = \"cargo-musl\"\n{platforms}\nartifacts = {{ linux-x86_64 = \"p-v{{version}}\" }}\n{rest}"
            ))
        };
        let linux = "platforms = [\"linux-x86_64\"]";
        let plain = declare(linux, "").unwrap();
        assert_eq!(plain.build, Build::CargoMusl);
        validate(&plain).unwrap();
        let full = declare(linux, "[cargo]\npackage = \"q\"\nfeatures = [\"x\"]\n").unwrap();
        validate(&full).unwrap();
        assert_eq!(full.cargo.unwrap().package.as_deref(), Some("q"));
        validate(&declare("supported = [\"linux-x64\"]", "").unwrap()).unwrap();
        for platforms in [
            "platforms = [\"linux-x86_64\", \"linux-aarch64\"]",
            "supported = [\"linux-x64\", \"freebsd-aarch64\"]",
        ] {
            let refused = validate(&declare(platforms, "").unwrap()).unwrap_err();
            assert!(refused.to_string().contains("linux-x86_64"), "{refused}");
        }
        assert!(validate(&declare(linux, "[cargo]\npackage = \"--config\"\n").unwrap()).is_err());
        assert!(declare(linux, "[cargo]\nbin = \"q\"\n").is_err());
        let mut command = binary();
        command.cargo = Some(Default::default());
        assert!(validate(&command).is_err());
        let unknown = toml::from_str::<Config>(
            "name = \"p\"\nkind = \"binary\"\nversion = \"Cargo.toml\"\nbuild = \"cargo-gnu\"\nartifacts = {}\n",
        );
        assert!(unknown.unwrap_err().to_string().contains("not a built-in"));
        let mut two = declare(linux, "").unwrap();
        two.artifacts
            .get_mut("linux-x86_64")
            .unwrap()
            .push(crate::decl::ArtifactEntry::Own("other".into()));
        assert!(validate(&two).is_err());
    }
}
