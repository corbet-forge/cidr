//! What of a repository goes into a release: the declared `inputs` of a program, and what of them changed between the
//! commit a release was built from and the commit `main` holds now.

use super::glob::glob_match;
use super::Config;
use crate::{Error, Result};
use cidf::TreeFile;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use walkdir::WalkDir;

/// The paths that go into every release, declared or not: the release declaration and its scripts, and what picks the
/// toolchain and the dependencies of a build.
const ALWAYS: [&str; 5] = [
    ".ci",
    ".cargo",
    "Cargo.lock",
    "rust-toolchain",
    "rust-toolchain.toml",
];

/// What a build also reads from every directory above the version file, and from that directory itself: the manifest an
/// inherited version, `[profile]`, `[patch]` or `[workspace.dependencies]` stand in, and the lock and toolchain beside it.
const ABOVE: [&str; 5] = [
    "Cargo.toml",
    ".cargo",
    "Cargo.lock",
    "rust-toolchain",
    "rust-toolchain.toml",
];

/// The most paths a message names.
const LISTED: usize = 20;

/// Every declared input is a relative path or glob inside the repository.
pub fn check_declared(inputs: &[String], name: &str) -> Result<()> {
    for input in inputs {
        if input
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        {
            return Err(Error::Refused(format!(
                "program {name}: inputs: {input:?} is not a path or glob inside the repository"
            )));
        }
    }
    Ok(())
}

/// Whether `pattern` covers `path`: it matches the path itself, or a directory the path is in.
fn covers(pattern: &str, path: &str) -> bool {
    glob_match(pattern, path)
        || path
            .match_indices('/')
            .any(|(end, _)| glob_match(pattern, &path[..end]))
}

/// The first declared input that covers no file of `tree`: a misspelt one would hide every change.
pub fn unmatched<'a>(inputs: &'a [String], tree: &[TreeFile]) -> Option<&'a str> {
    inputs
        .iter()
        .find(|input| !tree.iter().any(|file| covers(input, &file.path)))
        .map(String::as_str)
}

/// [`unmatched`] against the checkout at `repo`, so that a misspelt input is told at the first run and not only once
/// `main` has moved.
pub fn unmatched_in_checkout<'a>(inputs: &'a [String], repo: &Path) -> Result<Option<&'a str>> {
    let mut open: Vec<&str> = inputs.iter().map(String::as_str).collect();
    let walk = WalkDir::new(repo)
        .into_iter()
        .filter_entry(|entry| entry.file_name() != ".git");
    for entry in walk {
        if open.is_empty() {
            break;
        }
        let entry =
            entry.map_err(|error| Error::Failed(format!("cannot list the checkout: {error}")))?;
        if entry.file_type().is_dir() {
            continue;
        }
        if let Some(path) = entry.path().strip_prefix(repo).ok().and_then(Path::to_str) {
            open.retain(|input| !covers(input, path));
        }
    }
    Ok(open.first().copied())
}

/// The paths that were added, removed or changed (content or mode) between two listings, sorted. A file whose content
/// the forge does not name counts as changed.
pub fn changed(before: &[TreeFile], after: &[TreeFile]) -> Vec<String> {
    let by_path = |tree: &[TreeFile]| -> BTreeMap<String, (Option<String>, Option<String>)> {
        tree.iter()
            .map(|file| (file.path.clone(), (file.sha.clone(), file.mode.clone())))
            .collect()
    };
    let (before, after) = (by_path(before), by_path(after));
    let mut paths: Vec<String> = before
        .iter()
        .filter(|(path, held)| held.0.is_none() || after.get(*path) != Some(held))
        .map(|(path, _)| path.clone())
        .chain(
            after
                .keys()
                .filter(|path| !before.contains_key(*path))
                .cloned(),
        )
        .collect();
    paths.sort();
    paths
}

/// A declared file name as the tree writes it: without `.` components.
fn in_tree(path: &str) -> String {
    let parts: Vec<&str> = path
        .split('/')
        .filter(|part| *part != "." && !part.is_empty())
        .collect();
    parts.join("/")
}

/// Whether `path` is one of [`ABOVE`] in the directory of `version_file` or in a directory above it.
fn read_from_above(version_file: &str, path: &str) -> bool {
    let (directory, name) = path.rsplit_once('/').unwrap_or(("", path));
    // `.cargo` is a directory: what counts is where it stands.
    let (directory, name) = match directory.rsplit_once('/').unwrap_or(("", directory)) {
        (above, ".cargo") => (above, ".cargo"),
        _ => (directory, name),
    };
    let of_version = version_file.rsplit_once('/').map_or("", |(dir, _)| dir);
    ABOVE.contains(&name)
        && (directory.is_empty()
            || of_version == directory
            || of_version
                .strip_prefix(directory)
                .is_some_and(|rest| rest.starts_with('/')))
}

