//! Release levels: which platforms a release builds (`catalog/release-platforms.toml` of the infrastructure repository).
//!
//! The catalog names tiers (`vip`, `major`, `minor`). A tier lists the release levels it is built for and the platforms
//! it holds. A platform's tier is the HIGHEST tier that lists it; a platform no tier lists belongs to the lowest tier
//! (`minor`). A release of a level builds every platform of the product whose tier is built for that level:
//! a patch builds `vip`, a minor `vip` and `major`, a major every supported platform. A product that has no platform in
//! any of those builds its platforms of the highest tier it has.
//!
//! Where the catalog comes from: a release job reads the `release_platforms` member of the release channel
//! (`channel.json`, the file the runner names in `CIDR_CHANNEL_FILE` or `CCID_CHANNEL_FILE`, else the shim's last fetched
//! copy `${XDG_CACHE_HOME:-$HOME/.cache}/ccid-channel/last-good.json`). The member is the infrastructure catalog in JSON,
//! generated from `catalog/release-platforms.toml`, never kept by hand. `CIDR_RELEASE_PLATFORMS_FILE` names a catalog file
//! (TOML) instead, for a local run.
//!
//! The catalog's platform ids (`linux-x64`, `macos-arm64`, `windows-x64`) are mapped to cidr's own vocabulary
//! (`<os>-<arch>` with `x86_64` spelled out) in [`to_platform`], the one place that knows both.

use super::version::Class;
use crate::{Error, Result};

fn failure(message: impl Into<String>) -> Error {
    Error::Refused(message.into())
}
use serde::Deserialize;
use std::collections::BTreeMap;

/// The environment variable that names the catalog file on a runner.
pub const FILE_ENV: &str = "CIDR_RELEASE_PLATFORMS_FILE";

/// The tiers from the lowest to the highest rank.
const RANK: [&str; 3] = ["minor", "major", "vip"];

/// A catalog platform id in cidr's vocabulary: `linux-x64` is `linux-x86_64`; every other arch is kept.
pub fn to_platform(id: &str) -> String {
    match id.rsplit_once('-') {
        Some((os, "x64")) => format!("{os}-x86_64"),
        _ => id.to_owned(),
    }
}

