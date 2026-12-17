//! Package storage backends and release publishing.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use crate::worker::pack::sha256_hex;
use crate::{validate_commit, Error, Result};

/// Result of storing one package file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Put {
    /// The file was created (HTTP 201).
    Created,
    /// The file already existed with identical bytes (HTTP 409 + match).
    Same,
}

/// A generic package registry.
pub trait Store {
    /// Store `bytes` as `file` in `package` version `version`.
    fn put(&self, package: &str, version: &str, file: &str, bytes: &[u8]) -> Result<Put>;

    /// Read `file` from `package` version `version`, if present.
    fn get(&self, package: &str, version: &str, file: &str) -> Result<Option<Vec<u8>>>;
}

#[derive(Debug, Default)]
struct MemoryInner {
    files: BTreeMap<(String, String, String), Vec<u8>>,
    puts: Vec<(String, String, String)>,
}

/// In-memory store used by tests.
#[derive(Debug, Default)]
pub struct MemoryStore {
    inner: Mutex<MemoryInner>,
}

impl MemoryStore {
    /// Create an empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// The `(package, version, file)` of every `put` call, in call order.
    pub fn puts(&self) -> Vec<(String, String, String)> {
        self.inner.lock().expect("memory store lock").puts.clone()
    }
}

impl Store for MemoryStore {
    fn put(&self, package: &str, version: &str, file: &str, bytes: &[u8]) -> Result<Put> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| Error::Failed("memory store lock poisoned".to_owned()))?;
        let key = (package.to_owned(), version.to_owned(), file.to_owned());
        inner.puts.push(key.clone());
        if let Some(existing) = inner.files.get(&key) {
            if existing == bytes {
                return Ok(Put::Same);
            }
            return Err(Error::Refused(format!(
                "package {package} version {version} file {file} already exists with different bytes"
            )));
        }
        inner.files.insert(key, bytes.to_vec());
        Ok(Put::Created)
    }

    fn get(&self, package: &str, version: &str, file: &str) -> Result<Option<Vec<u8>>> {
        let inner = self
            .inner
            .lock()
            .map_err(|_| Error::Failed("memory store lock poisoned".to_owned()))?;
        let key = (package.to_owned(), version.to_owned(), file.to_owned());
        Ok(inner.files.get(&key).cloned())
    }
}

/// Forgejo generic package registry backend.
pub struct ForgejoStore {
    base: String,
    owner: String,
    token: String,
    agent: ureq::Agent,
}

impl ForgejoStore {
    /// Create a store for `{forge}/api/packages/{owner}/generic/...`.
    pub fn new(forge: &str, owner: &str, token: impl Into<String>) -> Result<Self> {
        let base = forge.trim_end_matches('/').to_owned();
        if base.is_empty() {
            return Err(Error::Refused("forge URL must not be empty".to_owned()));
        }
        if owner.is_empty() {
            return Err(Error::Refused("owner must not be empty".to_owned()));
        }
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(120)))
            .build();
        let agent = ureq::Agent::new_with_config(config);
        Ok(Self {
            base,
            owner: owner.to_owned(),
            token: token.into(),
            agent,
        })
    }

    fn url(&self, package: &str, version: &str, file: &str) -> String {
        format!(
            "{}/api/packages/{}/generic/{}/{}/{}",
            self.base,
            encode_component(&self.owner),
            encode_component(package),
            encode_component(version),
            encode_component(file)
        )
    }

    fn transport_error(method: &str, url: &str, err: ureq::Error) -> Error {
        Error::Failed(format!("{method} {url} failed: {err}"))
    }
}

impl Store for ForgejoStore {
    fn put(&self, package: &str, version: &str, file: &str, bytes: &[u8]) -> Result<Put> {
        let url = self.url(package, version, file);
        let response = self
            .agent
            .put(&url)
            .header("Authorization", format!("token {}", self.token))
            .header("Content-Type", "application/octet-stream")
            .send(bytes)
            .map_err(|err| Self::transport_error("PUT", &url, err))?;
        match response.status().as_u16() {
            200 | 201 => Ok(Put::Created),
            409 => match self.get(package, version, file)? {
                Some(existing) if existing == bytes => Ok(Put::Same),
                Some(_) => Err(Error::Refused(format!(
                    "package {package} version {version} file {file} already exists with different bytes"
                ))),
                None => Err(Error::Failed(format!(
                    "PUT {url} returned 409 but the stored file could not be read"
                ))),
            },
            status => {
                let mut response = response;
                let body = response.body_mut().read_to_string().unwrap_or_default();
                Err(Error::Failed(format!(
                    "PUT {url} failed with HTTP {status}: {}",
                    body.trim()
                )))
            }
        }
    }