/// The changed paths that go into `config`'s release.
pub fn used(config: &Config, changed: &[String]) -> Vec<String> {
    let version = in_tree(&config.version);
    // Files cidr reads itself, taken literally: they count whether or not `inputs` names them.
    let files: Vec<String> = config
        .pins
        .iter()
        .chain(config.notes.iter())
        .map(|file| in_tree(file))
        .chain([version.clone()])
        .collect();
    let declared: Vec<&str> = config
        .inputs
        .iter()
        .map(String::as_str)
        .chain(ALWAYS)
        .collect();
    changed
        .iter()
        .filter(|path| {
            files.contains(path)
                || read_from_above(&version, path)
                || declared.iter().any(|pattern| covers(pattern, path))
        })
        .cloned()
        .collect()
}

/// Whether a changed lock file may be judged by the released packages alone: not one that `pins` or `notes` name, which
/// cidr reads as they stand.
pub fn judged_as_lock(config: &Config, path: &str) -> bool {
    path.rsplit('/').next() == Some("Cargo.lock")
        && !config
            .pins
            .iter()
            .chain(config.notes.iter())
            .any(|file| in_tree(file) == path)
}

/// The manifests of the packages whose files go into `config`'s release: the version file, and for every file a declared
/// input covers the nearest `Cargo.toml` above it.
pub fn released_manifests(config: &Config, tree: &[TreeFile]) -> BTreeSet<String> {
    let manifests: BTreeSet<&str> = tree
        .iter()
        .map(|file| file.path.as_str())
        .filter(|path| path.rsplit('/').next() == Some("Cargo.toml"))
        .collect();
    let nearest = |path: &str| {
        let mut directory = path;
        loop {
            directory = directory.rsplit_once('/').map_or("", |(above, _)| above);
            let manifest = match directory {
                "" => "Cargo.toml".to_owned(),
                directory => format!("{directory}/Cargo.toml"),
            };
            if manifests.contains(manifest.as_str()) {
                return Some(manifest);
            }
            if directory.is_empty() {
                return None;
            }
        }
    };
    tree.iter()
        .filter(|file| config.inputs.iter().any(|input| covers(input, &file.path)))
        .filter_map(|file| nearest(&file.path))
        .chain([in_tree(&config.version)])
        .collect()
}

/// The paths for a message, the first [`LISTED`] of them.
pub fn listed(paths: &[String]) -> String {
    match paths.len() {
        0 => "no file (an empty commit)".to_owned(),
        length if length <= LISTED => paths.join(", "),
        length => format!(
            "{} and {} more",
            paths[..LISTED].join(", "),
            length - LISTED
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{changed, covers, read_from_above};
    use cidf::TreeFile;

    fn file(path: &str, sha: &str, mode: &str) -> TreeFile {
        TreeFile {
            path: path.into(),
            size: None,
            sha: Some(sha.into()),
            mode: Some(mode.into()),
        }
    }

    #[test]
    fn a_directory_name_covers_what_is_below_it_and_not_its_neighbours() {
        assert!(covers("src", "src/a/b.rs"));
        assert!(covers("src/**", "src/a/b.rs"));
        assert!(covers("crates/*/src", "crates/x/src/lib.rs"));
        assert!(!covers("src", "src2/a.rs"));
        assert!(!covers("contrib/kache", "contrib/sccache/wrapper"));
    }

    #[test]
    fn what_stands_above_the_version_file_is_read_and_what_stands_beside_the_way_is_not() {
        let version = "a/b/Cargo.toml";
        for read in [
            "Cargo.toml",
            "a/Cargo.toml",
            "a/Cargo.lock",
            "a/b/Cargo.lock",
            "a/rust-toolchain.toml",
            "a/.cargo/config.toml",
        ] {
            assert!(read_from_above(version, read), "{read}");
        }
        for other in [
            "a/c/Cargo.toml",
            "a/b/c/Cargo.toml",
            "ab/Cargo.toml",
            "a/README.md",
        ] {
            assert!(!read_from_above(version, other), "{other}");
        }
    }

    #[test]
    fn a_changed_mode_an_added_and_a_removed_file_are_changes() {
        let before = [
            file("a", "1", "100644"),
            file("b", "1", "100644"),
            file("c", "1", "100644"),
        ];
        let after = [
            file("a", "1", "100755"),
            file("b", "1", "100644"),
            file("d", "1", "100644"),
        ];
        assert_eq!(changed(&before, &after), ["a", "c", "d"]);
    }
}
