//! A stand-in container registry on the fake's socket: the base's repository (`base/...`, pulled by anybody) and the
//! forge's own (`o/...`, pushed with the forge's token), each behind the token exchange a real registry asks for.
//! `GET /files/<name>` serves the released files an image is made of. It only knows what the tests need.

use super::{queried, respond, respond_with, State, READ, WRITE};
use std::net::TcpStream;

/// The manifest and blobs of the registry, by `(repository, digest or tag)`.
#[derive(Default)]
pub struct Oci {
    pub files: std::collections::BTreeMap<String, Vec<u8>>,
    pub blobs: std::collections::BTreeMap<(String, String), Vec<u8>>,
    pub manifests: std::collections::BTreeMap<(String, String), Vec<u8>>,
    /// Released files only the forge's read credential sees; anybody else is told there is none.
    pub private_files: std::collections::BTreeSet<String>,
    /// Where the registry of the base says its tokens are; empty: here.
    pub realm: String,
    /// What an upload's `Location` starts with; empty: a path of this registry.
    pub upload_origin: String,
    /// Every login a request for `/files/` or below `base/` carried: there must be none but the ones a test expects.
    pub logins: Vec<(String, String)>,
}

fn digest(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

fn status(stream: &mut TcpStream, code: u16, headers: &[(&str, String)]) {
    respond_with(stream, code, headers, b"")
}

/// Answer a request for a released file or for the registry; `false` when the path is neither.
#[allow(clippy::too_many_arguments)]
pub fn serve(
    stream: &mut TcpStream,
    s: &mut State,
    port: u16,
    method: &str,
    path: &str,
    query: &str,
    auth: &str,
    body: &[u8],
) -> bool {
    let foreign = path.starts_with("/files/") || path.starts_with("/v2/base/");
    if foreign && !auth.is_empty() {
        s.oci.logins.push((path.to_owned(), auth.to_owned()));
    }
    if let Some(name) = path.strip_prefix("/files/") {
        // Both credentials of the forge read; the tests look at `logins` for which one was used.
        let hidden = s.oci.private_files.contains(name)
            && ![READ, WRITE].iter().any(|t| auth == format!("Bearer {t}"));
        match s.oci.files.get(name).filter(|_| !hidden) {
            Some(bytes) => respond(stream, 200, bytes),
            None => respond(stream, 404, b""),
        }
        return true;
    }
    let Some(rest) = path.strip_prefix("/v2/") else {
        return false;
    };
    // `user:token` of the forge, as the `Basic` header carries it.
    let login = format!(
        "Basic {}",
        cidf::url::base64(format!("o:{WRITE}").as_bytes())
    );
    if rest == "token" {
        let scope = queried(query, "scope");
        let repository = scope.split(':').nth(1).unwrap_or("").to_owned();
        let token = format!("{{\"token\":\"t:{repository}\"}}");
        respond(stream, 200, token.as_bytes());
        return true;
    }
    let (repository, what, reference) = if let Some(at) = rest.find("/blobs/uploads/") {
        (
            &rest[..at],
            "uploads",
            &rest[at + "/blobs/uploads/".len()..],
        )
    } else if let Some((repository, reference)) = rest.split_once("/blobs/") {
        (repository, "blobs", reference)
    } else if let Some((repository, reference)) = rest.split_once("/manifests/") {
        (repository, "manifests", reference)
    } else {
        respond(stream, 404, b"");
        return true;
    };
    // The forge's own registry takes its login as it is; the base's one wants the token it hands to anybody.
    let known = if repository.starts_with("o/") {
        auth == login
    } else {
        auth == format!("Bearer t:{repository}")
    };
    if !known {
        let realm = if s.oci.realm.is_empty() {
            format!("http://127.0.0.1:{port}/v2/token")
        } else {
            s.oci.realm.clone()
        };
        let challenge = format!(
            "Bearer realm=\"{realm}\",service=\"fake\",scope=\"repository:{repository}:pull\""
        );
        status(stream, 401, &[("WWW-Authenticate", challenge)]);
        return true;
    }
    let key = (repository.to_owned(), reference.to_owned());
    match (method, what) {
        ("GET", "blobs") => match s.oci.blobs.get(&key) {
            Some(bytes) => respond(stream, 200, bytes),
            None => respond(stream, 404, b""),
        },
        ("HEAD", "blobs") => {
            let code = if s.oci.blobs.contains_key(&key) {
                200
            } else {
                404
            };
            status(stream, code, &[]);
        }
        ("POST", "uploads") => {
            s.next += 1;
            let location = format!(
                "{}/v2/{repository}/blobs/uploads/{}?state=x",
                s.oci.upload_origin, s.next
            );
            status(stream, 202, &[("Location", location)]);
        }
        ("PUT", "uploads") => {
            let wanted = queried(query, "digest");
            if digest(body) == wanted {
                s.oci
                    .blobs
                    .insert((repository.to_owned(), wanted), body.to_vec());
                status(stream, 201, &[]);
            } else {
                status(stream, 400, &[]);
            }
        }
        ("GET", "manifests") => match s.oci.manifests.get(&key) {
            Some(bytes) => respond(stream, 200, bytes),
            None => respond(stream, 404, b""),
        },
        ("PUT", "manifests") => {
            s.oci.manifests.insert(key, body.to_vec());
            status(stream, 201, &[]);
        }
        _ => respond(stream, 405, b""),
    }
    true
}
