//! Whether a changed `Cargo.lock` changes what a release is built from.
//!
//! A lock file holds the dependencies of a whole workspace; a release is made of some of its packages. Two lock files
//! give the same release when everything reachable from those packages is the same in both: name, version, source,
//! checksum and the edges between them. The edges of a lock file do not tell normal, build, development or
//! platform dependencies apart, so every kind counts, for every platform. Whatever cannot be told counts as a change.

use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lock {
    version: u32,
    #[serde(default)]
    package: Vec<Package>,
    /// `[patch]` entries no package uses; `[metadata]` of a current lock holds nothing a build reads.
    #[serde(default, rename = "patch")]
    _patch: Option<toml::Value>,
    #[serde(default, rename = "metadata")]
    _metadata: Option<toml::Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Package {
    name: String,
    version: String,
    source: Option<String>,
    checksum: Option<String>,
    #[serde(default)]
    dependencies: Vec<String>,
}

type Id<'a> = (&'a str, &'a str, Option<&'a str>);
type Held<'a> = (Option<&'a str>, BTreeSet<Id<'a>>);

impl Package {
    fn id(&self) -> Id<'_> {
        (&self.name, &self.version, self.source.as_deref())
    }
}

fn parse(text: &[u8]) -> Result<Lock, String> {
    let text = std::str::from_utf8(text).map_err(|_| "it is not UTF-8".to_owned())?;
    let lock: Lock = toml::from_str(text).map_err(|error| error.message().to_owned())?;
    // Older formats keep the checksums apart, in `[metadata]`.
    match lock.version {
        3 | 4 => Ok(lock),
        other => Err(format!("lock format {other} is not known")),
    }
}

/// The one package a dependency entry (`name`, `name version` or `name version (source)`) names.
fn named<'a>(lock: &'a Lock, entry: &str) -> Result<&'a Package, String> {
    let mut parts = entry.splitn(3, ' ');
    let name = parts.next().unwrap_or_default();
    let version = parts.next();
    let source = parts
        .next()
        .map(|part| part.trim_start_matches('(').trim_end_matches(')'));
    let mut found = lock.package.iter().filter(|package| {
        package.name == name
            && version.is_none_or(|version| package.version == version)
            && source.is_none_or(|source| package.source.as_deref() == Some(source))
    });
    match (found.next(), found.next()) {
        (Some(package), None) => Ok(package),
        _ => Err(format!("the dependency {entry:?} names no one package")),
    }
}

/// Everything reachable from the workspace packages `roots`.
fn tree<'a>(
    lock: &'a Lock,
    roots: &BTreeSet<String>,
) -> Result<BTreeMap<Id<'a>, Held<'a>>, String> {
    let mut open = Vec::new();
    for root in roots {
        let mut found = lock
            .package
            .iter()
            .filter(|package| &package.name == root && package.source.is_none());
        match (found.next(), found.next()) {
            (Some(package), None) => open.push(package),
            _ => return Err(format!("it holds no one workspace package {root:?}")),
        }
    }
    let mut held = BTreeMap::new();
    while let Some(package) = open.pop() {
        if held.contains_key(&package.id()) {
            continue;
        }
        let mut edges = BTreeSet::new();
        for entry in &package.dependencies {
            let next = named(lock, entry)?;
            edges.insert(next.id());
            open.push(next);
        }
        held.insert(package.id(), (package.checksum.as_deref(), edges));
    }
    Ok(held)
}

/// `None` when `roots` are built from the same dependencies under both lock files, else why not.
pub fn difference(before: &[u8], after: &[u8], roots: &BTreeSet<String>) -> Option<String> {
    let compare = || -> Result<Option<String>, String> {
        if roots.is_empty() {
            return Err("no released package is known".to_owned());
        }
        let (before, after) = (parse(before)?, parse(after)?);
        let (old, new) = (tree(&before, roots)?, tree(&after, roots)?);
        // A package that came or went says more than the ones that only point at it.
        let differs = old
            .keys()
            .find(|id| !new.contains_key(*id))
            .or_else(|| new.keys().find(|id| !old.contains_key(*id)))
            .or_else(|| {
                old.iter()
                    .find(|(id, held)| new.get(*id) != Some(held))
                    .map(|(id, _)| id)
            });
        Ok(differs.map(|(name, version, _)| {
            format!("{name} {version} differs in the tree of the released packages")
        }))
    };
    compare().unwrap_or_else(Some)
}

#[cfg(test)]
mod tests {
    use super::difference;
    use std::collections::BTreeSet;

    const REGISTRY: &str = "registry+https://github.com/rust-lang/crates.io-index";

    fn lock(cidf: &str, sum: &str, extra: &str) -> Vec<u8> {
        format!(
            r#"version = 4
[[package]]
name = "cidd"
version = "0.1.0"
dependencies = ["cidf", "serde"]

[[package]]
name = "cidf"
version = "0.1.0"
source = "git+https://example.invalid/cidf?branch=main#{cidf}"

[[package]]
name = "nixdeploy"
version = "0.3.0"
dependencies = ["serde"{extra}]

[[package]]
name = "serde"
version = "1.0.0"
source = "{REGISTRY}"
checksum = "{sum}"
"#
        )
        .into_bytes()
    }

    fn roots(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn a_change_outside_the_tree_of_the_released_package_is_none() {
        let (before, after) = (lock("aaa", "1", ""), lock("bbb", "1", ""));
        assert_eq!(difference(&before, &after, &roots(&["nixdeploy"])), None);
        assert!(difference(&before, &after, &roots(&["cidd"]))
            .is_some_and(|why| why.starts_with("cidf 0.1.0 differs")));
        assert!(difference(&before, &after, &roots(&["cidd", "nixdeploy"])).is_some());
    }

    #[test]
    fn a_checksum_or_an_edge_in_the_tree_is_a_change() {
        let before = lock("aaa", "1", "");
        for after in [lock("aaa", "2", ""), lock("aaa", "1", ", \"cidf\"")] {
            assert!(difference(&before, &after, &roots(&["nixdeploy"])).is_some());
        }
    }

    #[test]
    fn what_cannot_be_told_is_a_change() {
        let good = lock("aaa", "1", "");
        let text = String::from_utf8(good.clone()).unwrap();
        let roots_of = roots(&["nixdeploy"]);
        for bad in [
            text.replace("version = 4", "version = 2"),
            text.replace("version = 4", "version = 4\nsurprise = 1"),
            text.replace("checksum", "surprise"),
            text.replace("\"serde\"]", "\"gone\"]"),
            text.replace("name = \"nixdeploy\"", "name = \"other\""),
            "not toml [".to_owned(),
        ] {
            assert!(
                difference(&good, bad.as_bytes(), &roots_of).is_some(),
                "{bad}"
            );
        }
        assert!(difference(&good, &good, &roots(&[])).is_some());
        assert_eq!(difference(&good, &good, &roots_of), None);
    }
}