    fn get(&self, package: &str, version: &str, file: &str) -> Result<Option<Vec<u8>>> {
        let url = self.url(package, version, file);
        let mut response = self
            .agent
            .get(&url)
            .header("Authorization", format!("token {}", self.token))
            .call()
            .map_err(|err| Self::transport_error("GET", &url, err))?;
        match response.status().as_u16() {
            200 => {
                let mut body = response.into_body();
                let bytes = body
                    .with_config()
                    .limit(u64::MAX)
                    .read_to_vec()
                    .map_err(|err| {
                        Error::Failed(format!("GET {url} failed while reading body: {err}"))
                    })?;
                Ok(Some(bytes))
            }
            404 => Ok(None),
            status => {
                let body = response.body_mut().read_to_string().unwrap_or_default();
                Err(Error::Failed(format!(
                    "GET {url} failed with HTTP {status}: {}",
                    body.trim()
                )))
            }
        }
    }
}

fn encode_component(text: &str) -> String {
    let mut encoded = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// Publish the release in `out` to `store`.
///
/// `SHA256SUMS` is verified against the files before anything is uploaded and
/// is uploaded last, after every other listed file.
pub fn publish(
    store: &dyn Store,
    out: &Path,
    program: &str,
    commit: &str,
) -> Result<Vec<(String, Put)>> {
    validate_commit(commit)?;
    if program.is_empty() {
        return Err(Error::Refused("program must not be empty".to_owned()));
    }

    let sums_path = out.join("SHA256SUMS");
    let sums_bytes = std::fs::read(&sums_path)
        .map_err(|err| Error::Failed(format!("cannot read {}: {err}", sums_path.display())))?;
    let sums_text = String::from_utf8(sums_bytes.clone())
        .map_err(|err| Error::Failed(format!("{} is not UTF-8: {err}", sums_path.display())))?;

    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut seen = Vec::new();
    for (number, line) in sums_text.lines().enumerate() {
        if line.trim().is_empty() {
            return Err(Error::Refused(format!(
                "SHA256SUMS line {} is empty",
                number + 1
            )));
        }
        let (digest, name) = line.split_once("  ").ok_or_else(|| {
            Error::Refused(format!(
                "SHA256SUMS line {} is not '<sha256>  <name>'",
                number + 1
            ))
        })?;
        if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(Error::Refused(format!(
                "SHA256SUMS line {} has an invalid digest",
                number + 1
            )));
        }
        if name.is_empty()
            || name == "."
            || name == ".."
            || name == "SHA256SUMS"
            || name.contains('/')
            || name.contains('\\')
        {
            return Err(Error::Refused(format!(
                "SHA256SUMS line {} names an unsafe file: {name:?}",
                number + 1
            )));
        }
        if files.contains_key(name) || seen.contains(&name.to_owned()) {
            return Err(Error::Refused(format!(
                "SHA256SUMS lists {name} more than once"
            )));
        }
        seen.push(name.to_owned());
        let path = out.join(name);
        let bytes = std::fs::read(&path)
            .map_err(|err| Error::Failed(format!("cannot read {}: {err}", path.display())))?;
        let actual = sha256_hex(&bytes);
        if !actual.eq_ignore_ascii_case(digest) {
            return Err(Error::Refused(format!(
                "SHA256SUMS mismatch for {name}: expected {}, got {actual}",
                digest.to_ascii_lowercase()
            )));
        }
        files.insert(name.to_owned(), bytes);
    }

    for required in ["bundle.tar.gz", "release.json"] {
        if !files.contains_key(required) {
            return Err(Error::Refused(format!(
                "SHA256SUMS does not list {required}"
            )));
        }
    }

    let mut published = Vec::new();
    for (name, bytes) in &files {
        let result = store.put(program, commit, name, bytes)?;
        println!("publish {name}: {}", put_label(result));
        published.push((name.clone(), result));
    }
    let result = store.put(program, commit, "SHA256SUMS", &sums_bytes)?;
    println!("publish SHA256SUMS: {}", put_label(result));
    published.push(("SHA256SUMS".to_owned(), result));

    Ok(published)
}

