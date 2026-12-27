//! The release record: what a promoted release is, in one file every channel step reads.
//!
//! `cidr release promote` writes `release-record.json` into the release (before `SHA256SUMS`, so the sums cover it). The
//! channel steps (the Homebrew formula, the Scoop manifest, the registries) read it from the PUBLIC release, check it against
//! the release's `SHA256SUMS`, and build nothing: the record names every asset, the platform it serves, its size, its
//! sha256 and where it is downloaded from. It holds no time and no host name of its own: the same release gives the same
//! bytes, and the addresses come from the forge the release was made on.
use super::{entry_name, plain_asset_name, plain_product, Config, Plan, RECORD, SUMS};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

fn refused(message: impl Into<String>) -> Error {
    Error::Refused(message.into())
}

/// One file of the release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asset {
    pub name: String,
    /// The platform this file is what a user installs on (`linux-x86_64`), when the program's `artifacts` name it.
    pub platform: Option<String>,
    pub size: u64,
    pub sha256: String,
    pub url: String,
}

/// A package built once for a registry (a crate, a tarball, a wheel).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Package {
    pub registry: String,
    pub name: String,
    pub file: String,
    pub sha256: String,
}

/// The toolchain that built a library release (absent in a binary record).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Toolchain {
    pub cargo: Option<String>,
    pub rustc: Option<String>,
    pub npm: Option<String>,
    pub python: Option<String>,
    /// `ccid source-revision` (else `--version`) of the build that ran `ccid`, when it starts with it.
    pub ccid: Option<String>,
    /// Where each recorded tool can be provided from again, by tool name (`rustup:<toolchain>` or
    /// `nix:<store path>`); a tool with no entry is a host program that cannot be provided again. Skipped when
    /// empty, so a record without it (a binary's, or one written before this field) keeps its bytes.
    ///
    /// The two probes do not see the same tool the same way. The host probe canonicalizes the tool path, so a
    /// tool found through a profile or a `/run/current-system` link resolves to its store path and records a
    /// `nix:<store path>` source. The runtime probe sees only `command -v` (sh builtins only, so it cannot
    /// follow symlinks) and names a nix source only when PATH holds store paths directly. The same tool can
    /// therefore record a source on the host and none in the runtime. Provision is informational plus the
    /// runtime-toolchain capability gate: the gate refuses a provisioned spool whose record names a provision
    /// when the ccid on PATH cannot provide it; a missing source means nothing to provide, and asks nothing.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provision: BTreeMap<String, String>,
}

