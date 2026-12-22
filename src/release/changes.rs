//! The list of commits in a release's text: the subjects of the commits that touch the program's directory (the directory of
//! its version file) since the program's own previous release tag, oldest first, merge commits left aside (the commits they
//! bring in are listed themselves). Everything is read from the forge (a release job holds a checkout of one commit, no
//! history), and the same tags and commit give the same text.
//!
//! A commit subject is text of anybody's: the list stands in a fenced block, where nothing is markup, a mention or a link,
//! and no line of it can close the fence (each starts with `- `).

use crate::release::forge::Forge;
use crate::release::version::Version;
use crate::Result;
use serde_json::Value;
use std::path::Path;

/// The characters one subject may take in the list.
const SUBJECT_LIMIT: usize = 200;
/// The entries asked for per page.
const PAGE: usize = 50;

/// What the release `version` of the program with the tag form `prefix` (`v` or `<product>-v`) brings, in at most
/// `budget` bytes (the line that says what was left out not counted, at most 64 bytes).
pub fn section(
    forge: &Forge,
    prefix: &str,
    version: Version,
    version_file: &str,
    sha: &str,
    budget: usize,
) -> Result<String> {
    let Some(previous) = previous_tag(forge, prefix, version)? else {
        return Ok("first release".into());
    };
    let subjects = subjects(forge, &previous, version_file, sha)?;
    if subjects.is_empty() {
        return Ok(format!(
            "No commit touched this program's directory since {previous}."
        ));
    }
    Ok(render(&previous, &subjects, budget))
}

/// The tag of the highest version below `version` among those of the form `<prefix><version>`.
fn previous_tag(forge: &Forge, prefix: &str, version: Version) -> Result<Option<String>> {
    let key = |v: Version| (v.major, v.minor, v.patch);
    let mut best: Option<((u64, u64, u64), String)> = None;
    for tag in forge.pages(&format!("tags?limit={PAGE}"))? {
        let Some(name) = tag.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(Ok(found)) = name.strip_prefix(prefix).map(Version::parse) else {
            continue;
        };
        let found = key(found);
        if found < key(version) && best.as_ref().is_none_or(|(held, _)| found > *held) {
            best = Some((found, name.to_owned()));
        }
    }
    Ok(best.map(|(_, name)| name))
}

/// The subjects since `previous`, oldest first.
fn subjects(forge: &Forge, previous: &str, version_file: &str, sha: &str) -> Result<Vec<String>> {
    let directory = Path::new(version_file)
        .parent()
        .and_then(Path::to_str)
        .filter(|directory| !directory.is_empty())
        .map(|directory| format!("&path={}", encode(directory)))
        .unwrap_or_default();
    let commits = forge.pages(&format!(
        "commits?sha={sha}&not={}&limit={PAGE}&stat=false&verification=false&files=false{directory}",
        encode(previous)
    ))?;
    let mut subjects: Vec<String> = commits
        .iter()
        .filter(|commit| commit["parents"].as_array().is_none_or(|p| p.len() < 2))
        .map(|commit| plain(commit["commit"]["message"].as_str().unwrap_or_default()))
        .collect();
    subjects.reverse(); // the forge answers newest first
    Ok(subjects)
}

/// The first line of a commit message, without control and direction characters, cut at [`SUBJECT_LIMIT`].
fn plain(message: &str) -> String {
    let mut characters = message
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .map(|c| match c {
            c if c.is_control() => ' ',
            '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => ' ',
            c => c,
        });
    let mut subject: String = characters.by_ref().take(SUBJECT_LIMIT).collect();
    if characters.next().is_some() {
        subject.push_str("...");
    }
    subject.trim_end().to_owned()
}

fn render(previous: &str, subjects: &[String], budget: usize) -> String {
    let head = format!("Commits since {previous}:\n\n```text\n");
    let tail = "```";
    let mut list = String::new();
    let mut listed = 0;
    for subject in subjects {
        let line = format!("- {subject}\n");
        if head.len() + list.len() + line.len() + tail.len() > budget {
            break;
        }
        list.push_str(&line);
        listed += 1;
    }
    let left = subjects.len() - listed;
    if listed == 0 {
        return format!("{left} commits since {previous} left out: the text is full.");
    }
    if left == 0 {
        format!("{head}{list}{tail}")
    } else {
        format!("{head}{list}{tail}\n{left} more commits left out.")
    }
}

/// Percent encoding of a value in a query.
fn encode(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'/' => {
                (b as char).to_string()
            }
            b => format!("%{b:02X}"),
        })
        .collect()
}
