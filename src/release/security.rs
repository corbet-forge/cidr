//! The "Security and dependencies" section the release notes end with: one fixed text, no network, the same on every forge.
use serde::Deserialize;

/// How the project's dependencies are kept safe, from `[security] dependencies` in `.ci/release.toml`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Dependencies {
    /// Renovate watches the dependencies and merges an update only when its tests pass (the default).
    #[default]
    Renovate,
    /// The dependencies are checked against RustSec advisories (`cargo deny`) in CI.
    CargoDeny,
    /// The text makes no statement about dependencies.
    None,
}

/// The section appended to the release notes.
pub fn release_section(dependencies: Dependencies) -> String {
    let sentence = match dependencies {
        Dependencies::Renovate => {
            "Dependencies are watched by Renovate with OSV vulnerability alerts; an update is merged only when its \
tests are green. "
        }
        Dependencies::CargoDeny => {
            "Dependencies are checked against RustSec advisories (cargo deny) in CI. "
        }
        Dependencies::None => "",
    };
    format!("## Security and dependencies\n\n{sentence}See the security policy for how to report a problem.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_section_names_the_dependency_sentence_and_the_policy() {
        let renovate = release_section(Dependencies::Renovate);
        assert!(renovate
            .starts_with("## Security and dependencies\n\nDependencies are watched by Renovate"));
        assert!(renovate.ends_with("See the security policy for how to report a problem."));
        assert!(release_section(Dependencies::CargoDeny).contains("cargo deny"));
        assert_eq!(
            release_section(Dependencies::None),
            "## Security and dependencies\n\nSee the security policy for how to report a problem."
        );
    }
}