impl Toolchain {
    /// Whether no tool was recorded.
    pub fn is_empty(&self) -> bool {
        self.cargo.is_none()
            && self.rustc.is_none()
            && self.npm.is_none()
            && self.python.is_none()
            && self.ccid.is_none()
            && self.provision.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub schema: u32,
    pub program: String,
    pub product: Option<String>,
    /// The repository the release is in, `owner/name`.
    pub repository: String,
    pub version: String,
    pub class: String,
    pub commit: String,
    pub tag: String,
    pub release_url: String,
    pub assets: Vec<Asset>,
    pub packages: Vec<Package>,
    /// The toolchain of a library release; a binary record carries none (skipped, so its bytes stay identical).
    #[serde(default, skip_serializing_if = "Toolchain::is_empty")]
    pub toolchain: Toolchain,
}

/// The origin of a forge as a record may carry it: `https://host[:port]` (or the loopback form of the fixtures), made of
/// the characters of a host name, so that nothing in it is syntax for Ruby, JSON or a shell.
fn strict_origin(base: &str) -> bool {
    let rest = base
        .strip_prefix("https://")
        .or_else(|| base.strip_prefix("http://127.0.0.1:"));
    rest.is_some_and(|rest| {
        !rest.is_empty()
            && !rest.ends_with('/')
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-:/".contains(&b))
    })
}

/// The size and sha256 of each file of a release, by name.
pub type Files = BTreeMap<String, (u64, String)>;

/// The record of the release of `config` at `plan`, made of `files` (every file the release holds except the sums and
/// the record itself). Every platform of the plan must have the asset the program's `artifacts` name. A library's
/// `packages` are named (in declaration order) and its `toolchain` is carried; a binary's stay as before.
pub fn build(
    config: &Config,
    plan: &Plan,
    commit: &str,
    forge_base: &str,
    repository: &str,
    files: &Files,
) -> Result<Record> {
    build_with_toolchain(
        config,
        plan,
        commit,
        forge_base,
        repository,
        files,
        Toolchain::default(),
    )
}

/// [`build`] with the toolchain the build step recorded (a library), or none (a binary).
pub fn build_with_toolchain(
    config: &Config,
    plan: &Plan,
    commit: &str,
    forge_base: &str,
    repository: &str,
    files: &Files,
    toolchain: Toolchain,
) -> Result<Record> {
    let version = plan.version.to_string();
    let tag = config.public_tag(&plan.version);
    for platform in &plan.platforms {
        let entries = config.artifacts.get(platform).ok_or_else(|| {
            refused(format!(
                "program {}: artifacts names no asset for the platform {platform}",
                config.name
            ))
        })?;
        for entry in entries {
            let name = entry_name(entry, &version);
            if !files.contains_key(&name) {
                return Err(refused(format!(
                    "the {platform} asset {name} is not among the files of the release: a release holds the file a user installs on every platform of its plan"
                )));
            }
        }
    }
    let mut owned: BTreeMap<String, &String> = BTreeMap::new();
    for (platform, entries) in &config.artifacts {
        for entry in entries {
            owned.insert(entry_name(entry, &version), platform);
        }
    }
    let platform_of = &owned;
    let base = forge_base.trim_end_matches('/');
    let assets = files
        .iter()
        .filter(|(name, _)| name.as_str() != SUMS && name.as_str() != RECORD)
        .map(|(name, (size, sha256))| Asset {
            name: name.clone(),
            platform: platform_of.get(name).map(|platform| (*platform).clone()),
            size: *size,
            sha256: sha256.clone(),
            url: format!("{base}/{repository}/releases/download/{tag}/{name}"),
        })
        .collect();
    Ok(Record {
        schema: 1,
        program: config.name.clone(),
        product: config.product.clone(),
        repository: repository.to_owned(),
        version: version.clone(),
        class: plan.class.to_string(),
        commit: commit.to_owned(),
        release_url: format!("{base}/{repository}/releases/tag/{tag}"),
        tag,
        assets,
        packages: if config.library {
            config
                .packages
                .iter()
                .map(|package| {
                    let file = super::package_file(&package.file, &version);
                    let sha256 = files
                        .get(&file)
                        .map(|(_, sha)| sha.clone())
                        .ok_or_else(|| {
                            refused(format!(
                                "the library package {} ({}) is not among the files of the release: a release holds exactly the declared package files",
                                package.name, file
                            ))
                        })?;
                    Ok(Package {
                        registry: package.registry.clone(),
                        name: package.name.clone(),
                        file,
                        sha256,
                    })
                })
                .collect::<Result<Vec<_>>>()?
        } else {
            Vec::new()
        },
        toolchain,
    })
}

impl Record {
    /// The record as it is written: pretty JSON, a newline at the end, fixed key order.
    pub fn to_json(&self) -> Result<String> {
        let mut text = serde_json::to_string_pretty(self)?;
        text.push('\n');
        Ok(text)
    }

