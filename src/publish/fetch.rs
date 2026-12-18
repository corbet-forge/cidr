//! `cidr release source`: the read unit, the first of the three units of a release that goes to registries.
//!
//! | Unit | Holds | Never |
//! |---|---|---|
//! | fetch (this) | a read-only forge credential, the file `forge-read` (none for a public repository) | runs the repository's code |
//! | build (`release spool`) | nothing | holds a credential; it runs the repository's code |
//! | publish (`release publish`) | the registries' keys | runs the repository's code |
//!
//! It makes every gate that needs the forge, with the credential when there is one: the repository and the tag exist (a private
//! repository answers 404 to anybody who cannot read it, and that is a failure, never a skip), the tag's signature by the
//! allowed key, the commit on the branch, the CI green on a complete list of statuses, the public release and its record. Then
//! it fetches exactly the gated commit with `git` (the credential goes to that one process only, as an HTTP header, never into
//! an argument or a file) and writes it as a bundle plus a manifest ([`super::source`]) into a directory that must be empty,
//! the manifest last. Nothing in it is executed: git unpacks objects and checks them against their ids, and no hook, filter or
//! configuration of the repository runs (the environment is empty, `GIT_CONFIG_*` point nowhere).
use super::gates::{self, Signature};
use super::secret::{Credentials, FORGE_READ};
use super::source::{git, mode, write_file, SourceManifest, BUNDLE, MANIFEST, REF};
use crate::release::forge::Forge;
use crate::worker::pack::sha256_hex;
use crate::{Error, Result};
use cidf::http::Http;
use cidf::RepoId;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

fn refused(message: impl Into<String>) -> Error {
    Error::Refused(message.into())
}

/// What one run needs.
#[derive(Debug, Clone)]
pub struct Options {
    /// The forge's web address (https).
    pub forge: String,
    pub repo: RepoId,
    pub tag: String,
    /// The commit the unit was started for, when it was.
    pub commit: Option<String>,
    pub signer: String,
    pub signature: Signature,
    pub branch: String,
    pub ci_wait: Duration,
    pub ci_poll: Duration,
    pub ci_workflow: String,
    /// Where `git` fetches from (default: the forge's own address of the repository). For tests and mirrors.
    pub source_url: Option<String>,
    /// The directory to write: absent or empty.
    pub out: PathBuf,
}

/// The HTTP header that carries the read credential to `git`: basic authentication with the token as the password (what the
/// forge's git interface accepts for an access token).
pub fn auth_header(token: &str) -> String {
    format!(
        "Authorization: Basic {}",
        cidf::url::base64(format!("cidr:{token}").as_bytes())
    )
}

/// The environment of the one `git fetch` that needs the credential: the header through git's own configuration variables,
/// scoped to the fetch URL alone (`http.<url>.extraHeader`) and with redirects off (`http.followRedirects=false`), so that the
/// token goes to that address and to no other, not even to the target of a redirect on the same host over plain http.
fn header_env(token: Option<&str>, url: &str) -> Vec<(String, String)> {
    match token {
        Some(token) => vec![
            ("GIT_CONFIG_COUNT".to_owned(), "2".to_owned()),
            (
                "GIT_CONFIG_KEY_0".to_owned(),
                format!("http.{url}.extraHeader"),
            ),
            ("GIT_CONFIG_VALUE_0".to_owned(), auth_header(token)),
            (
                "GIT_CONFIG_KEY_1".to_owned(),
                "http.followRedirects".to_owned(),
            ),
            ("GIT_CONFIG_VALUE_1".to_owned(), "false".to_owned()),
        ],
        None => Vec::new(),
    }
}

