//! The forge a release job runs against: the repository, the job's credential that writes and the runner's credential
//! that reads (the job token writes releases and files but cannot read the files of a DRAFT back; the forge answers 404).
//!
//! The forge is named by the variables a runner exports (`GITHUB_SERVER_URL`, `GITHUB_REPOSITORY`); the job token by
//! `CIDR_FORGE_TOKEN`, else `CCID_FORGE_TOKEN`, `FORGEJO_TOKEN`, `GITHUB_TOKEN`. The reading credential is the file named
//! by `CIDR_FORGE_READ_TOKEN_FILE` (else `CCID_FORGE_READ_TOKEN_FILE`), else the read credential file in `$CREDENTIALS_DIRECTORY`.
//! `CIDR_RELEASE_RETRY_DELAY` (seconds) sets the pause between repeated attempts.
use crate::{Error, Result};
use cidf::draft::Draft;
use cidf::http::{Http, Method, Request};
use cidf::{Api, Kind, RepoId, StatusState, Token};
use std::sync::Arc;
use std::time::Duration;

/// The words that make a variable name a secret's: the same words the allowlist of a command's environment drops.
pub const SECRET_WORDS: [&str; 6] = [
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "CREDENTIAL",
    "PRIVATE_KEY",
    "API_KEY",
];

/// Whether a variable's name says it holds (or names the file of) a secret.
pub fn secret_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    SECRET_WORDS.iter().any(|word| upper.contains(word))
}

/// The variables that carry a credential for the forge or the runner, by name: they are secret names too, and are listed
/// so that the refusal names them in the documentation and the tests.
pub const TOKEN_VARS: [&str; 8] = [
    "CIDR_FORGE_TOKEN",
    "CCID_FORGE_TOKEN",
    "FORGEJO_TOKEN",
    "GITEA_TOKEN",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "ACTIONS_RUNTIME_TOKEN",
    "ACTIONS_ID_TOKEN_REQUEST_TOKEN",
];

/// Refuse to go on while a secret is in this process's environment: any non-empty variable whose name contains `TOKEN`,
/// `SECRET`, `PASSWORD`, `CREDENTIAL`, `PRIVATE_KEY` or `API_KEY` (a forge or runner token, the file of the reading
/// credential, a registry token, `CREDENTIALS_DIRECTORY`). A child of the same user can read its parent's initial
/// environment (`/proc/<pid>/environ`), so removing names from the child's environment is not isolation: the process
/// that runs repository code must never have held a secret. The runner's step sets the variable empty or leaves it out.
pub fn require_tokenless() -> Result<()> {
    let mut found: Vec<String> = std::env::vars_os()
        .filter_map(|(name, value)| {
            let name = name.into_string().ok()?;
            (!value.is_empty() && secret_name(&name)).then_some(name)
        })
        .collect();
    found.sort();
    if let Some(name) = found.first() {
        return Err(Error::Refused(format!(
            "{name} is set: this step runs the repository's own code and must run without any forge token or other secret (every variable whose name contains {} is refused; give them to the upload, stage and promote steps only)",
            SECRET_WORDS.join(", ")
        )));
    }
    Ok(())
}

/// The release API of one repository on one forge.
pub struct Forge {
    address: cidf::Forge,
    http: Arc<dyn Http>,
    pub api: Box<dyn Api>,
    pub reader: Option<Box<dyn Api>>,
    /// The `Authorization` value of the reading credential, for released files read by their address.
    reader_authorization: Option<String>,
    pub repo: RepoId,
    /// The `Authorization` value of the job token, for what the release API does not offer.
    authorization: Option<String>,
    /// The pause before a repeated upload grows with each attempt.
    pub retry_delay: Duration,
}

fn plain_token(token: &str) -> bool {
    !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic())
}