    /// The record is a file of the release, which a job of the repository can write. Its version and product are bound
    /// to the release's tag (checked to be the record's own before) by the table's program: the tag must be exactly what
    /// that program makes of that version, so no program can publish under another's tag (`a` never for `a-b`).
    pub fn bound_to_table(&self, config: &Config) -> Result<()> {
        let public_tag = config.public_tag(&self.version);
        if self.tag != public_tag {
            return Err(refused(format!(
                "the release record says version {} for the tag {}; the table makes the tag of that version {public_tag}",
                self.version, self.tag
            )));
        }
        if self.product != config.product {
            return Err(refused(format!(
                "the release record names the product {:?}, the table {:?}",
                self.product, config.product
            )));
        }
        Ok(())
    }

    /// A record read back and checked: the schema, the commit, the names, the digests, the addresses.
    pub fn parse(bytes: &[u8]) -> Result<Record> {
        let record: Record = serde_json::from_slice(bytes)
            .map_err(|error| refused(format!("{RECORD} is not a release record: {error}")))?;
        if record.schema != 1 {
            return Err(refused(format!(
                "{RECORD} has schema {}, this cidr reads 1",
                record.schema
            )));
        }
        super::version::Version::parse(&record.version)?;
        if !cidf::draft::valid_sha(&record.commit) {
            return Err(refused(format!(
                "{RECORD}: {:?} is not a commit",
                record.commit
            )));
        }
        if let Some(product) = &record.product {
            if !plain_product(product) {
                return Err(refused(format!(
                    "{RECORD}: {product:?} is not a product name"
                )));
            }
        }
        let sha = |value: &str| {
            value.len() == 64
                && value
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        };
        let plain_repo = |value: &str| {
            let mut parts = value.split('/');
            let part = |p: Option<&str>| {
                p.is_some_and(|p| {
                    !p.is_empty()
                        && !p.starts_with('.')
                        && p.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                })
            };
            part(parts.next()) && part(parts.next()) && parts.next().is_none()
        };
        if !plain_repo(&record.repository) {
            return Err(refused(format!(
                "{RECORD}: {:?} is not a repository (owner/name)",
                record.repository
            )));
        }
        if !record
            .tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err(refused(format!("{RECORD}: {:?} is not a tag", record.tag)));
        }
        // Every address is exactly what the forge's base, the repository, the tag and the name make: nothing else can reach
        // a file a package manager evaluates.
        let tail = format!("/{}/releases/tag/{}", record.repository, record.tag);
        let base = record
            .release_url
            .strip_suffix(&tail)
            .filter(|base| strict_origin(base))
            .ok_or_else(|| {
                refused(format!(
                    "{RECORD}: release_url is not the address of release {}",
                    record.tag
                ))
            })?
            .to_owned();
        for asset in &record.assets {
            if !plain_asset_name(&asset.name) || !sha(&asset.sha256) {
                return Err(refused(format!(
                    "{RECORD}: the asset {:?} has a bad name or digest",
                    asset.name
                )));
            }
            let expected = format!(
                "{base}/{}/releases/download/{}/{}",
                record.repository, record.tag, asset.name
            );
            if asset.url != expected {
                return Err(refused(format!(
                    "{RECORD}: the address of {} is not {expected}",
                    asset.name
                )));
            }
        }
        for package in &record.packages {
            // A forge package has no registry name: its name is empty, every other package names one.
            if !plain_asset_name(&package.file)
                || !sha(&package.sha256)
                || (package.registry != "forge" && package.name.is_empty())
                || (package.registry == "forge" && !package.name.is_empty())
            {
                return Err(refused(format!(
                    "{RECORD}: the package {:?} is malformed",
                    package.name
                )));
            }
        }
        Ok(record)
    }

    /// The asset a user installs on `platform`.
    pub fn asset_for(&self, platform: &str) -> Option<&Asset> {
        self.assets
            .iter()
            .find(|asset| asset.platform.as_deref() == Some(platform))
    }