/// Run the fetch unit once.
pub fn run(
    options: &Options,
    creds: Option<&Credentials>,
    http: Arc<dyn Http>,
) -> Result<SourceManifest> {
    super::require_https("--forge", &options.forge, &[])?;
    if options.out.exists() && std::fs::read_dir(&options.out)?.next().is_some() {
        return Err(refused(format!(
            "{} is not empty: a fetch starts from nothing",
            options.out.display()
        )));
    }
    let token = match creds {
        Some(creds) if creds.has(FORGE_READ) => Some(creds.read(FORGE_READ)?),
        _ => None,
    };
    let repository = format!("{}/{}", options.repo.owner, options.repo.name);
    let retry = Duration::from_secs(20);
    let forge = match &token {
        Some(token) => Forge::with_http(
            &options.forge,
            &repository,
            token.expose(),
            None,
            http,
            retry,
        )?,
        None => Forge::anonymous(&options.forge, &repository, http, retry)?,
    };
    let gate = gates::Gates {
        signer: options.signer.clone(),
        signature: options.signature,
        branch: options.branch.clone(),
        ci_wait: options.ci_wait,
        ci_poll: options.ci_poll,
        ci_workflow: options.ci_workflow.clone(),
    };
    let verified = gates::verify(
        &forge,
        &options.tag,
        options.commit.as_deref(),
        &gate,
        &|d| std::thread::sleep(d),
    )?;
    let record = &verified.record;
    let commit = verified.commit.clone();

    let parent = options
        .out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    let scratch = tempfile::Builder::new()
        .prefix("cidr-fetch-")
        .tempdir_in(parent)?;
    let work = scratch.path().join("src");
    let default_url = format!("{}/{}.git", forge.base(), repository);
    let url = options.source_url.as_deref().unwrap_or(&default_url);
    // The credential only to a forge address over https: never to a path, never in clear.
    let header = if url.starts_with("https://") {
        header_env(token.as_ref().map(|t| t.expose()), url)
    } else {
        Vec::new()
    };
    git(None, &["init", "-q", &work.display().to_string()], &[])?;
    let branch = &options.branch;
    git(
        Some(&work),
        &[
            "fetch",
            "-q",
            "--no-tags",
            url,
            &format!("+refs/heads/{branch}:refs/remotes/origin/{branch}"),
        ],
        &header,
    )?;
    git(
        Some(&work),
        &["cat-file", "-e", &format!("{commit}^{{commit}}")],
        &[],
    )
    .map_err(|_| refused(format!("the source has no commit {commit} on {branch}")))?;
    git(
        Some(&work),
        &[
            "merge-base",
            "--is-ancestor",
            &commit,
            &format!("refs/remotes/origin/{branch}"),
        ],
        &[],
    )
    .map_err(|_| refused(format!("{commit} is not on {branch}")))?;
    git(Some(&work), &["update-ref", REF, &commit], &[])?;
    let tree = git(
        Some(&work),
        &["rev-parse", &format!("{commit}^{{tree}}")],
        &[],
    )?;
    let bundled = scratch.path().join(BUNDLE);
    git(
        Some(&work),
        &[
            "bundle",
            "create",
            "-q",
            &bundled.display().to_string(),
            REF,
        ],
        &[],
    )?;
    let bytes = std::fs::read(&bundled)?;

    // The bundle, then the manifest last: a directory without a manifest is never read.
    std::fs::create_dir_all(&options.out)?;
    mode(&options.out, 0o755)?;
    write_file(&options.out, BUNDLE, &bytes)?;
    let manifest = SourceManifest {
        schema: 1,
        repository,
        program: record.program.clone(),
        version: record.version.clone(),
        tag: record.tag.clone(),
        commit,
        tree,
        bundle_sha256: sha256_hex(&bytes),
    };
    let mut text = serde_json::to_string_pretty(&manifest)?;
    text.push('\n');
    write_file(&options.out, MANIFEST, text.as_bytes())?;
    eprintln!(
        "cidr release source: {} at {} written to {}",
        manifest.tag,
        manifest.commit,
        options.out.display()
    );
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_credential_goes_to_git_as_one_header_for_one_address_with_no_redirect() {
        let url = "https://forge.example/o/r.git";
        let env = header_env(Some("tok"), url);
        let get = |name: &str| {
            env.iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
                .unwrap_or_default()
        };
        assert_eq!(get("GIT_CONFIG_COUNT"), "2");
        assert_eq!(
            get("GIT_CONFIG_KEY_0"),
            "http.https://forge.example/o/r.git.extraHeader"
        );
        assert!(get("GIT_CONFIG_VALUE_0").starts_with("Authorization: Basic "));
        assert_eq!(get("GIT_CONFIG_KEY_1"), "http.followRedirects");
        assert_eq!(get("GIT_CONFIG_VALUE_1"), "false");
        assert!(
            !auth_header("tok").contains("tok"),
            "it is encoded, not plain"
        );
        assert!(env
            .iter()
            .all(|(_, v)| !v.contains("tok") || v.starts_with("Authorization")));
        assert!(header_env(None, url).is_empty());
    }
}
