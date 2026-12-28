//! The part of the registry interface (OCI distribution) that an image needs: read a manifest and a blob, look for them,
//! upload them.
//!
//! Called by [`super::build`] for the base (no login) and by [`crate::publish::dest::image`] for the forge's registry
//! (with the forge's token). It does not delete, list or mount anything.

use super::assemble::BaseImage;
use super::{digest_of, is_digest, Base};
use crate::{Error, Result};
use cidf::http::{Http, Method, Request, Response};
use serde_json::Value;
use std::sync::{Arc, Mutex};

const MANIFEST_TYPES: &str = "application/vnd.oci.image.manifest.v1+json, \
    application/vnd.oci.image.index.v1+json, \
    application/vnd.docker.distribution.manifest.v2+json, \
    application/vnd.docker.distribution.manifest.list.v2+json";

/// The types an image's own manifest and its configuration have, in the words of OCI and of Docker.
const IMAGE_MANIFESTS: [&str; 2] = [
    "application/vnd.oci.image.manifest.v1+json",
    "application/vnd.docker.distribution.manifest.v2+json",
];
const IMAGE_CONFIGS: [&str; 2] = [
    "application/vnd.oci.image.config.v1+json",
    "application/vnd.docker.container.image.v1+json",
];

/// One repository of one registry.
pub struct Registry {
    http: Arc<dyn Http>,
    origin: String,
    repository: String,
    /// The user and token; none for a base, which is read as anybody reads it.
    login: Option<(String, String)>,
    bearer: Mutex<Option<String>>,
}

fn failed(message: impl Into<String>) -> Error {
    Error::Failed(message.into())
}

fn refused(message: impl Into<String>) -> Error {
    Error::Refused(message.into())
}

/// The value of `name="..."` in a `WWW-Authenticate` header.
fn challenge_value(header: &str, name: &str) -> Option<String> {
    let start = header.find(&format!("{name}=\""))? + name.len() + 2;
    let length = header[start..].find('"')?;
    Some(header[start..start + length].to_owned())
}

impl Registry {
    /// A registry read without a login.
    pub fn pull(http: Arc<dyn Http>, base: &Base) -> Registry {
        Registry {
            http,
            origin: base.origin.clone(),
            repository: base.repository.clone(),
            login: None,
            bearer: Mutex::new(None),
        }
    }

