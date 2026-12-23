//! What is verified before any credential is taken in hand.
//!
//! 1. The tag names a commit, and the forge verifies the tag's signature as a key of the declared signer (an annotated tag; a
//!    lightweight tag signs nothing). `--signature commit` judges the commit's own signature instead.
//! 2. The tagged commit is an ancestor of `main` (main's tip is usually an unsigned queue merge: the tip is not judged).
//! 3. Every CI status of the commit except this flow's own is success (a pending one is waited for, up to a bound); a commit
//!    with no status is judged by its newest run of the CI workflow. A status list the forge says is longer than what was read,
//!    or that stopped at the page limit, is refused: a red status could be missing from it.
//! 4. The release is public, its `release-record.json` is the file `SHA256SUMS` covers, every asset's digest in the record is
//!    the sums' digest and every size is the forge's, every address is on this forge. The files of a binary channel
//!    that will be uploaded are downloaded and their bytes are checked against the record before they are handed to anything
//!    ([`fetch_verified`]); the bytes of a package channel are the spool's ([`super::spool`]), never the release's.
use crate::release::channels::read_release;
use crate::release::forge::Forge;
use crate::release::record::Record;
use crate::worker::pack::sha256_hex;
use crate::{Error, Result};
use cidf::StatusState;
use std::collections::BTreeMap;
use std::time::Duration;

