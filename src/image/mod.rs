//! The `image` kind: released files put on top of a named base image, as a container image in the OCI format.
//!
//! `cidr release build` calls [`build`] instead of a build command; `cidr release publish` sends the result to the
//! forge's registry ([`crate::publish::dest::image`]). Nothing is compiled, no container engine runs and no command of the
//! repository runs: the three files of the release are derived from the table, the named files and the named base.

pub mod assemble;
pub mod registry;

use crate::decl::ImageDecl;
use crate::publish::require_https;
use crate::worker::pack::sha256_hex;
use crate::{Error, Result};
use cidf::http::{Http, Method, Request};
use std::collections::BTreeSet;
use std::path::{Component, Path};
use std::sync::Arc;

/// The image's manifest, a file of the release. Its SHA-256, the line in `SHA256SUMS`, IS the image digest.
pub const MANIFEST: &str = "image-manifest.json";
/// The image's configuration (command, user, the layers' uncompressed digests), a file of the release.
pub const CONFIG: &str = "image-config.json";
/// The one layer cidr writes, with the named files, a file of the release. The base's layers are not copied into it.
pub const LAYER: &str = "image-layer.tar.gz";
/// The files an image release holds besides cidr's own record and sums.
pub const ASSETS: [&str; 3] = [CONFIG, LAYER, MANIFEST];

fn refused(message: impl Into<String>) -> Error {
    Error::Refused(message.into())
}

/// The base image of a table: `host/repository@sha256:<hex>`, always named by digest so that it cannot change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Base {
    /// `scheme://host[:port]` of its registry.
    pub origin: String,
    pub repository: String,
    /// `sha256:<hex>` of the manifest, or of the index of manifests.
    pub digest: String,
}

/// Whether `digest` is `sha256:` and 64 lower-case hex digits.
pub fn is_digest(digest: &str) -> bool {
    digest.strip_prefix("sha256:").is_some_and(is_sha256)
}

fn is_sha256(hex: &str) -> bool {
    hex.len() == 64
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The digest of `bytes` as registries write it.
pub fn digest_of(bytes: &[u8]) -> String {
    format!("sha256:{}", sha256_hex(bytes))
}

/// A name of a repository on a registry (OCI): lower-case words joined by `.`, `_` or `-`, parts joined by `/`.
pub fn is_repository(name: &str) -> bool {
    name.split('/').all(|part| {
        part.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
            && part.ends_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
            && part
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
    })
}

impl Base {
    /// Read a table's `base`. An error names what is missing: the registry's host, the repository or the digest.
    pub fn parse(text: &str) -> Result<Base> {
        let wrong = |why: &str| {
            refused(format!(
                "base {text:?} {why}: a base is <host>/<repository>@sha256:<64 hex>"
            ))
        };
        let (name, digest) = text
            .split_once('@')
            .ok_or_else(|| wrong("names no digest"))?;
        if !is_digest(digest) {
            return Err(wrong("names no sha256 digest"));
        }
        let (host, repository) = name
            .split_once('/')
            .filter(|(host, _)| host.contains(['.', ':']) || *host == "localhost")
            .ok_or_else(|| wrong("names no registry host"))?;
        if !is_repository(repository) {
            return Err(wrong(
                "has no plain repository name (a tag is not allowed beside the digest)",
            ));
        }
        // Plain http is for a registry on this machine alone (the tests' stand-in).
        let bare = host.rsplit_once(':').map_or(host, |(h, _)| h);
        let scheme = if bare == "localhost" || bare == "127.0.0.1" {
            "http"
        } else {
            "https"
        };
        let origin = format!("{scheme}://{host}");
        require_https("base", &origin, &[])?;
        Ok(Base {
            origin,
            repository: repository.to_owned(),
            digest: digest.to_owned(),
        })
    }
}

/// The processor the image is for, in the registry's words.
pub fn architecture(platform: &str) -> Result<&'static str> {
    match platform {
        "linux-x86_64" => Ok("amd64"),
        "linux-aarch64" | "linux-arm64" => Ok("arm64"),
        other => Err(refused(format!(
            "platform {other:?} is not one an image is made for (linux-x86_64, linux-arm64)"
        ))),
    }
}

/// A file's address with its own `{version}` put in.
fn address(url: &str, version: &str) -> String {
    url.replace("{version}", version)
}