    /// The forge's own registry, `repository` = `<owner>/<image>`, with the forge's token.
    pub fn push(
        http: Arc<dyn Http>,
        forge: &str,
        repository: &str,
        user: &str,
        token: &str,
    ) -> Result<Registry> {
        let origin = cidf::url::origin(forge)
            .ok_or_else(|| refused(format!("{forge:?} is not an address")))?;
        Ok(Registry {
            http,
            origin,
            repository: repository.to_owned(),
            login: Some((user.to_owned(), token.to_owned())),
            bearer: Mutex::new(None),
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}/v2/{}/{path}", self.origin, self.repository)
    }

    fn basic(&self) -> Option<String> {
        self.login.as_ref().map(|(user, token)| {
            format!(
                "Basic {}",
                cidf::url::base64(format!("{user}:{token}").as_bytes())
            )
        })
    }

    /// One exchange. The forge's login goes along from the first request, and to the registry's own address alone: the
    /// address a registry names for a token (its `realm`) is the one it calls itself, which need not be the one the
    /// publishing host reaches it by. A base is read without a login, by the token its registry hands to anybody.
    pub fn send(&self, request: Request) -> cidf::Result<Response> {
        let request = request.header("User-Agent", crate::publish::dest::USER_AGENT);
        if let Some(basic) = self.basic() {
            return self.http.send(&request.header("Authorization", basic));
        }
        let held = self.bearer.lock().map(|b| b.clone()).unwrap_or(None);
        let first = self.http.send(&match held {
            Some(bearer) => request.clone().header("Authorization", bearer),
            None => request.clone(),
        })?;
        if first.status != 401 {
            return Ok(first);
        }
        let Some(challenge) = first.header("www-authenticate").map(str::to_owned) else {
            return Ok(first);
        };
        let Some(bearer) = self.token(&challenge)? else {
            return Ok(first);
        };
        if let Ok(mut held) = self.bearer.lock() {
            *held = Some(bearer.clone());
        }
        self.http.send(&request.header("Authorization", bearer))
    }

    /// The `Bearer` value the challenge's token service hands to anybody who wants to read.
    fn token(&self, challenge: &str) -> cidf::Result<Option<String>> {
        let Some(realm) = challenge_value(challenge, "realm") else {
            return Ok(None);
        };
        // A registry elsewhere must not send this machine to a service of its own network.
        let local = self.origin.starts_with("http://");
        if !(realm.starts_with("https://") || local)
            || crate::publish::require_https("realm", &realm, &[]).is_err()
        {
            return Err(cidf::Error::Answer(format!(
                "the registry sends to {realm:?} for a token, which is not an https address"
            )));
        }
        let service = challenge_value(challenge, "service").unwrap_or_default();
        let separator = if realm.contains('?') { '&' } else { '?' };
        let url = format!(
            "{realm}{separator}service={}&scope={}",
            cidf::url::encode(&service),
            cidf::url::encode(&format!("repository:{}:pull", self.repository))
        );
        let request =
            Request::new(Method::Get, url).header("User-Agent", crate::publish::dest::USER_AGENT);
        let answer = self.http.send(&request)?;
        if answer.status != 200 {
            return Ok(None);
        }
        let body = answer.json()?;
        Ok(body["token"]
            .as_str()
            .or_else(|| body["access_token"].as_str())
            .map(|token| format!("Bearer {token}")))
    }

    fn get(&self, path: &str, accept: Option<&str>) -> Result<Response> {
        let url = self.url(path);
        let mut request = Request::new(Method::Get, url.as_str());
        if let Some(accept) = accept {
            request = request.header("Accept", accept);
        }
        self.send(request)
            .map_err(|error| failed(format!("GET {url}: {error}")))
    }

    /// The manifest under `reference` (a tag or a digest): the answer as it is, 404 included.
    pub fn manifest(&self, reference: &str) -> Result<Response> {
        self.get(&format!("manifests/{reference}"), Some(MANIFEST_TYPES))
    }

    /// The blob (or, with `what` = `manifests`, the manifest) named by `digest`, checked against it.
    fn by_digest(&self, what: &str, digest: &str) -> Result<Vec<u8>> {
        if !is_digest(digest) {
            return Err(refused(format!("{digest:?} is not a sha256 digest")));
        }
        let accept = (what == "manifests").then_some(MANIFEST_TYPES);
        let answer = self.get(&format!("{what}/{digest}"), accept)?;
        if answer.status != 200 {
            return Err(failed(format!(
                "{}: answered {}",
                self.url(&format!("{what}/{digest}")),
                answer.status
            )));
        }
        let found = digest_of(&answer.body);
        if found != digest {
            return Err(refused(format!(
                "{} serves {found} under the digest {digest}",
                self.origin
            )));
        }
        Ok(answer.body)
    }

    /// A blob, checked against its digest.
    pub fn blob(&self, digest: &str) -> Result<Vec<u8>> {
        self.by_digest("blobs", digest)
    }

    /// The manifest and configuration of the base `digest`. When it names an index, the manifest for linux on
    /// `architecture` is taken; an index without one is refused.
    pub fn base_image(&self, digest: &str, architecture: &str) -> Result<BaseImage> {
        let mut manifest: Value = serde_json::from_slice(&self.by_digest("manifests", digest)?)?;
        if let Some(list) = manifest["manifests"].as_array() {
            let chosen = list
                .iter()
                .find(|m| {
                    m["platform"]["os"] == "linux" && m["platform"]["architecture"] == architecture
                })
                .and_then(|m| m["digest"].as_str())
                .ok_or_else(|| {
                    refused(format!(
                        "the base {digest} is an index with no linux/{architecture} image"
                    ))
                })?
                .to_owned();
            manifest = serde_json::from_slice(&self.by_digest("manifests", &chosen)?)?;
        }
        for (part, found, known) in [
            ("manifest", &manifest["mediaType"], &IMAGE_MANIFESTS),
            (
                "configuration",
                &manifest["config"]["mediaType"],
                &IMAGE_CONFIGS,
            ),
        ] {
            // A manifest may leave its own type out (OCI); one that is there must be an image's.
            if !(found.is_null() || known.iter().any(|known| found == known)) {
                return Err(refused(format!(
                    "the base {digest} has a {part} of the type {found}, which is not an image's"
                )));
            }
        }
        let config = manifest["config"]["digest"]
            .as_str()
            .ok_or_else(|| refused(format!("the base {digest} names no configuration")))?;
        let config = serde_json::from_slice(&self.blob(config)?)?;
        Ok(BaseImage { manifest, config })
    }

    /// Whether the registry holds the blob.
    pub fn holds_blob(&self, digest: &str) -> cidf::Result<bool> {
        let answer = self.send(Request::new(
            Method::Head,
            self.url(&format!("blobs/{digest}")),
        ))?;
        Ok(answer.status == 200)
    }

    /// Open an upload: the registry answers 202 with the address to send the blob to.
    pub fn open_upload(&self) -> cidf::Result<Response> {
        self.send(
            Request::new(Method::Post, self.url("blobs/uploads/"))
                .bytes("application/octet-stream", Vec::new()),
        )
    }

    /// Send the whole blob to the address an opened upload named. The address must be the registry's own.
    pub fn finish_upload(
        &self,
        location: &str,
        digest: &str,
        bytes: Vec<u8>,
    ) -> cidf::Result<Response> {
        let url = cidf::url::join(&self.url("blobs/uploads/"), location)
            .filter(|url| cidf::url::origin(url) == Some(self.origin.clone()))
            .ok_or_else(|| {
                cidf::Error::Answer(format!(
                    "the registry names {location:?} for an upload, which is not its own address"
                ))
            })?;
        let separator = if url.contains('?') { '&' } else { '?' };
        let url = format!("{url}{separator}digest={}", cidf::url::encode(digest));
        self.send(Request::new(Method::Put, url).bytes("application/octet-stream", bytes))
    }

    /// Store the manifest under `tag`.
    pub fn put_manifest(
        &self,
        tag: &str,
        media_type: &str,
        bytes: Vec<u8>,
    ) -> cidf::Result<Response> {
        self.send(
            Request::new(Method::Put, self.url(&format!("manifests/{tag}")))
                .bytes(media_type, bytes),
        )
    }
}