    /// Whether every asset's digest is the one `SHA256SUMS` (the release's own text) lists for it: the record is only as
    /// good as the sums that cover it.
    pub fn check_against_sums(&self, sums: &str) -> Result<()> {
        let listed: BTreeMap<&str, &str> = sums
            .lines()
            .filter_map(|line| line.split_once("  "))
            .map(|(sha, name)| (name, sha))
            .collect();
        for asset in &self.assets {
            match listed.get(asset.name.as_str()) {
                Some(sha) if *sha == asset.sha256 => {}
                Some(_) => {
                    return Err(refused(format!(
                        "{RECORD} gives {} another digest than {SUMS} does",
                        asset.name
                    )))
                }
                None => {
                    return Err(refused(format!(
                        "{RECORD} names {}, which {SUMS} does not list",
                        asset.name
                    )))
                }
            }
        }
        // The packages built for registries are files of the release too.
        for package in &self.packages {
            match listed.get(package.file.as_str()) {
                Some(sha) if *sha == package.sha256 => {}
                Some(_) => {
                    return Err(refused(format!(
                        "{RECORD} gives the package {} another digest than {SUMS} does",
                        package.file
                    )))
                }
                None => {
                    return Err(refused(format!(
                        "{RECORD} names the package {}, which {SUMS} does not list",
                        package.file
                    )))
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::release::version::Version;

    fn config(extra: &str) -> Config {
        let text = format!(
            "name = \"cdct\"\nkind = \"binary\"\nversion = \"Cargo.toml\"\nbuild = [\"b\"]\nplatforms = [\"linux-x86_64\", \"macos-arm64\", \"windows-x86_64\"]\nlegs = {{ macos = [\"m\"], windows = [\"w\"] }}\nartifacts = {{ linux-x86_64 = \"cdct-v{{version}}-linux-x86_64\", macos-arm64 = \"cdct-v{{version}}-macos-arm64\", windows-x86_64 = \"cdct-v{{version}}-windows-x86_64.exe\" }}\n{extra}"
        );
        toml::from_str(&text).unwrap()
    }

    fn files(names: &[&str]) -> Files {
        names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                (
                    (*name).to_owned(),
                    (10 + i as u64, format!("{:064x}", i + 1)),
                )
            })
            .collect()
    }

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn full() -> Record {
        let config = config("");
        let plan = config.plan(Version::parse("1.2.0").unwrap(), None).unwrap();
        build(
            &config,
            &plan,
            SHA,
            "https://forge.example/",
            "team/cdct",
            &files(&[
                "cdct-v1.2.0-linux-x86_64",
                "cdct-v1.2.0-macos-arm64",
                "cdct-v1.2.0-windows-x86_64.exe",
                "manifest.json",
            ]),
        )
        .unwrap()
    }

    #[test]
    fn the_record_names_every_asset_its_platform_size_digest_and_address() {
        let record = full();
        assert_eq!(
            (
                record.schema,
                record.version.as_str(),
                record.class.as_str()
            ),
            (1, "1.2.0", "minor")
        );
        assert_eq!(record.tag, "v1.2.0");
        assert_eq!(
            record.release_url,
            "https://forge.example/team/cdct/releases/tag/v1.2.0"
        );
        let names: Vec<&str> = record.assets.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "cdct-v1.2.0-linux-x86_64",
                "cdct-v1.2.0-macos-arm64",
                "cdct-v1.2.0-windows-x86_64.exe",
                "manifest.json"
            ]
        );
        let mac = record.asset_for("macos-arm64").unwrap();
        assert_eq!(mac.name, "cdct-v1.2.0-macos-arm64");
        assert_eq!(
            mac.url,
            "https://forge.example/team/cdct/releases/download/v1.2.0/cdct-v1.2.0-macos-arm64"
        );
        assert_eq!(record.assets[3].platform, None);
        assert!(record.packages.is_empty());
    }

