//! The forge a release job runs against: the repository, the job's credential that writes and the runner's credential
//! that reads (the job token writes releases and files but cannot read the files of a DRAFT back; the forge answers 404).
//!
//! The forge is named by the variables a runner exports (`GITHUB_SERVER_URL`, `GITHUB_REPOSITORY`); the job token by
//! `CIDR_FORGE_TOKEN`, else `CCID_FORGE_TOKEN`, `FORGEJO_TOKEN`, `GITHUB_TOKEN`. The reading credential is the file named
//! by `CIDR_FORGE_READ_TOKEN_FILE` (else `CCID_FORGE_READ_TOKEN_FILE`), else `$CREDENTIALS_DIRECTORY/forgejo-ci-read`.
//! `CIDR_RELEASE_RETRY_DELAY` (seconds) sets the pause between repeated attempts.
use crate::{Error, Result};
use cidf::draft::Draft;
use cidf::http::{Client, Http, Retry, Settings};
use cidf::{Api, Kind, RepoId, StatusState, Token};
use std::sync::Arc;
use std::time::Duration;

/// The variables that carry a forge credential; the build and seal commands never see them.
pub const CREDENTIALS: [&str; 7] = [
    "CIDR_FORGE_TOKEN",
    "CCID_FORGE_TOKEN",
    "FORGEJO_TOKEN",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "CIDR_FORGE_READ_TOKEN_FILE",
    "CCID_FORGE_READ_TOKEN_FILE",
];

/// The seconds one exchange with the forge may take: a release file is large and the uplink slow.
const EXCHANGE_TIMEOUT: u64 = 3_600;

/// The release API of one repository on one forge.
pub struct Forge {
    pub api: Box<dyn Api>,
    pub reader: Option<Box<dyn Api>>,
    pub repo: RepoId,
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
        let read_file = variable("CIDR_FORGE_READ_TOKEN_FILE")
            .or_else(|| variable("CCID_FORGE_READ_TOKEN_FILE"))
            .or_else(|| {
                variable("CREDENTIALS_DIRECTORY").map(|dir| format!("{dir}/forgejo-ci-read"))
            });
        let read_token = read_file
            .and_then(|path| std::fs::read_to_string(path).ok())
            .map(|text| text.trim().to_owned())
            .filter(|text| plain_token(text));
        let delay = variable("CIDR_RELEASE_RETRY_DELAY")
            .and_then(|value| value.parse().ok())
            .map_or(Duration::from_secs(20), Duration::from_secs);
        let http = Retry::new(
            Client::with(Settings {
                user_agent: concat!("cidr/", env!("CARGO_PKG_VERSION")).to_owned(),
                timeout: Duration::from_secs(EXCHANGE_TIMEOUT),
                limit: u64::MAX,
                ..Settings::default()
            }),
            delay,
        );
        Forge::with_http(
            &server,
            &repository,
            &token,
            read_token.as_deref(),
            Arc::new(http),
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
        if !plain_token(token) {
            return Err(Error::Refused(
                "the forge job token is not a plain token".into(),
            ));
        }
        let address = cidf::Forge::new(Kind::Forgejo, server)?;
        let api = cidf::connect(address.clone(), http.clone(), Some(Token::new(token)));
        let reader = read_token
            .filter(|token| plain_token(token))
            .map(|token| cidf::connect(address, http, Some(Token::new(token))));
        Ok(Forge {
            api,
            reader,
            repo,
            retry_delay,
        })
    }

    /// Whether a credential that can read the files of a draft is configured.
    pub fn can_read_drafts(&self) -> bool {
        self.reader.is_some()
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
