//! A credential read from a file of the unit's credentials directory, never from the environment or an argument.
use crate::{Error, Result};
use std::path::{Path, PathBuf};

/// A secret value. It has no `Debug` text of its own and is never written to a log, a journal, an error or a URL.
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Secret {
        Secret(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(<hidden>)")
    }
}

/// The unit's credentials directory (`$CREDENTIALS_DIRECTORY`): one file per credential, read when the channel that owns
/// it is published and not before.
#[derive(Debug, Clone)]
pub struct Credentials {
    dir: PathBuf,
}

/// The names of the credential files, one per channel (the unit's `LoadCredential=` names).
pub const FORGE_WRITE: &str = "forge-write";
/// The fetch unit's read-only forge credential (none for a public repository).
pub const FORGE_READ: &str = "forge-read";
pub const CRATES_IO: &str = "crates-io";
pub const NPM: &str = "npm";
pub const PYPI: &str = "pypi";
pub const JSR: &str = "jsr";
pub const AUR_PUSH: &str = "aur-push";
pub const TAP_WRITE: &str = "tap-write";
pub const DEB_WRITE: &str = "deb-write";

impl Credentials {
    /// The directory named by `$CREDENTIALS_DIRECTORY`. The directory is the only way in: there is no environment variable
    /// or argument that carries a credential.
    pub fn from_env() -> Result<Credentials> {
        let dir = std::env::var_os("CREDENTIALS_DIRECTORY")
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                Error::Refused(
                    "CREDENTIALS_DIRECTORY is not set: the credentials are files of the unit's credentials directory".into(),
                )
            })?;
        Ok(Credentials { dir: dir.into() })
    }

    pub fn in_dir(dir: &Path) -> Credentials {
        Credentials {
            dir: dir.to_owned(),
        }
    }

    /// The path of one credential file (for a tool that wants a file, such as ssh).
    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// Whether the unit holds that credential.
    pub fn has(&self, name: &str) -> bool {
        self.path(name).is_file()
    }

    /// The value of one credential: the file's text without its trailing newline; refused when empty or when it holds a
    /// line break inside (a token is one line).
    pub fn read(&self, name: &str) -> Result<Secret> {
        let path = self.path(name);
        let text = std::fs::read_to_string(&path).map_err(|error| {
            Error::Failed(format!(
                "cannot read the credential {name} ({}): {error}",
                path.display()
            ))
        })?;
        let value = text.trim_end_matches(['\n', '\r']);
        if value.is_empty() || value.contains(['\n', '\r']) {
            return Err(Error::Refused(format!(
                "the credential {name} is empty or is not one line"
            )));
        }
        Ok(Secret::new(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_credential_is_one_line_from_a_file_and_never_prints() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("npm"), "s3cr3t\n").unwrap();
        std::fs::write(dir.path().join("empty"), "\n").unwrap();
        std::fs::write(dir.path().join("two"), "a\nb\n").unwrap();
        let creds = Credentials::in_dir(dir.path());
        let secret = creds.read("npm").unwrap();
        assert_eq!(secret.expose(), "s3cr3t");
        assert!(!format!("{secret:?}").contains("s3cr3t"));
        assert!(creds.has("npm") && !creds.has("pypi"));
        for bad in ["empty", "two", "missing"] {
            assert!(creds.read(bad).is_err(), "{bad}");
        }
    }
}
