//! A Worker bundle as a forge release of its own repository.
//!
//! The job that built the bundle holds no credential but the forge's job token, and that token cannot write generic
//! packages. It can create a release and attach files to it in its own repository, so that is where the bundle goes: one
//! release per program and commit, tagged `delivery-<program>-<commit>`, published as a PRERELEASE so the releases page and
//! the forge's "latest" stay clean, holding exactly `bundle.tar.gz`, `release.json` and `SHA256SUMS` (the bytes `cidr worker
//! build` wrote, `SHA256SUMS` listing the first two).
//!
//! * One start publishes; a second start with the same bytes finds the release and changes nothing; other bytes under an
//!   existing tag are refused (a published asset is never replaced).
//! * An interrupted start leaves a draft; the next start finishes it.
//! * The files are read back from the published release and compared before the run says it is done.
//! * Then the commit gets the status `release-sums` (the digest of `SHA256SUMS`), once; a conflicting one stops the run. The
//!   delivery tool refuses a release read from the forge without it ([`crate::release::binding`]).
//! * Such releases are not versioned releases. They are kept by the pruning rule of `RELEASE-RECIPE.md`, section 9.

use std::path::Path;

use cidf::draft::Draft;
use cidf::{Api, RepoId};

use crate::release::binding;
use crate::release::forge::Forge;
use crate::store::read_release;
use crate::{validate_commit, Error, Result};

/// The three files a delivery release holds, in the order they are uploaded (`SHA256SUMS` last).
pub const FILES: [&str; 3] = ["bundle.tar.gz", "release.json", "SHA256SUMS"];

/// What a start found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivered {
    /// The release was made (or finished) now.
    Created,
    /// The release was there with the same bytes.
    Same,
}

fn refused(message: impl Into<String>) -> Error {
    Error::Refused(message.into())
}