/// The path of a file inside the image without its leading `/`; an error says why it is not one cidr writes.
pub fn image_path(path: &str) -> Result<&str> {
    let wrong = || {
        refused(format!(
            "path {path:?} is not an absolute, plain path of a file in the image"
        ))
    };
    let inside = path.strip_prefix('/').ok_or_else(wrong)?;
    let plain = !inside.is_empty()
        && !inside.ends_with('/')
        && !inside.contains("//")
        && !inside.chars().any(|c| c.is_control() || c == '\\')
        && inside.split('/').all(|part| part != "." && part != "..")
        && Path::new(inside)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
        // A name that starts with `.wh.` is how a layer DELETES a file of the layers below it.
        && inside.split('/').all(|part| !part.starts_with(".wh."));
    if plain {
        Ok(inside)
    } else {
        Err(wrong())
    }
}

/// Add a file's path to those of the image: refused when it is there already, or when one of the two would have to be a
/// file and a directory at once.
fn add_path(paths: &mut BTreeSet<String>, path: &str) -> Result<()> {
    if paths.contains(path) {
        return Err(refused(format!("the path \"/{path}\" is named twice")));
    }
    let above = path
        .match_indices('/')
        .any(|(at, _)| paths.contains(&path[..at]));
    let directory = format!("{path}/");
    let below = paths
        .range(directory.clone()..)
        .next()
        .is_some_and(|next| next.starts_with(&directory));
    if above || below {
        return Err(refused(format!(
            "the path \"/{path}\" is both a file and a directory"
        )));
    }
    paths.insert(path.to_owned());
    Ok(())
}

/// Refuse the image of a private repository whose table does not say that it knows who will see it: a forge gives an
/// image the visibility of its owner, so below a public organisation anybody can pull what a private repository holds.
pub fn check_visibility(image: &ImageDecl, private_repository: bool) -> Result<()> {
    if private_repository && image.visibility.is_none() {
        return Err(refused(format!(
            "image program {}: the repository is private, but its image is as visible as its OWNER: below a public \
             organisation anybody can pull it without a login. If that is meant, the table says `visibility = \"owner\"`",
            image.name
        )));
    }
    Ok(())
}

/// The table's own rules for an `image` program: everything that can be refused without asking anybody.
pub fn validate(image: &ImageDecl) -> Result<()> {
    let name = &image.name;
    let wrong = |why: String| refused(format!("image program {name}: {why}"));
    if !is_repository(name) || name.contains('/') {
        return Err(wrong(
            "the name is the image's name on the registry: lower-case letters and digits, joined by . _ or -".into(),
        ));
    }
    Base::parse(&image.base).map_err(|e| wrong(e.to_string()))?;
    architecture(&image.platform).map_err(|e| wrong(e.to_string()))?;
    crate::decl::check_argv(&image.command, "command", name)?;
    // `user` or `user:group`, as names or numbers.
    let user_ok = !image.user.is_empty()
        && image
            .user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-:".contains(&b));
    if !user_ok {
        return Err(wrong(
            "user is a name or number, with :group if wanted".into(),
        ));
    }
    if image.files.is_empty() {
        return Err(wrong("files is empty".into()));
    }
    if let Some(other) = image.visibility.as_deref().filter(|v| *v != "owner") {
        return Err(wrong(format!(
            "visibility {other:?} is not one: \"owner\" is the only one a forge's registry has"
        )));
    }
    let mut paths = BTreeSet::new();
    for file in &image.files {
        let inside = image_path(&file.path).map_err(|e| wrong(e.to_string()))?;
        if file.unpack && file.executable {
            return Err(wrong(format!(
                "{:?} is unpacked: its files have the modes of the archive, not `executable`",
                file.path
            )));
        }
        // What an archive puts below its directory is known when it is here: `build` checks all paths again.
        if !file.unpack {
            add_path(&mut paths, inside).map_err(|e| wrong(e.to_string()))?;
        }
        if file.version.is_empty() {
            return Err(wrong(format!("the file {:?} names no version", file.path)));
        }
        require_https("url", &address(&file.url, &file.version), &[])
            .map_err(|e| wrong(e.to_string()))?;
        if !is_sha256(&file.sha256) {
            return Err(wrong(format!(
                "the file {:?} has no sha256 of 64 lower-case hex digits",
                file.path
            )));
        }
    }
    Ok(())
}

/// The login released files of one forge are read with, and the addresses of that forge: it is given to no other one.
pub struct Login {
    /// Every address the forge is known by: the one this machine reaches it at, and the one it calls itself.
    pub origins: Vec<String>,
    pub authorization: String,
}

