//! npm: the release's tarball, uploaded as it is (`--ignore-scripts` and `--provenance=false` have no meaning here: nothing runs).
//!
//! The registry's own interface is `PUT /<name>` with the package document and the tarball as a base64 attachment, as
//! `libnpmpublish` sends it. Identity: the version's `dist.integrity` is the sha512 of the tarball.
use super::super::engine::{Destination, Observed, UploadError};
use super::super::secret::{Secret, NPM};
use super::{get, rejection, unverifiable, upload_exchange, Endpoints};
use crate::{Error, Result};
use cidf::http::{Http, Method, Request};
use cidf::url::base64;
use serde_json::{json, Value};
use sha1::Sha1;
use sha2::{Digest, Sha512};
use std::io::Read;
use std::sync::Arc;

pub struct Npm {
    pub http: Arc<dyn Http>,
    pub endpoints: Endpoints,
    pub name: String,
    pub version: String,
    pub bytes: Vec<u8>,
}

fn encode_name(name: &str) -> String {
    name.replacen('/', "%2f", 1)
}

fn integrity(bytes: &[u8]) -> String {
    format!("sha512-{}", base64(&Sha512::digest(bytes)))
}

/// The `package/package.json` of a tarball.
pub fn manifest(bytes: &[u8]) -> Result<Value> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
    for item in archive
        .entries()
        .map_err(|e| Error::Refused(format!("the tarball is not a gzipped tar: {e}")))?
    {
        let mut item = item.map_err(|e| Error::Refused(format!("the tarball is damaged: {e}")))?;
        if item
            .path()
            .map(|p| p.to_string_lossy() == "package/package.json")
            .unwrap_or(false)
        {
            let mut text = Vec::new();
            item.read_to_end(&mut text)?;
            return Ok(serde_json::from_slice(&text)?);
        }
    }
    Err(Error::Refused(
        "the tarball holds no package/package.json".into(),
    ))
}

/// The document `PUT /<name>` takes.
pub fn document(registry: &str, name: &str, version: &str, bytes: &[u8]) -> Result<Value> {
    let manifest = manifest(bytes)?;
    if manifest["name"] != name || manifest["version"] != version {
        return Err(Error::Refused(format!(
            "the tarball is {} {}, not {name} {version}",
            manifest["name"], manifest["version"]
        )));
    }
    let unscoped = name.rsplit('/').next().unwrap_or(name);
    let file = format!("{unscoped}-{version}.tgz");
    let tarball = format!("{}/{name}/-/{file}", registry.trim_end_matches('/'));
    let mut version_entry = manifest.clone();
    let object = version_entry
        .as_object_mut()
        .ok_or_else(|| Error::Refused("package.json is not an object".into()))?;
    object.insert("_id".into(), json!(format!("{name}@{version}")));
    object.insert(
        "dist".into(),
        json!({
            "integrity": integrity(bytes),
            "shasum": hex::encode(Sha1::digest(bytes)),
            "tarball": tarball,
        }),
    );
    // A pre-release is never `latest`.
    let tag = if version.contains('-') {
        "next"
    } else {
        "latest"
    };
    let mut doc = json!({
        "_id": name,
        "name": name,
        "dist-tags": { tag: version },
        "versions": { version: version_entry },
        "_attachments": {
            format!("{name}-{version}.tgz"): {
                "content_type": "application/octet-stream",
                "data": base64(bytes),
                "length": bytes.len(),
            }
        },
    });
    if let Some(description) = manifest.get("description") {
        doc["description"] = description.clone();
    }
    if let Some(access) = manifest.pointer("/publishConfig/access") {
        doc["access"] = access.clone();
    }
    Ok(doc)
}