    #[test]
    fn several_files_of_a_platform_are_each_named_with_their_platform() {
        // Through the reader, the pinned upstream name arrives resolved: the record names the bundle's own name.
        let text = "name = \"cdct\"\nkind = \"binary\"\nversion = \"Cargo.toml\"\nbuild = [\"b\"]\nplatforms = [\"linux-x86_64\"]\nartifacts = { linux-x86_64 = [\"cdct-v{version}-linux-x86_64\", \"other-v{version}-linux-x86_64\", { upstream = \"seaweedfs-cw-{version}-{patch_level}-linux-amd64.tar.gz\", pin = \"patches/seaweedfs.pin\" }] }\n";
        let config = crate::decl::parse_with(&format!("schema = 1\n[[program]]\n{text}"), &|pin| {
            assert_eq!(pin, "patches/seaweedfs.pin");
            Ok(Some("version=4.51\npatch_level=cw2\n".to_owned()))
        })
        .unwrap()
        .programs[0]
            .binary
            .clone()
            .unwrap();
        let plan = config.plan(Version::parse("1.2.1").unwrap(), None).unwrap();
        let record = build(
            &config,
            &plan,
            SHA,
            "https://forge.example",
            "team/cdct",
            &files(&[
                "cdct-v1.2.1-linux-x86_64",
                "other-v1.2.1-linux-x86_64",
                "seaweedfs-cw-4.51-cw2-linux-amd64.tar.gz",
            ]),
        )
        .unwrap();
        let tagged: Vec<&str> = record
            .assets
            .iter()
            .filter(|a| a.platform.as_deref() == Some("linux-x86_64"))
            .map(|a| a.name.as_str())
            .collect();
        assert_eq!(
            tagged,
            vec![
                "cdct-v1.2.1-linux-x86_64",
                "other-v1.2.1-linux-x86_64",
                "seaweedfs-cw-4.51-cw2-linux-amd64.tar.gz",
            ]
        );
        // A missing second entry refuses the record.
        let error = build(
            &config,
            &plan,
            SHA,
            "https://forge.example",
            "team/cdct",
            &files(&["cdct-v1.2.1-linux-x86_64"]),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("other-v1.2.1-linux-x86_64"),
            "{error}"
        );
    }

    #[test]
    fn a_platform_of_the_plan_without_its_asset_refuses_the_record() {
        let config = config("");
        let plan = config.plan(Version::parse("1.2.0").unwrap(), None).unwrap();
        let error = build(
            &config,
            &plan,
            SHA,
            "https://forge.example",
            "team/cdct",
            &files(&["cdct-v1.2.0-linux-x86_64", "cdct-v1.2.0-macos-arm64"]),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("windows-x86_64 asset cdct-v1.2.0-windows-x86_64.exe"),
            "{error}"
        );
        // A patch holds the Linux platform alone: the other assets are not asked for.
        let patch = config.plan(Version::parse("1.2.1").unwrap(), None).unwrap();
        let record = build(
            &config,
            &patch,
            SHA,
            "https://forge.example",
            "team/cdct",
            &files(&["cdct-v1.2.1-linux-x86_64"]),
        )
        .unwrap();
        assert_eq!(record.assets.len(), 1);
        assert_eq!(record.class, "patch");
    }

    #[test]
    fn a_program_is_bound_to_its_own_products_tag_alone() {
        let made_by = |product: &str| {
            let mut config = config("");
            config.product = Some(product.into());
            let plan = config.plan(Version::parse("1.2.1").unwrap(), None).unwrap();
            let files = files(&["cdct-v1.2.1-linux-x86_64"]);
            let record = build(
                &config,
                &plan,
                SHA,
                "https://forge.example",
                "team/cdct",
                &files,
            );
            (config, record.unwrap())
        };
        let names = ["a", "a-b", "a-v1"];
        for owner in names {
            let (_, record) = made_by(owner);
            record
                .to_json()
                .map(|t| Record::parse(t.as_bytes()))
                .unwrap()
                .unwrap();
            for other in names {
                let (config, mut forged) = (made_by(other).0, record.clone());
                assert_eq!(forged.bound_to_table(&config).is_ok(), owner == other);
                // The other product's name in the record does not help: the tag stays the owner's.
                forged.product = config.product.clone();
                assert_eq!(forged.bound_to_table(&config).is_ok(), owner == other);
            }
        }
        // `a` + the "version" `1-v1.2.1` would spell the tag of `a-v1`: a record holds three plain numbers only.
        let (_, mut forged) = made_by("a-v1");
        forged.version = "1-v1.2.1".into();
        assert!(Record::parse(forged.to_json().unwrap().as_bytes()).is_err());
    }

