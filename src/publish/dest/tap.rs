//! The Homebrew tap and the Scoop bucket: the generated file, written with one commit.
//!
//! The generators are the pure functions of `release::channels`; this is the same rule set as `cidr release tap` (a file that
//! cidr did not generate for this repository is never replaced unless the permit says it is adopted), applied as a destination:
//! the tap is read with the forge's own read access, and the credential `tap-write` is read only to write.
use super::super::engine::{Destination, Observed, UploadError};
use super::super::secret::{Secret, TAP_WRITE};
use crate::release::channels::{generated_for, Manager};
use crate::release::forge::Forge;
use crate::worker::pack::sha256_hex;
use crate::Result;
use cidf::{FileWrite, NewFile, RepoId};

pub struct Tap<'a> {
    pub forge: &'a Forge,
    pub manager: Manager,
    pub tap: RepoId,
    pub branch: Option<String>,
    pub path: String,
    pub text: String,
    /// The repository the file is generated for, `owner/name`.
    pub repository: String,
    pub program: String,
    pub version: String,
    pub author: Option<(String, String)>,
    pub adopt: bool,
}

impl Tap<'_> {
    fn rev(&self) -> Result<Option<String>> {
        Ok(match &self.branch {
            Some(branch) => Some(branch.clone()),
            None => self
                .forge
                .api
                .repository(&self.tap)?
                .map(|view| view.default_branch)
                .filter(|name| !name.is_empty()),
        })
    }
}

impl Destination for Tap<'_> {
    fn id(&self) -> String {
        let manager = if self.manager == Manager::Homebrew {
            "homebrew"
        } else {
            "scoop"
        };
        format!("{manager}:{}", self.program)
    }
    fn registry(&self) -> &str {
        if self.manager == Manager::Homebrew {
            "homebrew"
        } else {
            "scoop"
        }
    }
    fn credential(&self) -> Option<&'static str> {
        Some(TAP_WRITE)
    }
    fn name(&self) -> String {
        self.program.clone()
    }
    fn version(&self) -> String {
        self.version.clone()
    }
    fn expected(&self) -> String {
        format!("sha256:{}", sha256_hex(self.text.as_bytes()))
    }

    fn observe(&self) -> Result<Observed> {
        let Some(rev) = self.rev()? else {
            // An empty repository holds nothing.
            return Ok(Observed::VersionAbsent);
        };
        Ok(match self.forge.api.file(&self.tap, &self.path, &rev)? {
            None => Observed::VersionAbsent,
            Some(held) if held == self.text.as_bytes() => Observed::Same,
            Some(held) if generated_for(self.manager, &held, &self.repository) || self.adopt => {
                Observed::VersionAbsent
            }
            Some(held) => Observed::Different(format!(
                "a file cidr did not generate for {} (sha256:{}); the tap's owner adopts it once",
                self.repository,
                sha256_hex(&held)
            )),
        })
    }

    fn upload(&self, secret: Option<&Secret>) -> std::result::Result<(), UploadError> {
        let secret = secret.ok_or_else(|| UploadError::Refused("no credential".into()))?;
        let api = self
            .forge
            .api_as(secret.expose())
            .map_err(|e| UploadError::Refused(e.to_string()))?;
        let written = api.write_file(
            &self.tap,
            &NewFile {
                path: self.path.clone(),
                content: self.text.clone().into_bytes(),
                message: format!("Update {} to {}", self.program, self.version),
                branch: self.branch.clone(),
                author: self.author.clone(),
            },
        );
        match written {
            Ok(FileWrite::Created | FileWrite::Updated | FileWrite::Unchanged) => Ok(()),
            Err(cidf::Error::RateLimited { reset }) => Err(UploadError::RateLimited {
                retry_after: reset.map(|at| at.saturating_sub(crate::publish::unix_now())),
            }),
            Err(cidf::Error::Forbidden(m)) => Err(UploadError::Refused(m)),
            Err(cidf::Error::Unauthorized(_)) => Err(UploadError::Refused(
                "the tap credential is not accepted".into(),
            )),
            Err(cidf::Error::Status { status, body }) if status < 500 => {
                Err(UploadError::Refused(format!("answered {status}: {body}")))
            }
            Err(other) => Err(UploadError::Unknown(other.to_string())),
        }
    }
}