fn put_label(result: Put) -> &'static str {
    match result {
        Put::Created => "created",
        Put::Same => "same",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    fn write_release(dir: &Path, bundle: &[u8], release: &[u8]) {
        std::fs::write(dir.join("bundle.tar.gz"), bundle).unwrap();
        std::fs::write(dir.join("release.json"), release).unwrap();
        let sums = format!(
            "{}  bundle.tar.gz\n{}  release.json\n",
            sha256_hex(bundle),
            sha256_hex(release)
        );
        std::fs::write(dir.join("SHA256SUMS"), sums).unwrap();
    }

    #[test]
    fn publish_uploads_in_order_and_accepts_same_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        write_release(tmp.path(), b"bundle-bytes", b"{\"schema\":1}\n");
        let store = MemoryStore::new();

        let first = publish(&store, tmp.path(), "site", COMMIT).unwrap();
        assert_eq!(
            first,
            vec![
                ("bundle.tar.gz".to_owned(), Put::Created),
                ("release.json".to_owned(), Put::Created),
                ("SHA256SUMS".to_owned(), Put::Created),
            ]
        );
        let calls = store.puts();
        let names: Vec<&str> = calls.iter().map(|(_, _, file)| file.as_str()).collect();
        assert_eq!(names, vec!["bundle.tar.gz", "release.json", "SHA256SUMS"]);
        assert_eq!(
            store.get("site", COMMIT, "bundle.tar.gz").unwrap(),
            Some(b"bundle-bytes".to_vec())
        );

        let second = publish(&store, tmp.path(), "site", COMMIT).unwrap();
        assert_eq!(
            second,
            vec![
                ("bundle.tar.gz".to_owned(), Put::Same),
                ("release.json".to_owned(), Put::Same),
                ("SHA256SUMS".to_owned(), Put::Same),
            ]
        );
        let calls = store.puts();
        assert_eq!(calls.len(), 6);
        assert_eq!(calls[5].2, "SHA256SUMS");
    }

    #[test]
    fn publish_refuses_different_bytes_under_same_version() {
        let tmp = tempfile::tempdir().unwrap();
        write_release(tmp.path(), b"new-bundle", b"{\"schema\":1}\n");
        let store = MemoryStore::new();
        assert_eq!(
            store
                .put("site", COMMIT, "bundle.tar.gz", b"old-bundle")
                .unwrap(),
            Put::Created
        );
        let err = publish(&store, tmp.path(), "site", COMMIT).unwrap_err();
        assert!(err.to_string().contains("different bytes"), "{err}");
        assert_eq!(
            store.get("site", COMMIT, "bundle.tar.gz").unwrap(),
            Some(b"old-bundle".to_vec())
        );
        assert_eq!(store.get("site", COMMIT, "release.json").unwrap(), None);
    }

    #[test]
    fn publish_refuses_checksum_mismatch_before_any_upload() {
        let tmp = tempfile::tempdir().unwrap();
        write_release(tmp.path(), b"bundle-bytes", b"{\"schema\":1}\n");
        std::fs::write(tmp.path().join("bundle.tar.gz"), b"tampered").unwrap();
        let store = MemoryStore::new();
        let err = publish(&store, tmp.path(), "site", COMMIT).unwrap_err();
        assert!(err.to_string().contains("SHA256SUMS mismatch"), "{err}");
        assert!(store.puts().is_empty());

        write_release(tmp.path(), b"bundle-bytes", b"{\"schema\":1}\n");
        std::fs::write(tmp.path().join("SHA256SUMS"), "not a sums file\n").unwrap();
        let err = publish(&store, tmp.path(), "site", COMMIT).unwrap_err();
        assert!(err.to_string().contains("SHA256SUMS"), "{err}");
        assert!(store.puts().is_empty());
    }

    #[test]
    fn forgejo_url_encoding_keeps_token_out_of_url() {
        let store =
            ForgejoStore::new("https://forge.example.com/", "owner", "secret-token").unwrap();
        assert_eq!(
            store.url("site", COMMIT, "bundle.tar.gz"),
            format!(
                "https://forge.example.com/api/packages/owner/generic/site/{COMMIT}/bundle.tar.gz"
            )
        );
        assert!(!store
            .url("site", COMMIT, "bundle.tar.gz")
            .contains("secret-token"));
        assert_eq!(encode_component("a b/c"), "a%20b%2Fc");
    }
}