fn refused(message: impl Into<String>) -> Error {
    Error::Refused(message.into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signature {
    Tag,
    Commit,
}

#[derive(Debug, Clone)]
pub struct Gates {
    pub signer: String,
    pub signature: Signature,
    /// The branch the tagged commit must be on.
    pub branch: String,
    pub ci_wait: Duration,
    pub ci_poll: Duration,
    /// The workflow whose newest run judges a commit that carries no status.
    pub ci_workflow: String,
}

/// Whether a commit status context is this flow's own, and so never counts as CI: the status of the publication unit
/// (`release-publish`), the bindings of the releases (`release-sums/<tag>`) and the jobs of the release workflow itself
/// (`release / <job> (<event>)`, or `release-<program> / <job> (<event>)` where a repository holds several programs): the
/// release run is the one that starts the unit, so waiting for it would wait for the unit's own start. A context that merely
/// starts with "release" (a CI job `release-notes / lint`) is CI and counts.
pub fn is_own_context(context: &str, program: &str) -> bool {
    context == "release-publish"
        || context.starts_with("release-sums/")
        || context.starts_with("release / ")
        || context.starts_with(&format!("release-{program} / "))
}

/// What the gates found.
pub struct Verified {
    pub commit: String,
    pub record: Record,
    /// The bytes of the release's `SHA256SUMS`, which the record was checked against: what the commit status
    /// `release-sums/<tag>` binds.
    pub sums: Vec<u8>,
}

/// The state of the CI of a commit: the latest state of every context but this flow's own.
#[derive(Debug, PartialEq, Eq)]
pub enum Ci {
    Success(String),
    Failure(String),
    Pending(String),
    /// No status and no run.
    None,
}

/// The CI state of the statuses of a commit: the latest state of every context that is not this flow's own ([`is_own_context`],
/// for the release of `program`).
pub fn ci_from_statuses(statuses: &[cidf::CommitStatus], program: &str) -> Ci {
    // Newest first: the first of a context is its current state.
    let mut latest: BTreeMap<&str, StatusState> = BTreeMap::new();
    for status in statuses {
        if is_own_context(&status.context, program) {
            continue;
        }
        latest
            .entry(status.context.as_str())
            .or_insert(status.state);
    }
    if latest.is_empty() {
        return Ci::None;
    }
    let list = latest
        .iter()
        .map(|(context, state)| format!("{context}={}", state.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    if latest
        .values()
        .any(|s| matches!(s, StatusState::Failure | StatusState::Error))
    {
        Ci::Failure(list)
    } else if latest.values().all(|s| *s == StatusState::Success) {
        Ci::Success(list)
    } else {
        Ci::Pending(list)
    }
}

pub fn ci_from_runs(runs: &[cidf::WorkflowRun], workflow: &str) -> Ci {
    let newest = runs
        .iter()
        .filter(|run| run.workflow == workflow)
        .max_by_key(|run| run.id);
    match newest {
        None => Ci::None,
        Some(run) => {
            let text = format!("the newest {workflow} run ({})", run.status);
            match run.status.as_str() {
                "success" => Ci::Success(text),
                "failure" | "cancelled" | "skipped" => Ci::Failure(text),
                _ => Ci::Pending(text),
            }
        }
    }
}

fn gate_ci(
    forge: &Forge,
    commit: &str,
    program: &str,
    gates: &Gates,
    sleep: &dyn Fn(Duration),
) -> Result<()> {
    let mut waited = Duration::ZERO;
    loop {
        // A list that may be cut short is never judged: a red status could be missing from it.
        let listing = forge.api.statuses_listing(&forge.repo, commit)?;
        if !listing.is_complete() {
            return Err(refused(format!(
                "the statuses of {commit} may be cut short (truncated: {}, the forge counts {:?}, read {}): CI is not judged on a part of them",
                listing.truncated,
                listing.total,
                listing.items.len()
            )));
        }
        let mut state = ci_from_statuses(&listing.items, program);
        if state == Ci::None {
            let runs = forge.api.commit_runs(&forge.repo, commit)?;
            state = ci_from_runs(&runs, &gates.ci_workflow);
        }
        match state {
            Ci::Success(via) => {
                eprintln!("cidr release publish: gate ci: green ({via})");
                return Ok(());
            }
            Ci::Failure(via) => return Err(refused(format!("CI of {commit} is red ({via})"))),
            Ci::Pending(_) | Ci::None => {
                if waited >= gates.ci_wait {
                    return Err(refused(format!(
                        "CI of {commit} is still pending or has no result after {} seconds",
                        gates.ci_wait.as_secs()
                    )));
                }
                eprintln!("cidr release publish: gate ci: pending, waiting");
                sleep(gates.ci_poll);
                waited += gates.ci_poll.max(Duration::from_secs(1));
            }
        }
    }
}

/// Run the gates for `tag` (and `expected_commit` when the unit was started for one).
pub fn verify(
    forge: &Forge,
    tag: &str,
    expected_commit: Option<&str>,
    gates: &Gates,
    sleep: &dyn Fn(Duration),
) -> Result<Verified> {
    // Not found is a failure with its reason, never a quiet skip: the forge answers 404 for a repository that does not exist
    // and for a private one to anybody who cannot read it, so the unit's own credential must be able to read it.
    if forge.api.repository(&forge.repo)?.is_none() {
        return Err(refused(format!(
            "the repository {} is not found on the forge: it does not exist, or the credential this unit reads with cannot read it (a private repository answers 404 to anybody who cannot): nothing is released from it",
            forge.repo
        )));
    }
    let commit = forge.tag_commit(tag)?.ok_or_else(|| {
        refused(format!(
            "{} has no tag {tag}: the tag is not found on the forge, so there is nothing to release",
            forge.repo
        ))
    })?;
    if let Some(expected) = expected_commit {
        if expected != commit {
            return Err(refused(format!(
                "the tag {tag} names {commit}, not {expected}, the commit this run was started for"
            )));
        }
    }
    let (subject, found) = match gates.signature {
        Signature::Tag => ("tag", forge.api.tag_verification(&forge.repo, tag)?),
        Signature::Commit => (
            "commit",
            forge.api.commit_verification(&forge.repo, &commit)?,
        ),
    };
    let found = found.ok_or_else(|| {
        refused(format!(
            "the {subject} {tag} carries no signature the forge can verify (a tag must be annotated and signed)"
        ))
    })?;
    if !found.verified {
        return Err(refused(format!(
            "the forge does not verify the signature of the {subject} {tag} ({})",
            found.reason
        )));
    }
    if !found.reason.starts_with(&format!("{} / ", gates.signer)) {
        return Err(refused(format!(
            "the signature of the {subject} {tag} is not a key of {} ({})",
            gates.signer, found.reason
        )));
    }
    eprintln!(
        "cidr release publish: gate signature: verified ({})",
        found.reason
    );

    let head = forge.branch_head(&gates.branch)?;
    if !forge.api.is_ancestor(&forge.repo, &commit, &head)? {
        return Err(refused(format!(
            "{commit} is not on {} of {}",
            gates.branch, forge.repo.name
        )));
    }
    eprintln!(
        "cidr release publish: gate {}: {commit} is on it",
        gates.branch
    );

    // The record is read first: its program names the release workflow whose own statuses the CI gate leaves out. It is
    // checked against the commit before the CI is looked at; no credential of a registry is involved anywhere here.
    let (record, sums) = read_release(forge, tag)?;
    if record.commit != commit {
        return Err(refused(format!(
            "the record of {tag} is for {}, not for {commit}",
            record.commit
        )));
    }
    gate_ci(forge, &commit, &record.program, gates, sleep)?;
    Ok(Verified {
        commit,
        record,
        sums,
    })
}

/// The bytes of one asset of the public release `tag`, checked against the record's size and digest.
pub fn fetch_verified(forge: &Forge, tag: &str, record: &Record, file: &str) -> Result<Vec<u8>> {
    let release = forge
        .release(tag)?
        .ok_or_else(|| refused(format!("release {tag} is not there")))?;
    let listed = release
        .file(file)
        .ok_or_else(|| refused(format!("release {tag} holds no {file}")))?;
    let (size, sha256) = match record.assets.iter().find(|asset| asset.name == file) {
        Some(asset) => (asset.size, asset.sha256.clone()),
        None => {
            let package = record
                .packages
                .iter()
                .find(|package| package.file == file)
                .ok_or_else(|| {
                    refused(format!(
                        "{file} is neither an asset nor a package of the record of {tag}"
                    ))
                })?;
            (listed.size, package.sha256.clone())
        }
    };
    let bytes = forge.download(listed)?;
    if bytes.len() as u64 != size {
        return Err(refused(format!(
            "{file} of {tag} has {} bytes, the record says {size}",
            bytes.len()
        )));
    }
    let got = sha256_hex(&bytes);
    if got != sha256 {
        return Err(refused(format!(
            "{file} of {tag} is {got}, the record says {sha256}: not handed to anything"
        )));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cidf::{CommitStatus, StatusState, WorkflowRun};

    /// A status as cidf reads one. Made from its fields as data, so a field cidf adds later does not stop this from compiling.
    fn status_with(
        state: StatusState,
        context: &str,
        description: &str,
        created: &str,
    ) -> CommitStatus {
        serde_json::from_value(serde_json::json!({
            "state": state, "context": context, "description": description, "created": created,
        }))
        .unwrap()
    }

    fn status(context: &str, state: StatusState) -> CommitStatus {
        status_with(state, context, "", "")
    }

    #[test]
    fn the_latest_state_of_each_context_counts_and_the_flows_own_never_does() {
        // Newest first: ci failed, then succeeded again earlier in the list (older), release-publish red is the flow's own.
        let list = [
            status("ci", StatusState::Success),
            status("ci", StatusState::Failure),
            status("release-publish", StatusState::Failure),
            status("release-sums/v1.0.0", StatusState::Pending),
            status("release / promote (push)", StatusState::Pending),
            status("release-prog / promote (push)", StatusState::Pending),
            status("lint", StatusState::Success),
        ];
        assert!(matches!(ci_from_statuses(&list, "prog"), Ci::Success(_)));
        let list = [
            status("ci", StatusState::Failure),
            status("lint", StatusState::Success),
        ];
        assert!(matches!(ci_from_statuses(&list, "prog"), Ci::Failure(_)));
        let list = [
            status("ci", StatusState::Pending),
            status("lint", StatusState::Success),
        ];
        assert!(matches!(ci_from_statuses(&list, "prog"), Ci::Pending(_)));
        assert_eq!(
            ci_from_statuses(&[status("release-publish", StatusState::Failure)], "prog"),
            Ci::None
        );
        assert_eq!(ci_from_statuses(&[], "prog"), Ci::None);
    }

    #[test]
    fn a_ci_context_that_merely_starts_with_release_is_ci_and_counts() {
        for context in [
            "release-notes / lint (push)",
            "releases / check (push)",
            "release-other / build (push)",
            "release",
            "release-sum / x",
            "ci / release (push)",
        ] {
            assert!(!is_own_context(context, "prog"), "{context}");
            assert!(
                matches!(
                    ci_from_statuses(&[status(context, StatusState::Failure)], "prog"),
                    Ci::Failure(_)
                ),
                "{context}"
            );
        }
        for context in [
            "release-publish",
            "release-sums/v1.2.0",
            "release-sums/prog-v1.2.0",
            "release / preflight (push)",
            "release-prog / promote (push)",
        ] {
            assert!(is_own_context(context, "prog"), "{context}");
        }
    }

    #[test]
    fn a_commit_without_status_is_judged_by_its_newest_run_of_the_ci_workflow() {
        let run = |id, workflow: &str, status: &str| WorkflowRun {
            id,
            workflow: workflow.into(),
            status: status.into(),
        };
        let runs = [
            run(1, "ci.yml", "failure"),
            run(3, "ci.yml", "success"),
            run(4, "other.yml", "failure"),
        ];
        assert!(matches!(ci_from_runs(&runs, "ci.yml"), Ci::Success(_)));
        assert!(matches!(
            ci_from_runs(&[run(2, "ci.yml", "running")], "ci.yml"),
            Ci::Pending(_)
        ));
        assert!(matches!(
            ci_from_runs(&[run(2, "ci.yml", "cancelled")], "ci.yml"),
            Ci::Failure(_)
        ));
        assert_eq!(
            ci_from_runs(&[run(2, "other.yml", "success")], "ci.yml"),
            Ci::None
        );
    }
}