/// The program name a delivery tag can carry: `[a-z0-9-]+`, not starting or ending with a hyphen.
fn plain_program(program: &str) -> bool {
    !program.is_empty()
        && !program.starts_with('-')
        && !program.ends_with('-')
        && program
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The tag of the delivery of `program` at `commit`.
pub fn delivery_tag(program: &str, commit: &str) -> Result<String> {
    validate_commit(commit)?;
    if !plain_program(program) {
        return Err(refused(format!(
            "program {program:?} cannot name a delivery release (lowercase letters, digits and hyphens)"
        )));
    }
    Ok(format!("delivery-{program}-{commit}"))
}

fn same_files(release: &cidf::ReleaseInfo) -> Result<()> {
    let mut names: Vec<&str> = release.files.iter().map(|f| f.name.as_str()).collect();
    names.sort_unstable();
    let mut want = FILES.to_vec();
    want.sort_unstable();
    if names == want {
        Ok(())
    } else {
        Err(refused(format!(
            "the release {} holds {names:?}, not exactly {want:?}",
            release.tag
        )))
    }
}

/// The release read back against the bytes of `out`.
fn matches(
    api: &dyn Api,
    repo: &RepoId,
    release: &cidf::ReleaseInfo,
    bytes: &[(&str, &[u8])],
) -> Result<()> {
    same_files(release)?;
    for (name, want) in bytes {
        let held = release
            .file(name)
            .ok_or_else(|| refused(format!("the release {} has no {name}", release.tag)))?;
        if held.size != want.len() as u64 {
            return Err(refused(format!(
                "the release {} holds another {name} ({} bytes, not {})",
                release.tag,
                held.size,
                want.len()
            )));
        }
        let theirs = api
            .download_release_file(repo, held)
            .map_err(|error| Error::Failed(format!("reading {name} back: {error}")))?
            .ok_or_else(|| Error::Failed(format!("the forge serves no {name}")))?;
        if theirs != *want {
            return Err(refused(format!(
                "the release {} holds other bytes than this build for {name}",
                release.tag
            )));
        }
    }
    Ok(())
}

/// The status `release-sums` of `commit`: the digest of the `SHA256SUMS` that was published, written once. The delivery tool
/// requires it for a release it reads from the forge; a conflicting status already on the commit stops the command.
fn bind(forge: &Forge, tag: &str, commit: &str, sums: &[u8]) -> Result<()> {
    let url = format!(
        "{}/{}/{}/releases/tag/{tag}",
        forge.base(),
        forge.repo.owner,
        forge.repo.name
    );
    let outcome = binding::record(&*forge.api, &forge.repo, commit, tag, sums, Some(url))?;
    println!("deliver {}: {outcome:?}", binding::context(tag)?);
    Ok(())
}

/// Publish the bundle built into `out` as the delivery release of `program` at `commit` in `forge`'s repository.
pub fn publish(forge: &Forge, out: &Path, program: &str, commit: &str) -> Result<Delivered> {
    let tag = delivery_tag(program, commit)?;
    // The status that binds this release is named by its tag: refuse a tag that cannot name one before anything is made.
    binding::context(&tag)?;
    let (files, sums) = read_release(out)?;
    let listed: Vec<&str> = files.keys().map(String::as_str).collect();
    if listed != ["bundle.tar.gz", "release.json"] {
        return Err(refused(format!(
            "SHA256SUMS of a delivery lists bundle.tar.gz and release.json and nothing else, not {listed:?}"
        )));
    }
    // The release names what it is: cidd reads these two before it trusts the bundle.
    let record: serde_json::Value = serde_json::from_slice(&files["release.json"])
        .map_err(|error| refused(format!("release.json is not JSON: {error}")))?;
    if record["commit"] != commit || record["program"] != program {
        return Err(refused(format!(
            "release.json names the program {} at {}, not {program} at {commit}",
            record["program"], record["commit"]
        )));
    }
    let bytes: [(&str, &[u8]); 3] = [
        ("bundle.tar.gz", &files["bundle.tar.gz"]),
        ("release.json", &files["release.json"]),
        ("SHA256SUMS", &sums),
    ];

    let api: &dyn Api = &*forge.api;
    let repo = &forge.repo;
    if let Some(held) = api.release_by_tag(repo, &tag)? {
        if !held.draft {
            if !held.target.is_empty() && held.target != commit {
                return Err(refused(format!(
                    "the release {tag} targets {}",
                    held.target
                )));
            }
            matches(api, repo, &held, &bytes)?;
            // An earlier start may have stopped between the publication and the status: finish it, never write it twice.
            bind(forge, &tag, commit, &sums)?;
            println!("deliver {tag}: same");
            return Ok(Delivered::Same);
        }
    }
    let title = format!("delivery {program} {}", &commit[..12]);
    let notes = format!(
        "The bundle of {program} built from {commit}, for the delivery. Not a versioned release: such releases are pruned by the declared rule."
    );
    let prefix = format!("delivery-{program}-");
    let mut draft: Draft<'_> = forge.ensure_draft(&prefix, commit, &title, &notes)?;
    for name in FILES {
        // A draft is ours to rewrite and the bytes are in hand: what an interrupted start left is replaced, not compared (the
        // job token may not read the files of a draft).
        draft.delete_file(name)?;
        let outcome = draft.put(&out.join(name))?;
        println!("deliver {name}: {outcome:?}");
    }
    draft.reload()?;
    same_files(draft.release())?;
    let published = draft.publish_prerelease(&tag, &title, &notes)?;
    if published.draft || !published.prerelease {
        return Err(Error::Failed(format!(
            "the forge did not publish {tag} as a prerelease"
        )));
    }
    let after = api.release_by_tag(repo, &tag)?.ok_or_else(|| {
        Error::Failed(format!(
            "the release {tag} is not there after it was published"
        ))
    })?;
    matches(api, repo, &after, &bytes)?;
    bind(forge, &tag, commit, &sums)?;
    println!("deliver {tag}: created");
    Ok(Delivered::Created)
}
