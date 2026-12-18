//! The binding of a published release to its `SHA256SUMS`: the commit status `release-sums/<tag>`.
//!
//! A release whose files the forge lets any job of the repository write (the binaries of the macOS and Windows legs, a
//! Worker bundle published as a forge release) is read later by a unit that holds keys: the publish unit and the delivery
//! tool `cidd`. Those units cannot tell a replaced release from the one the run made, except through this record: once
//! the release is public, the job writes ONE commit status on the released commit with the context `release-sums/<tag>`
//! (the release's own tag: `cli-v0.1.1`, `delivery-ui-<40 hex>`), state `success`, and the description
//! `sha256:<lower-case hex SHA-256 of the SHA256SUMS bytes>`. The units require every status of THAT context on the commit
//! to carry the digest of the sums they fetched. One commit can hold several releases (several programs, a binary release
//! and a Worker delivery): each has its own context, so none stops another. A forge cannot delete a status, so a
//! later replacement of the release can only add a conflicting one and is refused: tamper-evident, not tamper-proof (the
//! job token that writes the release writes the status as well).
//!
//! The rule of the writer, whichever command calls it:
//!
//! * **written once**: when the commit has no status of the tag's context, one is written; a second call with the same digest
//!   writes nothing (the call is safe to repeat);
//! * **a conflict stops**: an existing status of the SAME context with any other description stops the command, and
//!   nothing is written next to it; statuses of other contexts are none of its business;
//! * **a context that cannot be kept whole is refused**, never truncated ([`context`]);
//! * a list of statuses that may be cut short is never judged: a conflicting status could be missing from it;
//! * the status is read back, and a conflicting one that appeared meanwhile is reported.
//!
//! A retry after a promotion that died between making the release public and writing the status binds whatever
//! `SHA256SUMS` the public release holds at the moment of the retry: nothing the run kept is compared. So a release replaced
//! in that window is bound as it is, and the record then only catches a replacement made after it (tamper-evident, as above).
//!
//! The reader's side is [`check`]: the publication unit takes the assets of a release for a channel only when the status
//! agrees with the `SHA256SUMS` it fetched.
//!
//! The context and the description are the delivery tool's contract (`cidd`'s `guard::release_sums_context` and
//! `release_sums_description`); the job needs `statuses: write` to set it.
use crate::worker::pack::sha256_hex;
use crate::{Error, Result};
use cidf::{Api, NewStatus, RepoId, StatusState};

/// The prefix of the context of the status; the release's tag follows the slash.
pub const CONTEXT_PREFIX: &str = "release-sums/";

/// The longest context this tool writes. Forgejo keeps a context as unbounded text (its model has no limit), GitHub caps it
/// at 255 characters; the tool takes the stricter, and refuses a tag that would not fit rather than cut it.
pub const CONTEXT_LIMIT: usize = 255;

/// The context of the status of the release `tag`: `release-sums/<tag>`. A tag with a space, a control character or a
/// non-ASCII character, or one that would make the context longer than [`CONTEXT_LIMIT`], is refused (a truncated context
/// would be shared by two releases, which is the conflict this form exists to avoid).
pub fn context(tag: &str) -> Result<String> {
    if tag.is_empty() || !tag.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(refused(format!(
            "the tag {tag:?} cannot name a {CONTEXT_PREFIX} status (printable ASCII without spaces only)"
        )));
    }
    let context = format!("{CONTEXT_PREFIX}{tag}");
    if context.len() > CONTEXT_LIMIT {
        return Err(refused(format!(
            "the tag {tag:?} is too long for a {CONTEXT_PREFIX} status: the context would be {} characters and the limit is {CONTEXT_LIMIT}; shorten the program name",
            context.len()
        )));
    }
    Ok(context)
}

/// What the writer did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recorded {
    /// The status was not there and is now.
    Written,
    /// The commit already carried exactly this binding; nothing changed.
    Unchanged,
}

fn refused(message: impl Into<String>) -> Error {
    Error::Refused(message.into())
}

/// The description of the status for a `SHA256SUMS` with this digest (`digest` is lower-case hex).
pub fn description(digest: &str) -> String {
    format!("sha256:{digest}")
}

/// The statuses of `context` on `sha`, newest first; a list that may be incomplete is an error.
fn read(api: &dyn Api, repo: &RepoId, sha: &str, context: &str) -> Result<Vec<cidf::CommitStatus>> {
    let listing = api.statuses_listing(repo, sha)?;
    if !listing.is_complete() {
        return Err(refused(format!(
            "the statuses of commit {sha} may be cut short (truncated: {}, the forge counts {:?}, read {}): a conflicting {context} could be missing, so nothing is judged or written",
            listing.truncated,
            listing.total,
            listing.items.len()
        )));
    }
    Ok(listing
        .items
        .into_iter()
        .filter(|status| status.context == context)
        .collect())
}

