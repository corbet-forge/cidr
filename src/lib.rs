//! `cidr` cuts immutable program releases from a repository and publishes
//! them to a forge's generic package registry.

pub mod decl;
pub mod deliver;
pub mod fixture;
pub mod image;
pub mod net;
pub mod publish;
pub mod release;
pub mod store;
pub mod worker;

pub use decl::{
    load, parse_with, ArtifactEntry, BinaryDecl, ImageDecl, ImageFile, LibraryDecl, ProgramDecl,
    ReleaseDecl, SecurityDecl, WorkerDecl, WorkerSource,
};

/// Errors produced by the library.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A filesystem operation failed.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON could not be parsed or serialized.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    /// A TOML document could not be parsed.
    #[error("toml error: {0}")]
    Toml(#[from] toml::de::Error),

    /// A release was refused because the inputs are not safe to ship.
    #[error("{0}")]
    Refused(String),

    /// A command or other build step failed.
    #[error("{0}")]
    Failed(String),
}

impl From<cidf::Error> for Error {
    fn from(error: cidf::Error) -> Self {
        match error {
            cidf::Error::Refused(message) => Error::Refused(message),
            other => Error::Failed(other.to_string()),
        }
    }
}

/// Convenience result type for the library.
pub type Result<T> = std::result::Result<T, Error>;

/// Check that `commit` is a full 40-character hexadecimal commit id.
pub fn validate_commit(commit: &str) -> Result<()> {
    if commit.len() == 40 && commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(Error::Refused(format!(
            "commit must be 40 hex characters, got {commit:?}"
        )))
    }
}