/// The release channel copy the runners' shim keeps: `${XDG_CACHE_HOME:-${HOME:-/tmp}/.cache}/ccid-channel/last-good.json`.
fn shim_channel_copy() -> std::path::PathBuf {
    let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    let base = match var("XDG_CACHE_HOME") {
        Some(cache) => std::path::PathBuf::from(cache),
        None => {
            std::path::PathBuf::from(var("HOME").unwrap_or_else(|| "/tmp".into())).join(".cache")
        }
    };
    base.join("ccid-channel").join("last-good.json")
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Tier {
    releases: Vec<String>,
    #[serde(default)]
    platforms: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    schema: u32,
    tier: BTreeMap<String, Tier>,
}

/// The validated catalog.
#[derive(Debug, Clone)]
pub struct Tiers {
    /// Per tier (lowest rank first): the levels it is built for, and its platforms in cidr's vocabulary.
    tiers: Vec<(&'static str, Vec<Class>, Vec<String>)>,
}

fn level(text: &str) -> Result<Class> {
    match text {
        "patch" => Ok(Class::Patch),
        "minor" => Ok(Class::Minor),
        "major" => Ok(Class::Major),
        other => Err(failure(format!(
            "release-platforms: {other:?} is not a release level (patch, minor or major)"
        ))),
    }
}

impl Tiers {
    pub fn parse(text: &str) -> Result<Tiers> {
        let file: File =
            toml::from_str(text).map_err(|error| failure(format!("release-platforms: {error}")))?;
        Tiers::from_file(file)
    }

    /// The `release_platforms` member of a release channel document.
    pub fn from_channel(bytes: &[u8]) -> Result<Tiers> {
        let document: serde_json::Value = serde_json::from_slice(bytes)
            .map_err(|error| failure(format!("the release channel is not JSON: {error}")))?;
        let member = document
            .get("release_platforms")
            .cloned()
            .ok_or_else(|| failure("the release channel carries no release_platforms member"))?;
        let file: File = serde_json::from_value(member)
            .map_err(|error| failure(format!("release-platforms: {error}")))?;
        Tiers::from_file(file)
    }

    fn from_file(file: File) -> Result<Tiers> {
        if file.schema != 1 {
            return Err(failure("release-platforms: schema must be 1"));
        }
        if let Some(name) = file.tier.keys().find(|name| !RANK.contains(&name.as_str())) {
            return Err(failure(format!(
                "release-platforms: [tier.{name}] is not a tier (minor, major or vip)"
            )));
        }
        let mut tiers = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        for name in RANK.iter().rev() {
            // Highest first, so that a platform listed twice keeps its highest tier.
            let (levels, platforms) = match file.tier.get(*name) {
                Some(tier) => (
                    tier.releases
                        .iter()
                        .map(|l| level(l))
                        .collect::<Result<Vec<_>>>()?,
                    tier.platforms
                        .iter()
                        .map(|p| to_platform(p))
                        .collect::<Vec<_>>(),
                ),
                None => (Vec::new(), Vec::new()),
            };
            let held: Vec<String> = platforms
                .into_iter()
                .filter(|p| !seen.contains(p))
                .collect();
            seen.extend(held.iter().cloned());
            tiers.push((*name, levels, held));
        }
        tiers.reverse();
        Ok(Tiers { tiers })
    }

    /// The catalog of this run: the file `CIDR_RELEASE_PLATFORMS_FILE` names, else the release channel's member.
    pub fn from_env() -> Result<Tiers> {
        let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
        if let Some(path) = var(FILE_ENV) {
            let text = std::fs::read_to_string(&path).map_err(|error| {
                failure(format!(
                    "cannot read the release-platforms catalog {path:?}: {error}"
                ))
            })?;
            return Tiers::parse(&text);
        }
        let channel = var("CIDR_CHANNEL_FILE")
            .or_else(|| var("CCID_CHANNEL_FILE"))
            .map(std::path::PathBuf::from)
            .unwrap_or_else(shim_channel_copy);
        let bytes = std::fs::read(&channel).map_err(|error| {
            failure(format!(
                "no release-platforms catalog: {FILE_ENV} is unset and the release channel copy {} is unreadable ({error}); a product that declares `supported` needs it",
                channel.display()
            ))
        })?;
        Tiers::from_channel(&bytes)
    }

    /// The platforms of `supported` (cidr vocabulary) that a release of `class` builds, in `supported`'s order. A
    /// product with no platform in a tier built for `class` builds those of its platforms that stand in the highest
    /// tier it has, so a release of any level holds a file; empty only when `supported` is.
    pub fn select(&self, class: Class, supported: &[String]) -> Vec<String> {
        // The rank of a platform's tier, the lowest (0) for one no tier lists.
        let rank = |platform: &String| {
            self.tiers
                .iter()
                .rposition(|(_, _, held)| held.contains(platform))
                .unwrap_or(0)
        };
        let keep = |wanted: &dyn Fn(usize) -> bool| -> Vec<String> {
            supported
                .iter()
                .filter(|platform| wanted(rank(platform)))
                .cloned()
                .collect()
        };
        let chosen = keep(&|rank| {
            self.tiers
                .get(rank)
                .is_some_and(|(_, levels, _)| levels.contains(&class))
        });
        if !chosen.is_empty() {
            return chosen;
        }
        let highest = supported.iter().map(&rank).max();
        keep(&|rank| Some(rank) == highest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CATALOG: &str = "schema = 1\n\
        [tier.vip]\nreleases = [\"patch\", \"minor\", \"major\"]\nplatforms = [\"linux-x64\", \"macos-x64\", \"macos-arm64\"]\n\
        [tier.major]\nreleases = [\"minor\", \"major\"]\nplatforms = [\"linux-x64\", \"windows-x64\", \"macos-x64\", \"macos-arm64\"]\n\
        [tier.minor]\nreleases = [\"major\"]\nplatforms = []\n";

    fn all() -> Vec<String> {
        [
            "linux-x64",
            "linux-arm64",
            "macos-x64",
            "macos-arm64",
            "windows-x64",
            "windows-arm64",
        ]
        .iter()
        .map(|p| to_platform(p))
        .collect()
    }

    #[test]
    fn ids_map_to_the_platform_vocabulary() {
        assert_eq!(to_platform("linux-x64"), "linux-x86_64");
        assert_eq!(to_platform("windows-x64"), "windows-x86_64");
        assert_eq!(to_platform("macos-arm64"), "macos-arm64");
    }

    #[test]
    fn a_patch_builds_vip_a_minor_adds_major_a_major_builds_everything() {
        let tiers = Tiers::parse(CATALOG).unwrap();
        assert_eq!(
            tiers.select(Class::Patch, &all()),
            vec!["linux-x86_64", "macos-x86_64", "macos-arm64"]
        );
        assert_eq!(
            tiers.select(Class::Minor, &all()),
            vec![
                "linux-x86_64",
                "macos-x86_64",
                "macos-arm64",
                "windows-x86_64"
            ]
        );
        assert_eq!(tiers.select(Class::Major, &all()), all());
    }

    #[test]
    fn a_product_builds_only_what_it_supports() {
        let tiers = Tiers::parse(CATALOG).unwrap();
        let supported = vec!["linux-x86_64".to_owned(), "windows-x86_64".to_owned()];
        assert_eq!(tiers.select(Class::Patch, &supported), vec!["linux-x86_64"]);
    }

    #[test]
    fn a_platform_keeps_its_highest_tier_and_an_unlisted_one_is_minor() {
        let tiers = Tiers::parse(CATALOG).unwrap();
        // linux-x64 is in vip and major: vip wins, so a patch builds it. linux-arm64 is unlisted: minor, major only.
        let with_linux = ["linux-x86_64".to_owned(), "linux-arm64".to_owned()];
        assert_eq!(tiers.select(Class::Minor, &with_linux), ["linux-x86_64"]);
        assert_eq!(
            tiers
                .select(Class::Major, &["linux-arm64".to_owned()])
                .len(),
            1
        );
    }

    #[test]
    fn a_product_without_a_platform_of_the_level_builds_its_highest_tier() {
        let tiers = Tiers::parse(CATALOG).unwrap();
        let select = |class, supported: &[&str]| {
            let supported: Vec<String> = supported.iter().map(|p| (*p).to_owned()).collect();
            tiers.select(class, &supported)
        };
        // Unlisted, so of the lowest tier, at every level.
        for class in [Class::Patch, Class::Minor, Class::Major] {
            assert_eq!(select(class, &["freebsd-aarch64"]), ["freebsd-aarch64"]);
        }
        // One platform of `major` and one unlisted: a patch builds the first alone, as a minor does.
        let two = ["freebsd-aarch64", "windows-x86_64"];
        assert_eq!(select(Class::Patch, &two), ["windows-x86_64"]);
        assert_eq!(select(Class::Minor, &two), ["windows-x86_64"]);
        assert_eq!(select(Class::Major, &two), two);
        // A product with a `vip` platform is as before.
        let with_linux = ["linux-x86_64", "windows-x86_64", "freebsd-aarch64"];
        assert_eq!(select(Class::Patch, &with_linux), ["linux-x86_64"]);
        assert_eq!(
            select(Class::Minor, &with_linux),
            ["linux-x86_64", "windows-x86_64"]
        );
        assert_eq!(select(Class::Major, &with_linux), with_linux);
        assert!(select(Class::Patch, &[]).is_empty());
    }

    #[test]
    fn the_channel_member_carries_the_same_catalog() {
        let channel = br#"{"default":{},"release_platforms":{"schema":1,"tier":{
            "vip":{"releases":["patch","minor","major"],"platforms":["linux-x64"]},
            "major":{"releases":["minor","major"],"platforms":["windows-x64"]},
            "minor":{"releases":["major"],"platforms":[]}}}}"#;
        let tiers = Tiers::from_channel(channel).unwrap();
        assert_eq!(tiers.select(Class::Patch, &all()), vec!["linux-x86_64"]);
        assert!(Tiers::from_channel(br#"{"default":{}}"#).is_err());
    }

    #[test]
    fn a_bad_catalog_is_refused() {
        assert!(Tiers::parse("schema = 2\n[tier.vip]\nreleases = []\n").is_err());
        assert!(Tiers::parse("schema = 1\n[tier.gold]\nreleases = []\n").is_err());
        assert!(Tiers::parse("schema = 1\n[tier.vip]\nreleases = [\"daily\"]\n").is_err());
    }
}