/// The reader's side of the binding: the release `tag` of commit `sha` is bound to exactly these `sums` (the bytes of the
/// `SHA256SUMS` just fetched). Every status of the tag's context must carry the digest of the sums and at least one must be
/// `success`; no status at all, a conflicting one, no success, or a list that may be cut short (nothing is judged on it)
/// is an [`Error::Refused`]. A channel whose bytes are release assets, which any job of the repository could replace, takes
/// them only after this passes. It is tamper-evident, not tamper-proof (see the module doc).
pub fn check(api: &dyn Api, repo: &RepoId, sha: &str, tag: &str, sums: &[u8]) -> Result<()> {
    let context = context(tag)?;
    let wanted = description(&sha256_hex(sums));
    let held = read(api, repo, sha, &context)?;
    if held.is_empty() {
        return Err(refused(format!(
            "the commit {sha} has no {context} status: the release job did not record the SHA256SUMS of {tag}, so its assets are not bound to the run that was green"
        )));
    }
    if let Some(other) = held
        .iter()
        .find(|status| status.description.trim() != wanted)
    {
        return Err(refused(format!(
            "the commit {sha} carries a {context} status that says {:?}, not {wanted}: the SHA256SUMS of the release is not the one that was recorded",
            other.description
        )));
    }
    if !held
        .iter()
        .any(|status| status.state == StatusState::Success)
    {
        return Err(refused(format!(
            "no {context} status of the commit {sha} is success"
        )));
    }
    Ok(())
}

