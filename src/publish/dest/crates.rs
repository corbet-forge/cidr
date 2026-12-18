//! crates.io: the release's `.crate`, uploaded as it is.
//!
//! `cargo publish` repackages the working tree, so crates.io would hold other bytes than the forge release. The registry's own
//! interface takes a finished package: `PUT /api/v1/crates/new` with a length-prefixed JSON description and the `.crate`. The
//! description is made from the `Cargo.toml` inside the crate (the normalized one cargo wrote), as cargo makes it from the
//! manifest. Identity: the index's `cksum` of the version is the sha256 of the `.crate`.
use super::super::engine::{Destination, Observed, UploadError};
use super::super::secret::{Secret, CRATES_IO};
use super::{get, rejection, unverifiable, upload_exchange, Endpoints};
use crate::worker::pack::sha256_hex;
use crate::{Error, Result};
use cidf::http::{Http, Method, Request};
use serde_json::{json, Map, Value};
use std::io::Read;
use std::sync::Arc;

pub struct Crates {
    pub http: Arc<dyn Http>,
    pub endpoints: Endpoints,
    pub name: String,
    pub version: String,
    pub bytes: Vec<u8>,
}

/// Where the sparse index keeps a crate.
pub fn index_path(name: &str) -> String {
    let n = name.to_ascii_lowercase();
    match n.len() {
        1 => format!("1/{n}"),
        2 => format!("2/{n}"),
        3 => format!("3/{}/{n}", &n[..1]),
        _ => format!("{}/{}/{n}", &n[..2], &n[2..4]),
    }
}

/// A file of the `.crate` (a gzipped tar whose entries are under `<name>-<version>/`).
fn entry(bytes: &[u8], path: &str) -> Result<Option<Vec<u8>>> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
    for item in archive
        .entries()
        .map_err(|e| Error::Refused(format!("the .crate is not a gzipped tar: {e}")))?
    {
        let mut item = item.map_err(|e| Error::Refused(format!("the .crate is damaged: {e}")))?;
        let name = item
            .path()
            .map_err(|e| Error::Refused(format!("the .crate holds a bad path: {e}")))?
            .to_string_lossy()
            .into_owned();
        if name == path {
            let mut out = Vec::new();
            item.read_to_end(&mut out)?;
            return Ok(Some(out));
        }
    }
    Ok(None)
}