/// How [`build`] ended without an error.
#[derive(Debug, PartialEq, Eq)]
pub enum Built {
    /// [`ASSETS`] are written.
    Image,
    /// Nothing is written: the file at this address is not there for a reader without a login. The step that holds the
    /// read credential puts the image together ([`crate::release::flow::upload`]).
    NeedsLogin(String),
}

/// The bytes of one named file, checked against the table; `None` when there was no login and the answer says that one
/// could help (a forge hides a private file as "not found").
fn fetch(
    file: &crate::decl::ImageFile,
    http: &dyn Http,
    login: Option<&Login>,
) -> Result<Option<Vec<u8>>> {
    let url = address(&file.url, &file.version);
    let request = Request::new(Method::Get, url.as_str());
    let request = match login {
        Some(login)
            if login
                .origins
                .iter()
                .any(|origin| cidf::url::origin(&url) == cidf::url::origin(origin)) =>
        {
            request.header("Authorization", login.authorization.as_str())
        }
        _ => request,
    };
    let answer = http
        .send(&request)
        .map_err(|error| Error::Failed(format!("GET {url}: {error}")))?;
    if login.is_none() && matches!(answer.status, 401 | 403 | 404) {
        return Ok(None);
    }
    if answer.status != 200 {
        return Err(Error::Failed(format!(
            "GET {url}: answered {}",
            answer.status
        )));
    }
    let found = sha256_hex(&answer.body);
    if found != file.sha256 {
        return Err(refused(format!(
            "{url} has the sha256 {found}, the table names {}",
            file.sha256
        )));
    }
    Ok(Some(answer.body))
}

/// Fetch every named file and the base's manifest and configuration, and write [`ASSETS`] into `out`. The same table
/// gives the same bytes. The base is read without a login, and so are the files unless `login` is of their forge. An
/// error means nothing to publish: a file or the base could not be read, or its bytes are not the ones the table names.
pub fn build(
    image: &ImageDecl,
    http: Arc<dyn Http>,
    login: Option<&Login>,
    out: &Path,
) -> Result<Built> {
    validate(image)?;
    let mut files = Vec::new();
    for file in &image.files {
        let Some(bytes) = fetch(file, &*http, login)? else {
            return Ok(Built::NeedsLogin(address(&file.url, &file.version)));
        };
        let path = image_path(&file.path)?;
        if file.unpack {
            files.extend(assemble::unpack(path, &bytes)?);
        } else {
            files.push(assemble::File {
                path: path.to_owned(),
                bytes,
                executable: file.executable,
            });
        }
    }
    let mut paths = BTreeSet::new();
    for file in &files {
        add_path(&mut paths, &file.path)?;
    }
    let base = Base::parse(&image.base)?;
    let fetched = registry::Registry::pull(http, &base)
        .base_image(&base.digest, architecture(&image.platform)?)?;
    let made = assemble::assemble(
        &fetched,
        files,
        &assemble::Start {
            command: image.command.clone(),
            user: image.user.clone(),
            architecture: architecture(&image.platform)?,
        },
    )?;
    std::fs::write(out.join(LAYER), &made.layer)?;
    std::fs::write(out.join(CONFIG), &made.config)?;
    std::fs::write(out.join(MANIFEST), &made.manifest)?;
    eprintln!("cidr release: image {}", digest_of(&made.manifest));
    Ok(Built::Image)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_base_names_its_host_repository_and_digest() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let base = Base::parse(&format!("registry.example.org/a/b@{digest}")).unwrap();
        assert_eq!(base.origin, "https://registry.example.org");
        assert_eq!(base.repository, "a/b");
        for bad in [
            "registry.example.org/a/b:latest".to_owned(),
            format!("a/b@{digest}"),
            format!("registry.example.org/a/b:1@{digest}"),
            "registry.example.org/a/b@sha256:abc".to_owned(),
        ] {
            assert!(Base::parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_path_that_leaves_the_image_or_deletes_is_refused() {
        assert_eq!(image_path("/usr/bin/x").unwrap(), "usr/bin/x");
        for bad in [
            "x", "/", "/a/", "/a//b", "/a/../b", "/./a", "/a/.wh.b", "/a\nb", "/a\\b",
        ] {
            assert!(image_path(bad).is_err(), "{bad:?}");
        }
    }
}