impl Destination for Npm {
    fn id(&self) -> String {
        format!("npm:{}", self.name)
    }
    fn registry(&self) -> &str {
        "npm"
    }
    fn credential(&self) -> Option<&'static str> {
        Some(NPM)
    }
    fn name(&self) -> String {
        self.name.clone()
    }
    fn version(&self) -> String {
        self.version.clone()
    }
    fn expected(&self) -> String {
        integrity(&self.bytes)
    }

    fn observe(&self) -> Result<Observed> {
        let url = format!(
            "{}/{}",
            self.endpoints.npm.trim_end_matches('/'),
            encode_name(&self.name)
        );
        let answer = get(&*self.http, &url, &[("Accept", "application/json".into())])?;
        match answer.status {
            404 => return Ok(Observed::NameUnknown),
            200 => {}
            other => return Ok(unverifiable(format!("the registry answered {other}"))),
        }
        let Ok(document) = answer.json() else {
            return Ok(unverifiable("the registry's answer is not JSON"));
        };
        let Some(held) = document["versions"].get(&self.version) else {
            return Ok(Observed::VersionAbsent);
        };
        Ok(
            match held.pointer("/dist/integrity").and_then(Value::as_str) {
                Some(sum) if sum == integrity(&self.bytes) => Observed::Same,
                Some(sum) => Observed::Different(sum.to_owned()),
                None => unverifiable("the version shows no integrity"),
            },
        )
    }

    fn upload(&self, secret: Option<&Secret>) -> std::result::Result<(), UploadError> {
        let secret = secret.ok_or_else(|| UploadError::Refused("no credential".into()))?;
        let doc = document(&self.endpoints.npm, &self.name, &self.version, &self.bytes)
            .map_err(|e| UploadError::Refused(e.to_string()))?;
        let url = format!(
            "{}/{}",
            self.endpoints.npm.trim_end_matches('/'),
            encode_name(&self.name)
        );
        let request = Request::new(Method::Put, url)
            .header("User-Agent", super::USER_AGENT)
            .header("Authorization", format!("Bearer {}", secret.expose()))
            .header("Accept", "application/json")
            .json(&doc);
        let answer = upload_exchange(&*self.http, &request)?;
        if matches!(answer.status, 200 | 201) {
            Ok(())
        } else {
            Err(rejection(&answer))
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::super::fake::{answer, Routes};
    use super::*;
    use std::io::Write;

    pub fn tarball(name: &str, version: &str, extra: &str) -> Vec<u8> {
        let manifest = format!(
            "{{\"name\":\"{name}\",\"version\":\"{version}\",\"description\":\"A thing\"{extra}}}"
        );
        let mut tar = tar::Builder::new(Vec::new());
        for (path, bytes) in [
            ("package/package.json", manifest.into_bytes()),
            ("package/index.js", b"module.exports = 1;\n".to_vec()),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append_data(&mut header, path, &bytes[..]).unwrap();
        }
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&tar.into_inner().unwrap()).unwrap();
        gz.finish().unwrap()
    }

    fn destination(routes: &Arc<Routes>, name: &str, bytes: Vec<u8>) -> Npm {
        Npm {
            http: routes.clone(),
            endpoints: Endpoints {
                npm: "https://npm.example".into(),
                ..Endpoints::default()
            },
            name: name.into(),
            version: "1.2.0".into(),
            bytes,
        }
    }

    #[test]
    fn the_document_carries_the_manifest_the_integrity_and_the_tarball_as_an_attachment() {
        let bytes = tarball(
            "@team/thing",
            "1.2.0",
            ",\"publishConfig\":{\"access\":\"public\"}",
        );
        let doc = document("https://npm.example/", "@team/thing", "1.2.0", &bytes).unwrap();
        assert_eq!(doc["dist-tags"], json!({"latest": "1.2.0"}));
        assert_eq!(doc["access"], "public");
        let version = &doc["versions"]["1.2.0"];
        assert_eq!(version["_id"], "@team/thing@1.2.0");
        assert_eq!(version["dist"]["integrity"], integrity(&bytes));
        assert_eq!(
            version["dist"]["tarball"],
            "https://npm.example/@team/thing/-/thing-1.2.0.tgz"
        );
        let attachment = &doc["_attachments"]["@team/thing-1.2.0.tgz"];
        assert_eq!(attachment["data"], base64(&bytes));
        assert_eq!(attachment["length"], bytes.len());
        // A pre-release is published under `next`.
        let pre = tarball("thing", "1.3.0-rc.1", "");
        let doc = document("https://npm.example", "thing", "1.3.0-rc.1", &pre).unwrap();
        assert_eq!(doc["dist-tags"], json!({"next": "1.3.0-rc.1"}));
        // The tarball must be the package asked for.
        assert!(document("https://npm.example", "other", "1.2.0", &bytes).is_err());
    }

    #[test]
    fn identity_is_the_integrity_of_the_version() {
        let bytes = tarball("thing", "1.2.0", "");
        let held = |integrity: &str| {
            json!({"versions": {"1.2.0": {"dist": {"integrity": integrity}}, "1.1.0": {"dist": {}}}}).to_string()
        };
        let routes = Routes::new();
        let same = held(&integrity(&bytes));
        routes
            .on(move |r| (r.url == "https://npm.example/thing").then(|| answer(200, same.clone())));
        assert_eq!(
            destination(&routes, "thing", bytes.clone())
                .observe()
                .unwrap(),
            Observed::Same
        );
        let routes = Routes::new();
        let other = held("sha512-AAAA");
        routes.on(move |_| Some(answer(200, other.clone())));
        assert_eq!(
            destination(&routes, "thing", bytes.clone())
                .observe()
                .unwrap(),
            Observed::Different("sha512-AAAA".into())
        );
        let routes = Routes::new();
        routes.on(|_| Some(answer(200, json!({"versions": {"1.0.0": {}}}).to_string())));
        assert_eq!(
            destination(&routes, "thing", bytes.clone())
                .observe()
                .unwrap(),
            Observed::VersionAbsent
        );
        let routes = Routes::new();
        routes.on(|_| Some(answer(404, "")));
        assert_eq!(
            destination(&routes, "@team/thing", bytes.clone())
                .observe()
                .unwrap(),
            Observed::NameUnknown
        );
        assert!(routes.seen.lock().unwrap()[0]
            .url
            .ends_with("/@team%2fthing"));
        let routes = Routes::new();
        routes.on(|_| {
            Some(answer(
                200,
                json!({"versions": {"1.2.0": {"dist": {"shasum": "x"}}}}).to_string(),
            ))
        });
        assert!(matches!(
            destination(&routes, "thing", bytes).observe().unwrap(),
            Observed::Unverifiable(_)
        ));
    }

    #[test]
    fn the_upload_is_a_put_of_the_document_with_a_bearer_token() {
        let bytes = tarball("thing", "1.2.0", "");
        let routes = Routes::new();
        routes.on(|r| (r.method == Method::Put).then(|| answer(200, "{}")));
        destination(&routes, "thing", bytes.clone())
            .upload(Some(&Secret::new("tok")))
            .unwrap();
        let seen = routes.seen.lock().unwrap();
        assert_eq!(seen[0].url, "https://npm.example/thing");
        assert!(seen[0]
            .headers
            .iter()
            .any(|(k, v)| k == "Authorization" && v == "Bearer tok"));
        let sent: Value = serde_json::from_slice(seen[0].body.as_ref().unwrap()).unwrap();
        assert_eq!(
            sent["_attachments"]["thing-1.2.0.tgz"]["data"],
            base64(&bytes)
        );
    }

    #[test]
    fn a_rejection_is_told_from_a_rate_limit_and_an_unknown_outcome() {
        let bytes = tarball("thing", "1.2.0", "");
        for (status, want) in [(429u16, "rate"), (403, "refused"), (502, "unknown")] {
            let routes = Routes::new();
            routes.on(move |_| Some(answer(status, "no")));
            let result =
                destination(&routes, "thing", bytes.clone()).upload(Some(&Secret::new("t")));
            match (result, want) {
                (Err(UploadError::RateLimited { .. }), "rate")
                | (Err(UploadError::Refused(_)), "refused")
                | (Err(UploadError::Unknown(_)), "unknown") => {}
                (other, _) => panic!("{status}: {other:?}"),
            }
        }
    }
}