fn text_list(value: Option<&toml::Value>) -> Vec<String> {
    value
        .and_then(toml::Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn dependency(key: &str, spec: &toml::Value, kind: &str, target: Option<&str>) -> Value {
    let table = spec.as_table();
    let get = |name: &str| table.and_then(|t| t.get(name));
    let version = match spec {
        toml::Value::String(req) => req.clone(),
        _ => get("version")
            .and_then(toml::Value::as_str)
            .unwrap_or("*")
            .to_owned(),
    };
    let package = get("package").and_then(toml::Value::as_str);
    let default_features = get("default-features")
        .or_else(|| get("default_features"))
        .and_then(toml::Value::as_bool)
        .unwrap_or(true);
    json!({
        "name": package.unwrap_or(key),
        "version_req": version,
        "features": text_list(get("features")),
        "optional": get("optional").and_then(toml::Value::as_bool).unwrap_or(false),
        "default_features": default_features,
        "target": target,
        "kind": kind,
        "registry": get("registry").or_else(|| get("registry-index")).and_then(toml::Value::as_str),
        "explicit_name_in_toml": package.map(|_| key),
    })
}

fn dependencies(manifest: &toml::Table) -> Vec<Value> {
    let mut out = Vec::new();
    let tables = [
        ("dependencies", "normal"),
        ("dev-dependencies", "dev"),
        ("build-dependencies", "build"),
    ];
    for (section, kind) in tables {
        if let Some(table) = manifest.get(section).and_then(toml::Value::as_table) {
            for (key, spec) in table {
                out.push(dependency(key, spec, kind, None));
            }
        }
    }
    if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
        for (cfg, body) in targets {
            for (section, kind) in tables {
                if let Some(table) = body.get(section).and_then(toml::Value::as_table) {
                    for (key, spec) in table {
                        out.push(dependency(key, spec, kind, Some(cfg)));
                    }
                }
            }
        }
    }
    out
}

/// The description crates.io takes with the package, made from the crate's own normalized `Cargo.toml`.
pub fn metadata(bytes: &[u8], name: &str, version: &str) -> Result<Value> {
    let root = format!("{name}-{version}");
    let manifest_text = entry(bytes, &format!("{root}/Cargo.toml"))?
        .ok_or_else(|| Error::Refused(format!("the .crate holds no {root}/Cargo.toml")))?;
    let manifest: toml::Table = toml::from_str(&String::from_utf8_lossy(&manifest_text))?;
    let package = manifest
        .get("package")
        .and_then(toml::Value::as_table)
        .ok_or_else(|| Error::Refused("the crate's Cargo.toml has no [package]".into()))?;
    let field = |key: &str| package.get(key).and_then(toml::Value::as_str);
    if field("name") != Some(name) || field("version") != Some(version) {
        return Err(Error::Refused(format!(
            "the crate is {} {}, not {name} {version}",
            field("name").unwrap_or("?"),
            field("version").unwrap_or("?")
        )));
    }
    let readme_file = field("readme");
    let readme = match readme_file {
        Some(file) => entry(bytes, &format!("{root}/{file}"))?
            .map(|b| String::from_utf8_lossy(&b).into_owned()),
        None => None,
    };
    let mut features = Map::new();
    if let Some(table) = manifest.get("features").and_then(toml::Value::as_table) {
        for (key, list) in table {
            features.insert(key.clone(), json!(text_list(Some(list))));
        }
    }
    Ok(json!({
        "name": name,
        "vers": version,
        "deps": dependencies(&manifest),
        "features": features,
        "authors": text_list(package.get("authors")),
        "description": field("description"),
        "documentation": field("documentation"),
        "homepage": field("homepage"),
        "readme": readme,
        "readme_file": readme_file,
        "keywords": text_list(package.get("keywords")),
        "categories": text_list(package.get("categories")),
        "license": field("license"),
        "license_file": field("license-file"),
        "repository": field("repository"),
        "badges": {},
        "links": field("links"),
        "rust_version": field("rust-version"),
    }))
}

/// The body of the upload: the description and the package, each with its length (4 bytes, little endian).
pub fn body(description: &Value, krate: &[u8]) -> Result<Vec<u8>> {
    let json = serde_json::to_vec(description)?;
    let mut out = Vec::with_capacity(json.len() + krate.len() + 8);
    out.extend_from_slice(&(json.len() as u32).to_le_bytes());
    out.extend_from_slice(&json);
    out.extend_from_slice(&(krate.len() as u32).to_le_bytes());
    out.extend_from_slice(krate);
    Ok(out)
}

impl Destination for Crates {
    fn id(&self) -> String {
        format!("crates:{}", self.name)
    }
    fn registry(&self) -> &str {
        "crates"
    }
    fn credential(&self) -> Option<&'static str> {
        Some(CRATES_IO)
    }
    fn name(&self) -> String {
        self.name.clone()
    }
    fn version(&self) -> String {
        self.version.clone()
    }
    fn expected(&self) -> String {
        format!("sha256:{}", sha256_hex(&self.bytes))
    }

    fn observe(&self) -> Result<Observed> {
        let url = format!(
            "{}/{}",
            self.endpoints.crates_index.trim_end_matches('/'),
            index_path(&self.name)
        );
        let answer = get(&*self.http, &url, &[])?;
        match answer.status {
            404 => return Ok(Observed::NameUnknown),
            200 => {}
            other => return Ok(unverifiable(format!("the index answered {other}"))),
        }
        let text = String::from_utf8_lossy(&answer.body);
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            let Ok(value) = serde_json::from_str::<Value>(line) else {
                return Ok(unverifiable("the index holds a line that is not JSON"));
            };
            if value["vers"].as_str() == Some(&self.version) {
                return Ok(match value["cksum"].as_str() {
                    Some(sum) if sum == sha256_hex(&self.bytes) => Observed::Same,
                    Some(sum) => Observed::Different(format!("sha256:{sum}")),
                    None => unverifiable("the index shows no checksum"),
                });
            }
        }
        Ok(Observed::VersionAbsent)
    }

    fn upload(&self, secret: Option<&Secret>) -> std::result::Result<(), UploadError> {
        let secret = secret.ok_or_else(|| UploadError::Refused("no credential".into()))?;
        let description = metadata(&self.bytes, &self.name, &self.version)
            .map_err(|e| UploadError::Refused(e.to_string()))?;
        let body =
            body(&description, &self.bytes).map_err(|e| UploadError::Refused(e.to_string()))?;
        let url = format!(
            "{}/api/v1/crates/new",
            self.endpoints.crates_api.trim_end_matches('/')
        );
        let request = Request::new(Method::Put, url)
            .header("User-Agent", super::USER_AGENT)
            .header("Authorization", secret.expose())
            .header("Accept", "application/json")
            .bytes("application/octet-stream", body);
        let answer = upload_exchange(&*self.http, &request)?;
        if answer.status == 200 {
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

    /// A `.crate` with the given normalized manifest, a readme and a source file.
    pub fn krate(name: &str, version: &str, manifest_extra: &str) -> Vec<u8> {
        let manifest = format!(
            "[package]\nname = \"{name}\"\nversion = \"{version}\"\ndescription = \"A thing\"\nlicense = \"MIT\"\nreadme = \"README.md\"\nkeywords = [\"a\", \"b\"]\nrust-version = \"1.80\"\n{manifest_extra}"
        );
        let mut tar = tar::Builder::new(Vec::new());
        for (path, bytes) in [
            (
                format!("{name}-{version}/Cargo.toml"),
                manifest.into_bytes(),
            ),
            (format!("{name}-{version}/README.md"), b"# thing\n".to_vec()),
            (
                format!("{name}-{version}/src/lib.rs"),
                b"pub fn f() {}\n".to_vec(),
            ),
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

    fn destination(routes: &Arc<Routes>, bytes: Vec<u8>) -> Crates {
        Crates {
            http: routes.clone(),
            endpoints: Endpoints {
                crates_index: "https://index.example".into(),
                crates_api: "https://api.example".into(),
                ..Endpoints::default()
            },
            name: "thing".into(),
            version: "1.2.0".into(),
            bytes,
        }
    }

    #[test]
    fn the_index_path_of_a_crate() {
        assert_eq!(index_path("a"), "1/a");
        assert_eq!(index_path("ab"), "2/ab");
        assert_eq!(index_path("abc"), "3/a/abc");
        assert_eq!(index_path("Thing"), "th/in/thing");
    }

    #[test]
    fn the_description_is_made_from_the_crates_own_manifest() {
        let bytes = krate(
            "thing",
            "1.2.0",
            "[features]\ndefault = [\"std\"]\nstd = []\n[dependencies]\nserde = { version = \"1\", features = [\"derive\"], default-features = false }\nlog = \"0.4\"\nmy_alias = { version = \"2\", package = \"real-name\", optional = true }\n[dev-dependencies]\ntempfile = \"3\"\n[target.'cfg(unix)'.dependencies]\nlibc = \"0.2\"\n",
        );
        let value = metadata(&bytes, "thing", "1.2.0").unwrap();
        assert_eq!(value["name"], "thing");
        assert_eq!(value["vers"], "1.2.0");
        assert_eq!(value["readme"], "# thing\n");
        assert_eq!(value["rust_version"], "1.80");
        assert_eq!(value["keywords"], json!(["a", "b"]));
        assert_eq!(value["features"], json!({"default": ["std"], "std": []}));
        let deps = value["deps"].as_array().unwrap();
        let find = |name: &str| deps.iter().find(|d| d["name"] == name).unwrap();
        let serde = find("serde");
        assert_eq!(serde["version_req"], "1");
        assert_eq!(serde["features"], json!(["derive"]));
        assert_eq!(serde["default_features"], false);
        assert_eq!(serde["kind"], "normal");
        let alias = find("real-name");
        assert_eq!(
            (
                alias["explicit_name_in_toml"].as_str(),
                alias["optional"].as_bool()
            ),
            (Some("my_alias"), Some(true))
        );
        assert_eq!(find("tempfile")["kind"], "dev");
        assert_eq!(find("libc")["target"], "cfg(unix)");
        // A crate that is not the one asked for is refused.
        assert!(metadata(&bytes, "other", "1.2.0").is_err());
        assert!(metadata(b"not a crate", "thing", "1.2.0").is_err());
    }

    #[test]
    fn the_body_is_two_length_prefixed_parts() {
        let body = body(&json!({"name": "x"}), b"CRATE").unwrap();
        let len = u32::from_le_bytes(body[..4].try_into().unwrap()) as usize;
        assert_eq!(&body[4..4 + len], br#"{"name":"x"}"#);
        let rest = &body[4 + len..];
        assert_eq!(u32::from_le_bytes(rest[..4].try_into().unwrap()), 5);
        assert_eq!(&rest[4..], b"CRATE");
    }

    #[test]
    fn identity_is_the_index_checksum_of_the_version() {
        let bytes = krate("thing", "1.2.0", "");
        let sum = sha256_hex(&bytes);
        let routes = Routes::new();
        let line = |vers: &str, cksum: &str| {
            format!("{{\"name\":\"thing\",\"vers\":\"{vers}\",\"cksum\":\"{cksum}\"}}\n")
        };
        let held = format!("{}{}", line("1.1.0", &"0".repeat(64)), line("1.2.0", &sum));
        routes.on(move |r| {
            (r.url == "https://index.example/th/in/thing").then(|| answer(200, held.clone()))
        });
        let d = destination(&routes, bytes.clone());
        assert_eq!(d.observe().unwrap(), Observed::Same);

        let routes = Routes::new();
        let held = line("1.2.0", &"f".repeat(64));
        routes.on(move |r| {
            r.url
                .ends_with("/th/in/thing")
                .then(|| answer(200, held.clone()))
        });
        assert!(
            matches!(destination(&routes, bytes.clone()).observe().unwrap(), Observed::Different(s) if s.contains("ffff"))
        );

        let routes = Routes::new();
        let held = line("1.1.0", &"0".repeat(64));
        routes.on(move |r| {
            r.url
                .ends_with("/th/in/thing")
                .then(|| answer(200, held.clone()))
        });
        assert_eq!(
            destination(&routes, bytes.clone()).observe().unwrap(),
            Observed::VersionAbsent
        );

        let routes = Routes::new();
        routes.on(|_| Some(answer(404, "")));
        assert_eq!(
            destination(&routes, bytes.clone()).observe().unwrap(),
            Observed::NameUnknown
        );

        let routes = Routes::new();
        routes.on(|_| Some(answer(200, "not json\n")));
        assert!(matches!(
            destination(&routes, bytes.clone()).observe().unwrap(),
            Observed::Unverifiable(_)
        ));
        let routes = Routes::new();
        routes.on(|_| Some(answer(503, "")));
        assert!(matches!(
            destination(&routes, bytes).observe().unwrap(),
            Observed::Unverifiable(_)
        ));
    }

    #[test]
    fn the_upload_sends_the_release_bytes_with_the_token_as_the_authorization() {
        let bytes = krate("thing", "1.2.0", "");
        let routes = Routes::new();
        routes.on(|r| (r.method == Method::Put).then(|| answer(200, r#"{"warnings":{}}"#)));
        let d = destination(&routes, bytes.clone());
        d.upload(Some(&Secret::new("tok"))).unwrap();
        let seen = routes.seen.lock().unwrap();
        let request = &seen[0];
        assert_eq!(request.url, "https://api.example/api/v1/crates/new");
        assert!(request
            .headers
            .iter()
            .any(|(k, v)| k == "Authorization" && v == "tok"));
        let body = request.body.as_ref().unwrap();
        // The package in the body is exactly the release's file.
        assert!(body.ends_with(&bytes));
        assert!(
            !format!("{request:?}").contains("tok\""),
            "the token is not printed"
        );
    }

    #[test]
    fn a_rate_limit_a_refusal_and_a_failed_registry_are_told_apart() {
        let bytes = krate("thing", "1.2.0", "");
        for (status, headers, want) in [
            (
                429u16,
                vec![("retry-after".to_owned(), "90".to_owned())],
                "rate",
            ),
            (403, vec![], "refused"),
            (500, vec![], "unknown"),
        ] {
            let routes = Routes::new();
            routes.on(move |_| {
                let mut r = answer(status, "no");
                r.headers = headers.clone();
                Some(r)
            });
            let result = destination(&routes, bytes.clone()).upload(Some(&Secret::new("tok")));
            match (result, want) {
                (
                    Err(UploadError::RateLimited {
                        retry_after: Some(90),
                    }),
                    "rate",
                ) => {}
                (Err(UploadError::Refused(_)), "refused") => {}
                (Err(UploadError::Unknown(_)), "unknown") => {}
                (other, _) => panic!("{status}: {other:?}"),
            }
        }
    }
}