fn variable(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

impl Forge {
    /// The forge the job runs against, from the environment.
    pub fn from_env() -> Result<Forge> {
        let server = variable("GITHUB_SERVER_URL").ok_or_else(|| {
            Error::Refused("GITHUB_SERVER_URL (the forge's address) is required".into())
        })?;
        let repository = variable("GITHUB_REPOSITORY")
            .ok_or_else(|| Error::Refused("GITHUB_REPOSITORY (owner/name) is required".into()))?;
        let token = [
            "CIDR_FORGE_TOKEN",
            "CCID_FORGE_TOKEN",
            "FORGEJO_TOKEN",
            "GITHUB_TOKEN",
        ]
        .into_iter()
        .find_map(variable)
        .ok_or_else(|| {
            Error::Refused("the forge job token (CIDR_FORGE_TOKEN) is required".into())
        })?;
        let explicit = ["CIDR_FORGE_READ_TOKEN_FILE", "CCID_FORGE_READ_TOKEN_FILE"]
            .into_iter()
            .find(|var| variable(var).is_some());
        let read_token = if let Some(var) = explicit {
            cidk::leaf::read_env_named_path(var, cidk::leaf::Mode::Trim)
                .ok()
                .map(|secret| secret.expose().to_owned())
        } else {
            variable("CREDENTIALS_DIRECTORY").and_then(|dir| {
                cidk::leaf::Directory::in_dir(dir)
                    .read(cidk::leaf::names::FORGEJO_CI_READ, cidk::leaf::Mode::Trim)
                    .ok()
                    .map(|secret| secret.expose().to_owned())
            })
        }
        .filter(|text| plain_token(text));
        let delay = variable("CIDR_RELEASE_RETRY_DELAY")
            .and_then(|value| value.parse().ok())
            .map_or(Duration::from_secs(20), Duration::from_secs);
        let http = crate::net::of_forge(&server, delay);
        Forge::with_http(
            &server,
            &repository,
            &token,
            read_token.as_deref(),
            http,
            delay,
        )
    }

    /// The forge over any transport (the tests' fake forge, a client of the caller's own).
    pub fn with_http(
        server: &str,
        repository: &str,
        token: &str,
        read_token: Option<&str>,
        http: Arc<dyn Http>,
        retry_delay: Duration,
    ) -> Result<Forge> {
        if !plain_token(token) {
            return Err(Error::Refused(
                "the forge job token is not a plain token".into(),
            ));
        }
        Forge::connect(
            server,
            repository,
            Some(token),
            read_token,
            http,
            retry_delay,
        )
    }

    /// The forge as anybody reads it, with no credential at all: the build unit's view (it runs the repository's own code, so
    /// it must never have held a secret).
    pub fn anonymous(
        server: &str,
        repository: &str,
        http: Arc<dyn Http>,
        retry_delay: Duration,
    ) -> Result<Forge> {
        Forge::connect(server, repository, None, None, http, retry_delay)
    }

    fn connect(
        server: &str,
        repository: &str,
        token: Option<&str>,
        read_token: Option<&str>,
        http: Arc<dyn Http>,
        retry_delay: Duration,
    ) -> Result<Forge> {
        let server = server.trim_end_matches('/');
        // The loopback form exists for the offline fixtures only.
        if !(server.starts_with("https://") || server.starts_with("http://127.0.0.1:")) {
            return Err(Error::Refused(
                "the forge address must be an https:// URL".into(),
            ));
        }
        let repo = RepoId::parse(repository).map_err(|_| {
            Error::Refused(format!("{repository:?} is not a repository (owner/name)"))
        })?;
        let address = cidf::Forge::new(Kind::Forgejo, server)?;
        let api = cidf::connect(address.clone(), http.clone(), token.map(Token::new));
        let read_token = read_token.filter(|token| plain_token(token));
        let reader = read_token
            .map(|token| cidf::connect(address.clone(), http.clone(), Some(Token::new(token))));
        Ok(Forge {
            address,
            http,
            api,
            reader,
            reader_authorization: read_token.map(|token| format!("Bearer {token}")),
            repo,
            authorization: token.map(|token| format!("Bearer {token}")),
            retry_delay,
        })
    }

    /// Every entry of a list of this repository (`tags?...`, `commits?...`), page after page.
    pub fn pages(&self, list: &str) -> Result<Vec<serde_json::Value>> {
        /// A list longer than this many pages is refused rather than cut.
        const PAGES: usize = 1_000;
        let mut entries = Vec::new();
        for page in 1..=PAGES {
            let url = format!(
                "{}/api/v1/repos/{}/{}/{list}&page={page}",
                self.base(),
                self.repo.owner,
                self.repo.name
            );
            let headers = self
                .authorization
                .iter()
                .map(|value| ("Authorization".to_owned(), value.clone()))
                .collect();
            let answer = self
                .http
                .send(&Request {
                    method: Method::Get,
                    url,
                    headers,
                    body: None,
                })
                .map_err(|error| Error::Failed(format!("cannot read {list}: {error}")))?;
            // No commit at all matches a query with `path`: the forge answers 404 with this message, not an empty list.
            if answer.status == 404
                && serde_json::from_slice::<serde_json::Value>(&answer.body)
                    .is_ok_and(|body| body["message"] == "FileCommitsCount")
            {
                return Ok(entries);
            }
            if answer.status != 200 {
                return Err(Error::Failed(format!(
                    "cannot read {list}: the forge answered {}",
                    answer.status
                )));
            }
            let found: Vec<serde_json::Value> = serde_json::from_slice(&answer.body)
                .map_err(|error| Error::Failed(format!("cannot read {list}: {error}")))?;
            if found.is_empty() {
                return Ok(entries);
            }
            entries.extend(found);
        }
        Err(Error::Failed(format!("{list} has more than {PAGES} pages")))
    }

    /// The web address of the forge, without a trailing slash.
    pub fn base(&self) -> &str {
        &self.address.base
    }

    /// The same forge as another credential: the one that writes a package-manager repository
    /// (`CIDR_TAP_TOKEN`, else the job token of this forge).
    pub fn api_as(&self, token: &str) -> Result<Box<dyn Api>> {
        if !plain_token(token) {
            return Err(Error::Refused("the tap token is not a plain token".into()));
        }
        Ok(cidf::connect(
            self.address.clone(),
            self.http.clone(),
            Some(Token::new(token)),
        ))
    }

    /// Whether a credential that can read the files of a draft is configured.
    pub fn can_read_drafts(&self) -> bool {
        self.reader.is_some()
    }

    /// The login released files of this forge are read with; `None` without a reading credential. A runner may reach the
    /// forge at an address of its own network while a release table names the public one, so the address the forge itself
    /// gives for this repository counts as its own too.
    pub fn file_login(&self) -> Result<Option<crate::image::Login>> {
        self.reader_authorization
            .clone()
            .map(|authorization| self.login_with(authorization))
            .transpose()
    }

    /// The login `authorization` for the released files of this forge, at every address that is the forge's own.
    pub fn login_with(&self, authorization: String) -> Result<crate::image::Login> {
        let mut origins = vec![self.base().to_owned()];
        if let Some(repository) = self.api.repository(&self.repo)? {
            // The login never goes over a plain connection because an answer said so.
            if repository.web_url.starts_with("https://") || self.base().starts_with("http://") {
                origins.push(repository.web_url);
            }
        }
        Ok(crate::image::Login {
            origins,
            authorization,
        })
    }

    /// The transport every request to this forge goes through.
    pub fn transport(&self) -> Arc<dyn Http> {
        self.http.clone()
    }

    fn tuned<'a>(&'a self, mut draft: Draft<'a>) -> Draft<'a> {
        draft.retry_delay = self.retry_delay;
        match &self.reader {
            Some(reader) => draft.read_with(&**reader),
            None => draft,
        }
    }

    /// The release `<prefix><sha>`, if there is one.
    pub fn draft(&self, prefix: &str, sha: &str) -> Result<Option<Draft<'_>>> {
        Ok(Draft::find(&*self.api, &self.repo, prefix, sha)?.map(|draft| self.tuned(draft)))
    }

    /// The draft of `sha`, created when missing.
    pub fn ensure_draft(
        &self,
        prefix: &str,
        sha: &str,
        title: &str,
        notes: &str,
    ) -> Result<Draft<'_>> {
        let draft = Draft::ensure(&*self.api, &self.repo, prefix, sha, title, notes)?;
        Ok(self.tuned(draft))
    }

    /// The commit a branch points at.
    pub fn branch_head(&self, branch: &str) -> Result<String> {
        self.api.branch_head(&self.repo, branch)?.ok_or_else(|| {
            Error::Refused(format!("the forge reports no commit for branch {branch}"))
        })
    }

    /// The release (draft or public) that carries `tag`.
    pub fn release(&self, tag: &str) -> Result<Option<cidf::ReleaseInfo>> {
        Ok(self.api.release_by_tag(&self.repo, tag)?)
    }

    /// The commit a tag names, if the tag exists.
    pub fn tag_commit(&self, tag: &str) -> Result<Option<String>> {
        Ok(cidf::draft::tag_commit(&*self.api, &self.repo, tag)?)
    }

    /// The state of the commit status `context` of `sha`; `None` when the commit has no such status.
    pub fn context_status(&self, sha: &str, context: &str) -> Result<Option<StatusState>> {
        Ok(cidf::draft::context_status(
            &*self.api, &self.repo, sha, context,
        )?)
    }

    /// The bytes of a file of a public or draft release, read with the reading credential first.
    pub fn download(&self, file: &cidf::ReleaseFile) -> Result<Vec<u8>> {
        for api in self.reader.iter().chain([&self.api]) {
            if let Ok(Some(bytes)) = api.download_release_file(&self.repo, file) {
                return Ok(bytes);
            }
        }
        Err(Error::Failed(format!(
            "cannot read the release file {} (the job token cannot read the files of a draft; the runner's read credential can)",
            file.name
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_with_a_secret_word_in_any_case_is_a_secret_name() {
        for name in [
            "CIDR_FORGE_TOKEN",
            "CIDR_FORGE_READ_TOKEN_FILE",
            "CARGO_REGISTRY_TOKEN",
            "CREDENTIALS_DIRECTORY",
            "AWS_SECRET_ACCESS_KEY",
            "db_password",
            "SIGNING_PRIVATE_KEY",
            "STRIPE_API_KEY",
        ] {
            assert!(secret_name(name), "{name}");
        }
        for name in [
            "PATH",
            "HOME",
            "CARGO_HOME",
            "SOURCE_DATE_EPOCH",
            "GITHUB_SERVER_URL",
            "KEYBOARD",
        ] {
            assert!(!secret_name(name), "{name}");
        }
        // The eight names the runner uses are secret names too.
        assert!(TOKEN_VARS.iter().all(|name| secret_name(name)));
    }
}