/// Set the status of the context of `tag` that binds `sums` (the bytes of the published `SHA256SUMS`) to the commit `sha`,
/// once.
///
/// `url` is the address of the release, kept with the status for a reader. An existing status of the same context with
/// another description stops the call with [`Error::Refused`].
pub fn record(
    api: &dyn Api,
    repo: &RepoId,
    sha: &str,
    tag: &str,
    sums: &[u8],
    url: Option<String>,
) -> Result<Recorded> {
    let context = context(tag)?;
    let wanted = description(&sha256_hex(sums));
    let judge = |held: &[cidf::CommitStatus]| -> Result<bool> {
        if let Some(other) = held
            .iter()
            .find(|status| status.description.trim() != wanted)
        {
            return Err(refused(format!(
                "the commit {sha} already carries a {context} status that says {:?}, not {wanted}: the release's SHA256SUMS is not the one that was recorded, so nothing is written and the release is not to be trusted until the owner has looked",
                other.description
            )));
        }
        Ok(held
            .iter()
            .any(|status| status.state == StatusState::Success))
    };
    if judge(&read(api, repo, sha, &context)?)? {
        return Ok(Recorded::Unchanged);
    }
    api.set_status(
        repo,
        sha,
        &NewStatus {
            state: StatusState::Success,
            context: context.clone(),
            description: wanted.clone(),
            target_url: url,
        },
    )?;
    if !judge(&read(api, repo, sha, &context)?)? {
        return Err(Error::Failed(format!(
            "the {context} status was set on {sha} and the forge does not list it"
        )));
    }
    Ok(Recorded::Written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cidf::{CommitStatus, Forge, Kind, StatusList};
    use std::sync::Mutex;

    /// A forge that answers one fixed status list and counts the writes.
    struct Listing {
        forge: Forge,
        list: Mutex<StatusList>,
        writes: Mutex<usize>,
    }

    impl Listing {
        fn new(truncated: bool, total: Option<u64>, items: Vec<CommitStatus>) -> Self {
            Listing {
                forge: Forge::new(Kind::Forgejo, "https://forge.example").unwrap(),
                list: Mutex::new(StatusList {
                    items,
                    truncated,
                    total,
                }),
                writes: Mutex::new(0),
            }
        }
    }

    impl Api for Listing {
        fn forge(&self) -> &Forge {
            &self.forge
        }
        fn statuses_listing(&self, _: &RepoId, _: &str) -> cidf::Result<StatusList> {
            Ok(self.list.lock().unwrap().clone())
        }
        fn set_status(
            &self,
            _: &RepoId,
            _: &str,
            status: &NewStatus,
        ) -> cidf::Result<CommitStatus> {
            *self.writes.lock().unwrap() += 1;
            let written = CommitStatus {
                state: status.state,
                context: status.context.clone(),
                description: status.description.clone(),
                target_url: None,
                created: "1".into(),
            };
            self.list.lock().unwrap().items.insert(0, written.clone());
            Ok(written)
        }
    }

    fn other_context() -> CommitStatus {
        CommitStatus {
            state: StatusState::Success,
            context: "ci / test (push)".into(),
            description: String::new(),
            target_url: None,
            created: "1".into(),
        }
    }

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn a_status_list_that_may_be_cut_short_is_never_judged_and_nothing_is_written() {
        let repo = RepoId::parse("o/r").unwrap();
        for (truncated, total) in [(true, None), (false, Some(7))] {
            let api = Listing::new(truncated, total, vec![other_context()]);
            let error = record(&api, &repo, SHA, "v1.0.0", b"sums", None).unwrap_err();
            assert!(error.to_string().contains("cut short"), "{error}");
            assert_eq!(*api.writes.lock().unwrap(), 0);
        }
    }

    fn bound(state: StatusState, sums: &[u8]) -> CommitStatus {
        CommitStatus {
            state,
            context: context("v1.0.0").unwrap(),
            description: description(&sha256_hex(sums)),
            target_url: None,
            created: "1".into(),
        }
    }

    #[test]
    fn a_reader_takes_a_release_only_when_every_status_of_its_context_binds_the_sums_it_fetched() {
        let repo = RepoId::parse("o/r").unwrap();
        let sums = b"the sums";
        let check = |items: Vec<CommitStatus>, sums: &[u8]| {
            let api = Listing::new(false, None, items);
            let result = super::check(&api, &repo, SHA, "v1.0.0", sums);
            assert_eq!(*api.writes.lock().unwrap(), 0, "a reader writes nothing");
            result
        };
        // Bound once, with other contexts beside it.
        check(
            vec![other_context(), bound(StatusState::Success, sums)],
            sums,
        )
        .unwrap();
        // No status of its context (another release's context is none of its business), a status for other sums, a conflict
        // beside a good one, a status that never was success.
        let mut another_tag = bound(StatusState::Success, sums);
        another_tag.context = context("v2.0.0").unwrap();
        for (items, sums, message) in [
            (
                vec![other_context()],
                &sums[..],
                "has no release-sums/v1.0.0 status",
            ),
            (
                vec![another_tag],
                &sums[..],
                "has no release-sums/v1.0.0 status",
            ),
            (
                vec![bound(StatusState::Success, b"replaced")],
                &sums[..],
                "not the one that was recorded",
            ),
            (
                vec![
                    bound(StatusState::Success, sums),
                    bound(StatusState::Success, b"replaced"),
                ],
                &sums[..],
                "not the one that was recorded",
            ),
            (
                vec![bound(StatusState::Failure, sums)],
                &sums[..],
                "is success",
            ),
            (
                vec![bound(StatusState::Pending, sums)],
                &sums[..],
                "is success",
            ),
        ] {
            let error = check(items, sums).unwrap_err();
            assert!(matches!(error, Error::Refused(_)), "{error}");
            assert!(error.to_string().contains(message), "{message}: {error}");
        }
        // A list that may be cut short is never judged, even when what was read looks bound.
        for (truncated, total) in [(true, None), (false, Some(7))] {
            let api = Listing::new(truncated, total, vec![bound(StatusState::Success, sums)]);
            let error = super::check(&api, &repo, SHA, "v1.0.0", sums).unwrap_err();
            assert!(error.to_string().contains("cut short"), "{error}");
        }
        // A tag that cannot make a context is refused before anything is read.
        assert!(super::check(&Listing::new(false, None, vec![]), &repo, SHA, "a b", sums).is_err());
    }

    #[test]
    fn the_description_is_sha256_and_the_lower_case_hex_digest_of_the_sums() {
        assert_eq!(
            description(&sha256_hex(b"abc")),
            "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn the_context_is_the_prefix_and_the_tag_and_a_tag_that_cannot_be_kept_whole_is_refused() {
        assert_eq!(context("cli-v0.1.1").unwrap(), "release-sums/cli-v0.1.1");
        let tag = format!("delivery-ui-{}", "a".repeat(40));
        assert_eq!(context(&tag).unwrap(), format!("release-sums/{tag}"));
        // The longest tag that fits, and one more.
        let fits = "t".repeat(CONTEXT_LIMIT - CONTEXT_PREFIX.len());
        assert_eq!(context(&fits).unwrap().len(), CONTEXT_LIMIT);
        let error = context(&format!("{fits}t")).unwrap_err().to_string();
        assert!(
            error.contains("too long") && error.contains("255"),
            "{error}"
        );
        for bad in ["", "a b", "a\tb", "\u{e4}", "a\nb"] {
            assert!(context(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_status_of_another_context_is_none_of_its_business() {
        let repo = RepoId::parse("o/r").unwrap();
        let other = CommitStatus {
            state: StatusState::Success,
            context: "release-sums/other-v1.0.0".into(),
            description: "sha256:0000".into(),
            target_url: None,
            created: "1".into(),
        };
        let api = Listing::new(false, None, vec![other]);
        assert_eq!(
            record(&api, &repo, SHA, "v1.0.0", b"sums", None).unwrap(),
            Recorded::Written
        );
    }
}