    #[test]
    fn a_product_names_its_own_tag() {
        let mut config = config("");
        config.product = Some("tray".into());
        let plan = config.plan(Version::parse("1.2.1").unwrap(), None).unwrap();
        let record = build(
            &config,
            &plan,
            SHA,
            "https://forge.example",
            "team/cdct",
            &files(&["cdct-v1.2.1-linux-x86_64"]),
        )
        .unwrap();
        assert_eq!(
            (record.tag.as_str(), record.product.as_deref()),
            ("tray-v1.2.1", Some("tray"))
        );
        assert!(record.assets[0]
            .url
            .contains("/releases/download/tray-v1.2.1/"));
    }

    #[test]
    fn the_same_release_gives_the_same_bytes_and_reads_back() {
        let record = full();
        let text = record.to_json().unwrap();
        assert_eq!(text, full().to_json().unwrap());
        assert!(text.ends_with("}\n"));
        assert_eq!(Record::parse(text.as_bytes()).unwrap(), record);
        // The key order is fixed: schema first, packages last.
        assert!(text.starts_with("{\n  \"schema\": 1,\n  \"program\": \"cdct\""));
        assert!(text.contains("\"packages\": []\n}"));
    }

    #[test]
    fn a_library_record_names_its_packages_and_toolchain_and_a_binary_stays_byte_identical() {
        // A binary record has no toolchain key at all: its bytes are what they were.
        let binary_text = full().to_json().unwrap();
        assert!(!binary_text.contains("toolchain"), "{binary_text}");
        assert!(binary_text.contains("\"packages\": []\n}"));
        // A library record names its packages in order and its toolchain after them.
        let text = "name = \"lib\"\nkind = \"library\"\nversion = \"Cargo.toml\"\nbuild = [\"b\"]\nchannels = [\"crates\", \"npm\"]\npackages = [{ registry = \"crates\", name = \"lib\", file = \"lib-{version}.crate\" }, { registry = \"npm\", name = \"lib\", file = \"lib-{version}.tgz\" }]\n";
        let programs = crate::decl::parse(&format!("schema = 1\n[[program]]\n{text}")).unwrap();
        let config = programs.programs[0].binary.clone().unwrap();
        let plan = config.plan(Version::parse("1.2.0").unwrap(), None).unwrap();
        assert!(plan.platforms.is_empty() && plan.legs.is_empty());
        let record = build_with_toolchain(
            &config,
            &plan,
            SHA,
            "https://forge.example",
            "team/lib",
            &files(&["lib-1.2.0.crate", "lib-1.2.0.tgz"]),
            Toolchain {
                cargo: Some("cargo 1.0".into()),
                rustc: Some("rustc 1.0".into()),
                npm: None,
                python: Some("Python 3.14".into()),
                ccid: None,
                provision: Default::default(),
            },
        )
        .unwrap();
        assert_eq!(record.packages.len(), 2);
        assert_eq!(record.packages[0].file, "lib-1.2.0.crate");
        assert_eq!(record.toolchain.cargo.as_deref(), Some("cargo 1.0"));
        assert_eq!(record.toolchain.rustc.as_deref(), Some("rustc 1.0"));
        let json = record.to_json().unwrap();
        assert!(json.contains("\"toolchain\""), "{json}");
        assert!(json.contains("\"cargo\": \"cargo 1.0\""), "{json}");
        assert!(json.contains("\"rustc\": \"rustc 1.0\""), "{json}");
        assert_eq!(Record::parse(json.as_bytes()).unwrap(), record);
        // An empty provision is skipped: a library record without one keeps its bytes.
        assert!(!json.contains("provision"), "{json}");
        // A record with a provision names it, and reads back equal.
        let mut with_provision = record.clone();
        with_provision
            .toolchain
            .provision
            .insert("cargo".to_owned(), "rustup:1.98.0".to_owned());
        with_provision.toolchain.provision.insert(
            "python".to_owned(),
            "nix:/nix/store/abc-python3-3.14.7".to_owned(),
        );
        let provisioned = with_provision.to_json().unwrap();
        assert!(provisioned.contains("\"provision\""), "{provisioned}");
        assert!(
            provisioned.contains("\"cargo\": \"rustup:1.98.0\""),
            "{provisioned}"
        );
        assert!(
            provisioned.contains("\"python\": \"nix:/nix/store/abc-python3-3.14.7\""),
            "{provisioned}"
        );
        assert_eq!(
            Record::parse(provisioned.as_bytes()).unwrap(),
            with_provision
        );
        // An old record without the provision key deserializes with an empty provision.
        let old = json.replace("\"ccid\": null,\n", "");
        let parsed: Record = Record::parse(old.as_bytes()).unwrap();
        assert!(parsed.toolchain.provision.is_empty(), "{parsed:?}");
        // A missing package file refuses the record.
        let error = build_with_toolchain(
            &config,
            &plan,
            SHA,
            "https://forge.example",
            "team/lib",
            &files(&["lib-1.2.0.crate"]),
            Toolchain::default(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("lib-1.2.0.tgz"), "{error}");
    }

    #[test]
    fn a_forge_package_has_no_registry_name_in_the_record() {
        let text = "name = \"lib\"\nkind = \"library\"\nversion = \"Cargo.toml\"\nbuild = [\"b\"]\nchannels = [\"crates\"]\npackages = [{ registry = \"crates\", name = \"lib\", file = \"lib-{version}.crate\" }, { registry = \"forge\", file = \"lib-{version}-py3-none-any.whl\" }]\n";
        let programs = crate::decl::parse(&format!("schema = 1\n[[program]]\n{text}")).unwrap();
        let config = programs.programs[0].binary.clone().unwrap();
        let plan = config.plan(Version::parse("1.2.0").unwrap(), None).unwrap();
        let record = build(
            &config,
            &plan,
            SHA,
            "https://forge.example",
            "team/lib",
            &files(&["lib-1.2.0.crate", "lib-1.2.0-py3-none-any.whl"]),
        )
        .unwrap();
        assert_eq!(record.packages.len(), 2);
        assert_eq!(record.packages[1].registry, "forge");
        assert_eq!(record.packages[1].name, "");
        assert_eq!(record.packages[1].file, "lib-1.2.0-py3-none-any.whl");
        let json = record.to_json().unwrap();
        assert_eq!(Record::parse(json.as_bytes()).unwrap(), record);
    }

    #[test]
    fn a_malformed_record_is_refused() {
        let good = full().to_json().unwrap();
        for (from, to) in [
            ("\"schema\": 1", "\"schema\": 2"),
            ("\"version\": \"1.2.0\"", "\"version\": \"1.2\""),
            (SHA, "abc"),
            (
                "https://forge.example/team/cdct/releases/tag",
                "ftp://x/tag",
            ),
            (
                "releases/download/v1.2.0/cdct-v1.2.0-linux-x86_64",
                "releases/download/v9.9.9/cdct-v1.2.0-linux-x86_64",
            ),
            (
                "\"cdct-v1.2.0-linux-x86_64\",\n      \"platform\"",
                "\"../x\",\n      \"platform\"",
            ),
        ] {
            let bad = good.replacen(from, to, 1);
            assert_ne!(bad, good, "{from}");
            assert!(Record::parse(bad.as_bytes()).is_err(), "{from}");
        }
        assert!(Record::parse(b"{}").is_err());
    }

    #[test]
    fn an_address_is_exactly_what_the_forge_repository_tag_and_name_make() {
        let good = full().to_json().unwrap();
        let origin = "https://forge.example";
        for hostile in [
            // Ruby interpolation, a closing quote, a newline: nothing but the one shape is accepted.
            "https://forge.example/#{system('id')}/team/cdct/releases/download/v1.2.0/cdct-v1.2.0-linux-x86_64",
            "https://forge.example/team/cdct/releases/download/v1.2.0/cdct-v1.2.0-linux-x86_64\\nsystem 'id'",
            "https://forge.example/team/cdct/releases/download/v1.2.0/cdct-v1.2.0-linux-x86_64\" + system(\"id\")",
            "https://forge.example:80@evil.example/team/cdct/releases/download/v1.2.0/cdct-v1.2.0-linux-x86_64",
            "https://other.example/team/cdct/releases/download/v1.2.0/cdct-v1.2.0-linux-x86_64",
            "https://forge.example/team/other/releases/download/v1.2.0/cdct-v1.2.0-linux-x86_64",
        ] {
            let bad = good.replacen(
                &format!("{origin}/team/cdct/releases/download/v1.2.0/cdct-v1.2.0-linux-x86_64"),
                hostile,
                1,
            );
            assert_ne!(bad, good);
            assert!(Record::parse(bad.as_bytes()).is_err(), "{hostile}");
        }
        // The release address too, and the repository and the origin it is made of.
        for (from, to) in [
            (
                "https://forge.example/team/cdct/releases/tag/v1.2.0",
                "https://forge.example/#{x}/team/cdct/releases/tag/v1.2.0",
            ),
            (
                "\"repository\": \"team/cdct\"",
                "\"repository\": \"team/../cdct\"",
            ),
            ("\"repository\": \"team/cdct\"", "\"repository\": \"team\""),
        ] {
            let bad = good.replacen(from, to, 1);
            assert!(Record::parse(bad.as_bytes()).is_err(), "{to}");
        }
        assert!(Record::parse(good.as_bytes()).is_ok());
    }

    #[test]
    fn the_packages_of_the_record_are_checked_against_the_sums_too() {
        let mut record = full();
        record.packages.push(Package {
            registry: "crates".into(),
            name: "thing".into(),
            file: "thing-1.2.0.crate".into(),
            sha256: "a".repeat(64),
        });
        let mut sums: String = record
            .assets
            .iter()
            .map(|a| format!("{}  {}\n", a.sha256, a.name))
            .collect();
        assert!(record
            .check_against_sums(&sums)
            .unwrap_err()
            .to_string()
            .contains("does not list"));
        sums.push_str(&format!("{}  thing-1.2.0.crate\n", "b".repeat(64)));
        assert!(record
            .check_against_sums(&sums)
            .unwrap_err()
            .to_string()
            .contains("another digest"));
        let fixed = sums.replace(&"b".repeat(64), &"a".repeat(64));
        record.check_against_sums(&fixed).unwrap();
    }

    #[test]
    fn the_record_is_checked_against_the_sums_that_cover_it() {
        let record = full();
        let sums: String = record
            .assets
            .iter()
            .map(|a| format!("{}  {}\n", a.sha256, a.name))
            .collect();
        record.check_against_sums(&sums).unwrap();
        let other = sums.replacen(&record.assets[0].sha256, &"f".repeat(64), 1);
        assert!(record
            .check_against_sums(&other)
            .unwrap_err()
            .to_string()
            .contains("another digest"));
        let without: String = sums.lines().skip(1).map(|l| format!("{l}\n")).collect();
        assert!(record
            .check_against_sums(&without)
            .unwrap_err()
            .to_string()
            .contains("does not list"));
    }
}
