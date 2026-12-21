//! A credential read from a file of the unit's credentials directory, never from the environment or an argument.
//!
//! The reading itself is `cidk::leaf` (`Mode::OneLine`: a token is one line); this module keeps
//! cidr's names and its error kinds at the boundary.
use crate::{Error, Result};
use cidk::leaf::{Directory, Mode, ReadError};
use std::io;
use std::path::{Path, PathBuf};

pub use cidk::leaf::Secret;

/// The names of the credential files, one per channel (the unit's `LoadCredential=` names).
pub const FORGE_WRITE: &str = cidk::leaf::names::FORGE_WRITE;
/// The fetch unit's read-only forge credential (none for a public repository).
pub const FORGE_READ: &str = cidk::leaf::names::FORGE_READ;
pub const CRATES_IO: &str = cidk::leaf::names::CRATES_IO;
pub const NPM: &str = cidk::leaf::names::NPM;
pub const PYPI: &str = cidk::leaf::names::PYPI;
pub const JSR: &str = cidk::leaf::names::JSR;
pub const AUR_PUSH: &str = cidk::leaf::names::AUR_PUSH;
pub const TAP_WRITE: &str = cidk::leaf::names::TAP_WRITE;
pub const DEB_WRITE: &str = cidk::leaf::names::DEB_WRITE;

/// The unit's credentials directory (`$CREDENTIALS_DIRECTORY`): one file per credential, read when the channel that owns
/// it is published and not before.
#[derive(Debug, Clone)]
pub struct Credentials(Directory);

fn refused_read(name: &str, path: &Path, error: &ReadError) -> Error {
    match error {
        ReadError::Empty { .. } => Error::Refused(format!(
            "the credential {name} is empty or is not one line"
        )),
        ReadError::Unreadable { reason, .. } if reason == "empty or is not one line" => {
            Error::Refused(format!(
                "the credential {name} is empty or is not one line"
            ))
        }
        ReadError::Absent { .. } => Error::Failed(format!(
            "cannot read the credential {name} ({}): {}",
            path.display(),
            io::Error::from(io::ErrorKind::NotFound)
        )),
        ReadError::Unreadable { reason, .. } => Error::Failed(format!(
            "cannot read the credential {name} ({}): {reason}",
            path.display()
        )),
        ReadError::EnvUnset { var } => Error::Failed(format!(
            "cannot read the credential {name} ({}): the environment variable {var} is not set or is empty",
            path.display()
        )),
        ReadError::EnvNotUtf8 { var } => Error::Failed(format!(
            "cannot read the credential {name} ({}): the environment variable {var} is not UTF-8",
            path.display()
        )),
    }
}

impl Credentials {
    /// The directory named by `$CREDENTIALS_DIRECTORY`. The directory is the only way in: there is no environment variable
    /// or argument that carries a credential.
    pub fn from_env() -> Result<Credentials> {
        Directory::from_env().map(Credentials).map_err(|_| {
            Error::Refused(
                "CREDENTIALS_DIRECTORY is not set: the credentials are files of the unit's credentials directory"
                    .into(),
            )
        })
    }

    pub fn in_dir(dir: &Path) -> Credentials {
        Credentials(Directory::in_dir(dir))
    }

    /// The path of one credential file (for a tool that wants a file, such as ssh).
    pub fn path(&self, name: &str) -> PathBuf {
        self.0.path(name)
    }

    /// Whether the unit holds that credential.
    pub fn has(&self, name: &str) -> bool {
        self.0.has(name)
    }

    /// The value of one credential: the file's text without its trailing newline; refused when empty or when it holds a
    /// line break inside (a token is one line).
    pub fn read(&self, name: &str) -> Result<Secret> {
        let path = self.0.path(name);
        self.0
            .read(name, Mode::OneLine)
            .map_err(|e| refused_read(name, &path, &e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV: Mutex<()> = Mutex::new(());

    #[test]
    fn a_credential_is_one_line_from_a_file_and_never_prints() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("npm"), "s3cr3t\n").unwrap();
        std::fs::write(dir.path().join("empty"), "\n").unwrap();
        std::fs::write(dir.path().join("two"), "a\nb\n").unwrap();
        std::fs::write(dir.path().join("spaced"), " tok-token \n").unwrap();
        let creds = Credentials::in_dir(dir.path());
        let secret = creds.read("npm").unwrap();
        assert_eq!(secret.expose(), "s3cr3t");
        assert!(!format!("{secret:?}").contains("s3cr3t"));
        assert!(creds.has("npm") && !creds.has("pypi"));
        assert_eq!(creds.read("spaced").unwrap().expose(), " tok-token ");
        for bad in ["empty", "two", "missing"] {
            assert!(creds.read(bad).is_err(), "{bad}");
        }

        let _guard = ENV.lock().unwrap();
        let saved = std::env::var_os("CREDENTIALS_DIRECTORY");
        std::env::remove_var("CREDENTIALS_DIRECTORY");
        let missing = Credentials::from_env().unwrap_err();
        assert_eq!(
            missing.to_string(),
            "CREDENTIALS_DIRECTORY is not set: the credentials are files of the unit's credentials directory"
        );
        match saved {
            Some(value) => std::env::set_var("CREDENTIALS_DIRECTORY", value),
            None => std::env::remove_var("CREDENTIALS_DIRECTORY"),
        }
    }
}
