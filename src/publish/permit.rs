//! The publication permit: which channels of which repository may be published, and where.
//!
//! What a product asks for (`channels` of its release table) and what it is allowed are two things. The permit is a file of the
//! owner's (a private declarations repository, read by the unit), and the effective plan is the two together: a channel the
//! table asks for and the permit does not allow is a visible refusal, never a silent skip; a channel the permit allows and the
//! table does not ask for is left alone.
use crate::{Error, Result};
use serde::Deserialize;
use std::collections::BTreeMap;

pub use crate::release::CHANNELS;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tap {
    /// The package-manager repository on the forge, `owner/name`.
    pub tap: String,
    /// The branch to commit to (default: the repository's default branch).
    #[serde(default)]
    pub branch: Option<String>,
    /// The commit's author and committer, `Name <email>`-free: both or neither.
    #[serde(default)]
    pub author_name: Option<String>,
    #[serde(default)]
    pub author_email: Option<String>,
    /// The owner of the package-manager repository takes over a hand-written file once.
    #[serde(default)]
    pub adopt: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Deb {
    pub distribution: String,
    pub component: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Aur {
    /// The canonical source of each package, `name -> address` (the recipe's `source` line must name it).
    #[serde(default)]
    pub sources: BTreeMap<String, String>,
    /// The commit identity of the push to the AUR.
    pub author_name: String,
    pub author_email: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    /// `owner/name`.
    pub name: String,
    pub channels: Vec<String>,
    #[serde(default)]
    pub homebrew: Option<Tap>,
    #[serde(default)]
    pub scoop: Option<Tap>,
    #[serde(default)]
    pub deb: Option<Deb>,
    #[serde(default)]
    pub aur: Option<Aur>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Permit {
    pub schema: u32,
    #[serde(default, rename = "repository")]
    pub repositories: Vec<Entry>,
}

impl Permit {
    pub fn parse(text: &str) -> Result<Permit> {
        let permit: Permit = toml::from_str(text)?;
        if permit.schema != 1 {
            return Err(Error::Refused(format!(
                "the publication permit has schema {}, this cidr reads 1",
                permit.schema
            )));
        }
        let mut seen = Vec::new();
        for entry in &permit.repositories {
            if seen.contains(&&entry.name) {
                return Err(Error::Refused(format!(
                    "the permit lists {} twice",
                    entry.name
                )));
            }
            seen.push(&entry.name);
            for channel in &entry.channels {
                if !CHANNELS.contains(&channel.as_str()) {
                    return Err(Error::Refused(format!(
                        "the permit names {channel:?} for {}, which is not a channel ({})",
                        entry.name,
                        CHANNELS.join(", ")
                    )));
                }
            }
            for (channel, tap) in [("homebrew", &entry.homebrew), ("scoop", &entry.scoop)] {
                if let Some(tap) = tap {
                    if cidf::RepoId::parse(&tap.tap).is_err() {
                        return Err(Error::Refused(format!(
                            "the permit's {channel} tap {:?} for {} is not owner/name",
                            tap.tap, entry.name
                        )));
                    }
                    if tap.author_name.is_some() != tap.author_email.is_some() {
                        return Err(Error::Refused(format!(
                            "the permit's {channel} author name and email of {} go together",
                            entry.name
                        )));
                    }
                }
            }
        }
        Ok(permit)
    }

    pub fn entry(&self, repository: &str) -> Option<&Entry> {
        self.repositories
            .iter()
            .find(|entry| entry.name == repository)
    }
}

/// The channels to publish: those the release table asks for (`asked`) and the permit allows. A channel asked for and not
/// allowed refuses the run, naming it: the two lists disagree and a person decides which is right.
pub fn effective(entry: &Entry, asked: &[String]) -> Result<Vec<String>> {
    let missing: Vec<&str> = asked
        .iter()
        .filter(|channel| channel.as_str() != "forge" && !entry.channels.contains(channel))
        .map(String::as_str)
        .collect();
    if !missing.is_empty() {
        return Err(Error::Refused(format!(
            "{} asks for the channels {} and the permit does not allow them (a first publish is the owner's): the table and the permit disagree",
            entry.name,
            missing.join(", ")
        )));
    }
    Ok(CHANNELS
        .iter()
        .filter(|channel| asked.iter().any(|a| a == *channel))
        .map(|channel| (*channel).to_owned())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PERMIT: &str = r#"
schema = 1

[[repository]]
name = "team/tool"
channels = ["crates", "npm", "homebrew"]

[repository.homebrew]
tap = "team/homebrew-tap"

[[repository]]
name = "team/other"
channels = ["pypi"]
"#;

    #[test]
    fn a_permit_names_repositories_channels_and_where() {
        let permit = Permit::parse(PERMIT).unwrap();
        let entry = permit.entry("team/tool").unwrap();
        assert_eq!(entry.channels, vec!["crates", "npm", "homebrew"]);
        assert_eq!(entry.homebrew.as_ref().unwrap().tap, "team/homebrew-tap");
        assert!(permit.entry("team/unknown").is_none());
    }

    #[test]
    fn a_bad_permit_is_refused() {
        for (from, to) in [
            ("schema = 1", "schema = 2"),
            ("\"crates\"", "\"cargo\""),
            ("tap = \"team/homebrew-tap\"", "tap = \"nope\""),
            ("name = \"team/other\"", "name = \"team/tool\""),
        ] {
            let text = PERMIT.replacen(from, to, 1);
            assert!(Permit::parse(&text).is_err(), "{from}");
        }
        assert!(Permit::parse(&format!("{PERMIT}\nknob = 1\n")).is_err());
    }

    #[test]
    fn the_effective_plan_is_what_is_asked_and_allowed_and_a_disagreement_refuses() {
        let permit = Permit::parse(PERMIT).unwrap();
        let entry = permit.entry("team/tool").unwrap();
        let asked = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            effective(entry, &asked(&["forge", "npm", "crates"])).unwrap(),
            vec!["crates", "npm"]
        );
        // Allowed and not asked is left alone.
        assert_eq!(
            effective(entry, &asked(&["forge"])).unwrap(),
            Vec::<String>::new()
        );
        let error = effective(entry, &asked(&["crates", "pypi", "aur"]))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("pypi, aur") && error.contains("disagree"),
            "{error}"
        );
    }
}
