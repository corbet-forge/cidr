//! What of a repository goes into a release: the declared `inputs` of a program, and what of them changed between the
//! commit a release was built from and the commit `main` holds now.

use super::glob::glob_match;
use super::Config;
use crate::{Error, Result};
use cidf::TreeFile;
use std::collections::BTreeMap;

/// The paths that go into every release, declared or not: the release declaration and its scripts, and what picks the
/// toolchain and the dependencies of a build.
const ALWAYS: [&str; 5] = [
    ".ci",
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

/// The changed paths that go into `config`'s release.
pub fn used(config: &Config, changed: &[String]) -> Vec<String> {
    let declared = config
        .inputs
        .iter()
        .map(String::as_str)
        .chain(ALWAYS)
        .chain([config.version.as_str()])
        .chain(config.notes.as_deref());
    let declared: Vec<&str> = declared.collect();
    changed
        .iter()
        .filter(|path| declared.iter().any(|pattern| covers(pattern, path)))
        .cloned()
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
    use super::{changed, covers};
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
