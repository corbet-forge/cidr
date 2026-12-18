//! The resume of a draft: what a draft that an earlier run left may hold, and what stops the run.
use super::Config;
use crate::{Error, Result};
use cidf::draft::Draft;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

fn refused(message: impl Into<String>) -> Error {
    Error::Refused(message.into())
}

/// Settle a resumed draft against this run's `files`. What the draft may hold:
///
/// * a file of this run with exactly its bytes (kept);
/// * a truncated part of one (shorter, and a byte prefix of this run's file): removed, then uploaded again;
/// * a declared manifest (seal and the legs add their evidence to it) or a receipt whose content identity matches
///   (`receipt_identity`; run, job and time keys are the run's own): kept as it is;
/// * a receipt this run does not produce (the evidence of a leg), a leg's marker, and the `SHA256SUMS` of a promotion that
///   failed before it published: kept.
///
/// Anything else is refused: a draft never mixes two runs' bytes.
pub fn settle_existing(
    draft: &mut Draft<'_>,
    files: &BTreeMap<String, PathBuf>,
    config: &Config,
) -> Result<()> {
    let mut dropped = Vec::new();
    for (name, path) in files {
        let Some(held) = draft.release().file(name).cloned() else {
            continue;
        };
        let ours = fs::read(path)
            .map_err(|error| refused(format!("cannot read {}: {error}", path.display())))?;
        if held.size >= ours.len() as u64 {
            continue;
        }
        // Shorter: a part of an interrupted upload only when it is a prefix of this run's bytes.
        if draft.download(&held)? == ours[..held.size as usize] {
            dropped.push((name.clone(), ours.len() as u64));
        }
    }
    for (name, size) in dropped {
        draft.drop_wrong_size(&name, size)?;
    }
    let held = draft.release().files.clone();
    for file in held {
        let Some(path) = files.get(&file.name) else {
            if config.is_receipt(&file.name) {
                continue; // the evidence of a leg
            }
            if file.name == super::SUMS
                || file.name == super::RECORD
                || super::flow::is_marker(&file.name)
            {
                continue; // promotion's sums of an earlier try, a leg's marker: both are cidr's own and are written again
            }
            return Err(refused(format!(
                "the draft {} holds {}, which this run does not produce: delete the draft (cidr release discard) and release again",
                draft.release().tag,
                file.name
            )));
        };
        let theirs = draft.download(&file).map_err(|error| {
            refused(format!(
                "cannot compare the held file {}: {error}",
                file.name
            ))
        })?;
        let ours = fs::read(path)
            .map_err(|error| refused(format!("cannot read {}: {error}", path.display())))?;
        if theirs == ours {
            continue;
        }
        if config.manifests.contains(&file.name) {
            continue; // seal and the legs change the manifests
        }
        if config.is_receipt(&file.name) && same_identity(&theirs, &ours, &config.receipt_identity)
        {
            continue;
        }
        return Err(refused(format!(
            "the draft's {} differs from this run's: delete the draft (cidr release discard) and release again",
            file.name
        )));
    }
    Ok(())
}

/// Whether two receipts (JSON objects) agree on every identity key: each key present in both with the same value, and
/// present in at least one of them.
pub fn same_identity(held: &[u8], ours: &[u8], keys: &[String]) -> bool {
    let read = |bytes: &[u8]| -> Option<serde_json::Value> { serde_json::from_slice(bytes).ok() };
    let (Some(held), Some(ours)) = (read(held), read(ours)) else {
        return false;
    };
    keys.iter().all(|key| held.get(key) == ours.get(key))
        && keys.iter().any(|key| ours.get(key).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys() -> Vec<String> {
        vec!["source".to_owned(), "sha256".to_owned()]
    }

    #[test]
    fn receipts_agree_on_their_identity_keys_and_ignore_the_runs_own() {
        let held = br#"{"source":"abc","sha256":"1","run":"7","time":"x"}"#;
        let ours = br#"{"source":"abc","sha256":"1","run":"9","time":"y"}"#;
        assert!(same_identity(held, ours, &keys()));
        let other = br#"{"source":"def","sha256":"1","run":"9"}"#;
        assert!(!same_identity(held, other, &keys()));
    }

    #[test]
    fn a_receipt_without_any_identity_key_or_not_json_is_never_the_same() {
        let bare = br#"{"run":"7"}"#;
        assert!(!same_identity(bare, bare, &keys()));
        assert!(!same_identity(b"not json", b"not json", &keys()));
        assert!(!same_identity(
            br#"{"source":"a"}"#,
            br#"{"source":"a","sha256":"1"}"#,
            &keys()
        ));
    }
}
